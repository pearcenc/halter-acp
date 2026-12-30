"""Exercise expired Responses chains over ACP stdio and a real SQLite session."""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from responses_fixture import Stream, text

COMMAND = {"command": "printf marker >> counter && cat counter"}
EXPIRED = {"code": "previous_response_not_found", "message": "Expired response"}
EVICTED = {"code": None, "type": "not_found_error",
           "message": "Response state not found for previous_response_id. "
                      "It may have been deleted, evicted, or lost after restart."}
UNKNOWN = {"code": "model_not_found", "message": "Unknown model"}


class Server(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        reply = self.server.replies.pop(0) if self.server.replies else UNKNOWN
        if reply == "crash":
            # Stop only this fixture's child while the unchained replay is in flight.
            self.server.crashed = True
            self.server.child.kill()
            return
        if isinstance(reply, dict):
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"error": reply}).encode())
            return
        stream = Stream(self)
        stream.response["id"] = "resp_" + reply
        if reply == "append":
            stream.tool("once", "shell", json.dumps(COMMAND))
        else:
            stream.delta(reply)
        stream.finish()


@contextmanager
def client(env, server, cwd, sid=None):
    executable = sys.argv[1] if len(sys.argv) > 1 else "target/debug/halter-acp"
    with subprocess.Popen([executable], env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        server.child = proc
        server.crashed = False

        def send(**data):
            print(json.dumps(dict(jsonrpc="2.0", **data)), file=proc.stdin, flush=True)

        def call(method, params):
            send(id=42, method=method, params=params)
            while True:
                line = proc.stdout.readline()
                if not line:
                    assert proc.wait(timeout=5) == -signal.SIGKILL
                    return None
                msg = json.loads(line)
                if msg.get("method") == "session/request_permission":
                    assert msg["params"]["toolCall"]["rawInput"] == COMMAND
                    server.approvals += 1
                    assert server.approvals == 1
                    send(id=msg["id"], result={"outcome": {"outcome": "selected", "optionId": "allow"}})
                elif msg.get("method") != "session/update":
                    assert msg["id"] == 42
                    return msg

        def prompt(message, replies, chain, failure=False):
            server.requests = []
            server.replies = list(replies)
            response = call("session/prompt", {"sessionId": sid, "prompt": [
                {"type": "text", "text": message}]})
            ids = [req.get("previous_response_id") for req in server.requests]
            assert ids == chain and not server.replies, (message, ids, response)
            if replies[-1] == "crash":
                assert response is None
            elif failure:
                assert "error" in response, response
            else:
                assert response["result"]["stopReason"] == "end_turn", response
            return server.requests[-1]["input"]

        try:
            assert "result" in call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            params = {"cwd": str(cwd), "mcpServers": []}
            if sid is None:
                sid = call("session/new", params)["result"]["sessionId"]
            else:
                assert "result" in call("session/load", dict(params, sessionId=sid))
            yield sid, prompt
        finally:
            proc.stdin.close()
            status = proc.wait(timeout=5)
            assert status == 0 or (server.crashed and status == -signal.SIGKILL)


def check_tool_pair(items):
    call, output = [item for item in items if "call_id" in item]
    assert call["type"] == "function_call" and call["name"] == "shell"
    assert json.loads(call["arguments"]) == COMMAND
    assert output["type"] == "function_call_output" and "marker" in output["output"]
    assert call["call_id"] == output["call_id"] == "once"


def exercise(root, server):
    cwd = root / "workspace"
    cwd.mkdir()
    server.approvals = 0
    env = dict(os.environ, OMLX_MODEL="test", OMLX_API_KEY="dummy",
               HALTER_ACP_STATE=str(root / "state"),
               OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
    env.pop("OMLX_EXTRA_BODY", None)
    env.pop("HALTER_SYSTEM_PROMPT", None)
    with client(env, server, cwd) as (sid, prompt):
        prompt("first", ["seed"], [None])
        items = prompt("second", [EXPIRED, "answer"], ["resp_seed", None])
        assert [text(item) for item in items[-3:]] == ["first", "seed", "second"]
        # Lose the new ID between executing a real append and reporting its result.
        items = prompt("write", ["append", EVICTED, "crash"], ["resp_answer", "resp_append", None])
        check_tool_pair(items)
    with client(env, server, cwd, sid) as (_, prompt):
        items = prompt("resume", ["done"], [None])
        check_tool_pair(items)
        history = [text(item) for item in items if item.get("role") in ("user", "assistant")]
        assert history == ["first", "seed", "second", "answer", "write", "resume"]
    with client(env, server, cwd, sid) as (_, prompt):
        items = prompt("reload", [EXPIRED, "back"], ["resp_done", None])
        check_tool_pair(items)
        # An unrelated 404 must leave the good chain in place.
        prompt("missing model", [UNKNOWN], ["resp_back"], failure=True)
        # Even a failed replay retires the rejected ID for subsequent attempts.
        prompt("retry", [EXPIRED, EXPIRED], ["resp_back", None], failure=True)
        prompt("retry", ["retried"], [None])
        prompt("restart", [EXPIRED, UNKNOWN], ["resp_retried", None], failure=True)
    with client(env, server, cwd, sid) as (_, prompt):
        items = prompt("restart", ["restored"], [None])
        check_tool_pair(items)
        assert "seed" in [text(item) for item in items]
        prompt("continue", ["ok"], ["resp_restored"])
    assert server.approvals == 1 and (cwd / "counter").read_text() == "marker"


if __name__ == "__main__":
    signal.alarm(30)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        exercise(Path(root), server)
        print("Expired response, retry, restart and single tool execution checks passed")
