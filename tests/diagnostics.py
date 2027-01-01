"""Sanitized ACP failures, stable fingerprints, and recovery without tool replay."""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from responses_fixture import Stream, text

PRIVATE = "secret-token /private/provider-path user-prompt-content"
COMMAND = {"command": "printf marker >> counter"}


class Server(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        last = request["input"][-1]
        prompt = text(last)
        if prompt == "unknown failure":
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"error": {
                "code": "invalid_request_error", "type": "invalid_request_error",
                "message": PRIVATE,
            }}).encode())
            return

        stream = Stream(self)
        if prompt.startswith("provider timeout text "):
            stream.delta("partial")
            stream.send("error", code="server_error", param=None,
                        message="stream idle timeout after " + prompt.split()[-1])
        elif prompt == "mutate then stall":
            stream.tool("append-once", "shell", json.dumps(COMMAND))
            stream.finish()
        elif prompt == "stall" or last.get("type") == "function_call_output":
            # Commit visible output so Halter cannot silently retry this stream.
            stream.delta("partial")
            time.sleep(1.4)
        else:
            stream.delta("recovered")
            stream.finish()


@contextmanager
def client(env):
    executable = sys.argv[1] if len(sys.argv) > 1 else "target/debug/halter-acp"
    with subprocess.Popen([executable], env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def send(**fields):
            print(json.dumps(dict(jsonrpc="2.0", **fields)), file=proc.stdin, flush=True)

        def call(method, params):
            send(id=42, method=method, params=params)
            updates = []
            while True:
                line = proc.stdout.readline()
                assert line, proc.poll()
                msg = json.loads(line)
                if msg.get("method") == "session/request_permission":
                    assert msg["params"]["toolCall"]["rawInput"] == COMMAND
                    send(id=msg["id"], result={"outcome": {
                        "outcome": "selected", "optionId": "allow"}})
                elif msg.get("method") == "session/update":
                    updates.append(msg["params"]["update"])
                else:
                    assert msg["id"] == 42, msg
                    return msg, updates

        try:
            yield call
        finally:
            proc.stdin.close()
            assert proc.wait(timeout=5) == 0


def exercise(root, server):
    cwd = root / "workspace"
    cwd.mkdir()
    env = dict(os.environ, OMLX_MODEL="test", OMLX_API_KEY="dummy",
               OMLX_STREAM_IDLE_SECS="1", HALTER_ACP_STATE=str(root / "state"),
               HALTER_ACP_TOOL_MODE="coding", HALTER_ACP_COMPACTION_THRESHOLD="209715",
               OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
    for key in ("OMLX_EXTRA_BODY", "HALTER_SYSTEM_PROMPT", "OMLX_ALTERNATIVES"):
        env.pop(key, None)
    with client(env) as call:
        assert "result" in call("initialize", {
            "protocolVersion": 1, "clientCapabilities": {}})[0]
        sid = call("session/new", {"cwd": str(cwd), "mcpServers": []})[0]["result"]["sessionId"]

        def prompt(message):
            return call("session/prompt", {"sessionId": sid, "prompt": [
                {"type": "text", "text": message}]})

        def failure(message, expected_class):
            response, _ = prompt(message)
            assert "error" in response, response
            error = response["error"]
            assert error["code"] == -32603, error
            data = error["data"]
            assert data["class"] == expected_class, error
            assert data["automaticRetry"] is False
            encoded = json.dumps(error)
            assert PRIVATE not in encoded and "secret-token" not in encoded
            assert str(cwd) not in encoded
            return error

        first = failure("stall", "stream_idle_timeout")
        second = failure("stall", "stream_idle_timeout")
        assert first["data"]["fingerprint"] == second["data"]["fingerprint"]
        assert first["data"]["timeoutSeconds"] == 1
        assert first["data"]["retryable"] is True
        assert "1s" in first["message"]
        assert len(server.requests) == 2, len(server.requests)

        failure("mutate then stall", "stream_idle_timeout")
        assert (cwd / "counter").read_text() == "marker"
        assert len(server.requests) == 4, len(server.requests)
        recovered, _ = prompt("continue")
        assert recovered["result"]["stopReason"] == "end_turn", recovered
        assert (cwd / "counter").read_text() == "marker"

        unknown = failure("unknown failure", "turn_failed")
        assert unknown["data"]["retryable"] is False
        assert unknown["data"]["timeoutSeconds"] is None
        recovered, _ = prompt("continue again")
        assert recovered["result"]["stopReason"] == "end_turn", recovered
        for duration in ("987654321s", "1s"):
            spoofed = failure("provider timeout text " + duration, "turn_failed")
            assert spoofed["data"]["timeoutSeconds"] is None
            assert spoofed["data"]["fingerprint"] == "omlx:turn:turn_failed"
            assert duration not in json.dumps(spoofed)
        assert len(server.requests) == 9, len(server.requests)
        assert (cwd / "counter").read_text() == "marker"


if __name__ == "__main__":
    signal.alarm(30)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        exercise(Path(root), server)
        print("Sanitized errors, stable fingerprints and mutation-safe recovery passed")
