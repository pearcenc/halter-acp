"""ACP session discovery, terminal reasons and private compaction over real stdio."""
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


class Server(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = body["input"][-1]
        prompt = text(last)
        self.server.requests.append(last["role"])
        stream = Stream(self)
        if prompt == "refuse":
            stream.tool('blocked', 'read', '{"path":"sample"}')
            stream.send('response.refusal.delta', item_id=stream.mid, output_index=1,
                        content_index=0, delta='declined')
            stream.finish()
        elif prompt == "truncate":
            stream.delta("partial")
            stream.finish("max_output_tokens")
        elif prompt.startswith("You are performing a CONTEXT CHECKPOINT"):
            assert body["max_output_tokens"] == 16384
            self.server.compacted.set()
            stream.delta("PRIVATE CHECKPOINT")
            stream.finish()
        else:
            stream.delta("answer")
            stream.finish()


@contextmanager
def client(env):
    executable = sys.argv[1] if len(sys.argv) > 1 else "target/debug/halter-acp"
    with subprocess.Popen([executable], env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def call(method, params, error=None):
            print(json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                  file=proc.stdin, flush=True)
            updates = []
            while True:
                msg = json.loads(proc.stdout.readline())
                if "id" in msg:
                    assert "method" not in msg, msg
                    if error is not None:
                        assert msg["error"]["code"] == error and not updates, msg
                        return None, []
                    assert "result" in msg, msg
                    return msg["result"], updates
                assert msg["method"] == "session/update"
                update = msg["params"]["update"]
                if update["sessionUpdate"] == "usage_update":
                    assert msg["params"]["sessionId"] == params["sessionId"]
                    assert update["size"] == 262144 and update["used"] > 0
                    updates.append(("usage_update", update["used"]))
                else:
                    updates.append((update["sessionUpdate"], update["content"]["text"]))

        try:
            init, _ = call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            assert "options" in init["agentCapabilities"]["sessionCapabilities"]
            yield call
        finally:
            proc.stdin.close()
            assert proc.wait(timeout=5) == 0


def choices(result):
    return {opt["id"]: opt["currentValue"] for opt in result["configOptions"]}


def exercise(root, server):
    cwd = root / "workspace"
    cwd.mkdir()
    (cwd / "sample").write_text("fixture")
    state = root / "state"
    env = dict(os.environ, OMLX_MODEL="test", OMLX_ALTERNATIVES="alternate",
               HALTER_ACP_STATE=str(state), OMLX_API_KEY="dummy",
               OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
    env.pop("OMLX_EXTRA_BODY", None)
    env.pop("HALTER_SYSTEM_PROMPT", None)
    params = {"cwd": str(cwd), "mcpServers": []}
    deep = {"configId": "reasoning_preset", "value": "deep"}
    duplicate = [deep, dict(deep, value="fast")]
    with client(env) as call:
        options, updates = call("session/options", {"cwd": str(cwd)})
        assert not updates and choices(options)["reasoning_preset"] == "balanced"
        call("session/options", {"cwd": str(cwd), "sessionId": "missing"}, -32002)
        call("session/new", dict(params, configOptions=duplicate), -32602)
        assert not state.exists()
        options = [deep, {"configId": "model", "value": "unavailable"},
                   {"configId": "unknown", "value": "ignored"}]
        new, _ = call("session/new", dict(params, configOptions=options))
        assert choices(new) == {"reasoning_preset": "deep", "model": "test"}
        sid = new["sessionId"]

        def prompt(text, reason, expected):
            result, updates = call("session/prompt", {
                "sessionId": sid, "prompt": [{"type": "text", "text": text}]})
            assert result["stopReason"] == reason, result
            assert [u for u in updates if u[0] != "usage_update"] == expected
            return [used for kind, used in updates if kind == "usage_update"]

        prompt("refuse", "refusal", [])
        assert server.requests == ["user"]
        prompt("truncate", "max_tokens", [("agent_message_chunk", "partial")])
        # Cross the 262144-token model's automatic compaction threshold.
        long_input = "x" * 450000
        counts = []
        for _ in range(2):
            counts.extend(prompt(long_input, "end_turn", [("agent_message_chunk", "answer")]))
        assert server.compacted.is_set()
        # No provider usage in this fixture. Estimates should drop at the rewrite.
        assert max(counts) > 240000 and counts[-1] < 20000, counts

    with client(env) as call:
        saved = dict(params, sessionId=sid)
        call("session/load", dict(saved, configOptions=duplicate), -32602)
        query = {"sessionId": sid, "cwd": str(cwd)}
        call("session/options", dict(query, cwd=str(root)), -32602)
        options, updates = call("session/options", query)
        assert not updates and choices(options) == choices(new)
        loaded, history = call("session/load", dict(saved, configOptions=[
            {"configId": "model", "value": "alternate"},
            {"configId": "reasoning_preset", "type": "boolean", "value": False}]))
        assert choices(loaded) == {"model": "alternate", "reasoning_preset": "deep"}
        assert history.pop() == ("usage_update", counts[-1])
        assert history[-4:] == [("user_message_chunk", long_input),
                                ("agent_message_chunk", "answer")] * 2
        assert all("CHECKPOINT" not in text for _, text in history)


if __name__ == "__main__":
    signal.alarm(30)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        server.requests = []
        server.compacted = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        exercise(Path(root), server)
        print("Session options, refusal, truncation and private compaction passed")
