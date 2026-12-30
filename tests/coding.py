"""Deterministic ACP tool, permission, workspace and SQLite replay checks."""
import json
import os
import signal
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

calls = {
    "cancel": ("write", {"path": "cancelled", "content": "never"}),
    "allow": ("write", {"path": "sample", "content": "abc"}),
    "deny": ("write", {"path": "sample", "content": "oops"}),
    "shell": ("shell", {"command": "printf hello"}),
    "blocked": ("shell", {"command": "touch forbidden"}),
    "outside": ("read", {"path": "../outside"}),
    "read": ("read", {"path": "sample"}),
    "edit": ("edit", {"edits": [{"path": "sample", "old_string": "abc", "new_string": "xyz"}]}),
}
seen = {}


class Server(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["model"] == "alternate"
        assert request["thinking_budget"] == 8192
        assert request["max_tokens"] == 16384
        assert request["chat_template_kwargs"]["reasoning_effort"] == "max"
        messages = request["messages"]
        assert "fixture-guidance" in messages[0]["content"]
        assert "skill" in [t["function"]["name"] for t in request["tools"]]
        last = messages[-1]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def emit(delta, reason=None):
            data = json.dumps({"choices": [{"delta": delta, "finish_reason": reason}]})
            self.wfile.write(f"data: {data}\n\n".encode())

        if last["role"] == "user":
            key = last["content"]
            name, args = calls[key]
            text = json.dumps(args)
            emit({"tool_calls": [{"index": 0, "id": key, "type": "function",
                                  "function": {"name": name, "arguments": text[:5]}}]})
            emit({"tool_calls": [{"index": 0, "function": {"arguments": text[5:]}}]}, "tool_calls")
        else:
            key = last["tool_call_id"]
            assert messages[-2]["tool_calls"][0]["id"] == key
            seen[key] = last["content"]
            emit({"content": "complete"}, "stop")
        self.wfile.write(b"data: [DONE]\n\n")


def exercise(env, cwd, sid=None):
    proc = subprocess.Popen(["target/debug/halter-acp"], env=env, text=True,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def send(**fields):
        print(json.dumps(dict(jsonrpc="2.0", **fields)), file=proc.stdin, flush=True)

    def call(method, params, key=None):
        send(id=42, method=method, params=params)
        updates = []
        permissions = []
        while True:
            msg = json.loads(proc.stdout.readline())
            if msg.get("method") == "session/request_permission":
                assert key in ("cancel", "allow", "deny", "edit", "shell", "blocked")
                assert msg["params"]["toolCall"]["rawInput"] == calls[key][1]
                permissions.append(key)
                if key == "cancel":
                    send(method="session/cancel", params={"sessionId": sid})
                    continue
                option = "deny" if key in ("deny", "blocked") else "allow"
                send(id=msg["id"], result={"outcome": {"outcome": "selected", "optionId": option}})
            elif msg.get("method") == "$/cancel_request":
                assert key == "cancel"
            elif msg.get("method") == "session/update":
                updates.append(msg["params"]["update"])
            else:
                assert "result" in msg, msg
                if key:
                    assert len(permissions) == int(key not in ("outside", "read"))
                    states = [u.get("status") for u in updates if u["sessionUpdate"] == "tool_call_update"]
                    if key == "cancel":
                        assert msg["result"]["stopReason"] == "cancelled"
                    failed = key in ("deny", "blocked", "outside", "cancel")
                    assert states == ["failed" if failed else "completed"], (key, states)
                return msg["result"], updates

    try:
        call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        params = {"cwd": str(cwd), "mcpServers": []}
        if sid:
            loaded, history = call("session/load", dict(params, sessionId=sid))
            assert {c["id"]: c["currentValue"] for c in loaded["configOptions"]} == {
                "model": "alternate", "reasoning_preset": "extended"
            }
            assert any(u.get("content", {}).get("text") == "complete" for u in history)
            keys = ["read"]
        else:
            new = call("session/new", params)[0]
            sid = new["sessionId"]
            assert new["configOptions"][0]["currentValue"] == "test"
            for name, value in [("reasoning_preset", "extended"),
                                ("model", "alternate")]:
                call("session/set_config_option", {"sessionId": sid, "configId": name, "value": value})
            keys = ["cancel", "allow", "deny", "shell", "blocked", "outside", "edit"]
        for key in keys:
            call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": key}]}, key)
        return sid
    finally:
        proc.stdin.close()
        proc.wait(timeout=5)


if __name__ == "__main__":
    signal.alarm(30)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        cwd = Path(root) / "workspace"
        skill = cwd / ".agents/skills/demo"
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text("---\nname: demo\ndescription: Demo skill\n---\nTest")
        (cwd / "AGENTS.md").write_text("fixture-guidance")
        (cwd.parent / "outside").write_text("outside-marker")
        env = dict(os.environ, OMLX_MODEL="test", OMLX_ALTERNATIVES="alternate", OMLX_API_KEY="dummy", HALTER_ACP_STATE=root+"/state",
                   OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
        env.pop("HALTER_SYSTEM_PROMPT", None)
        env.pop("OMLX_EXTRA_BODY", None)
        sid = exercise(env, cwd)
        exercise(env, cwd, sid)
        assert "cancel" not in seen and not (cwd / "cancelled").exists()
        assert "xyz" in seen["read"] and (cwd / "sample").read_text() == "xyz"
        assert "hello" in seen["shell"] and not (cwd / "forbidden").exists()
        assert "outside-marker" not in seen["outside"]
        print("Coding and resume checks passed")
