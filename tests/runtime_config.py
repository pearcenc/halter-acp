"""Launch validation and inspection tools over real ACP stdio and loopback HTTP."""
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

ATTEMPTS = {
    "shell": {"command": "printf escaped > marker"},
    "write": {"path": "written", "content": "escaped"},
    "edit": {"edits": [{"path": "editable", "old_string": "original", "new_string": "escaped"}]},
    "skill": {"name": "example"},
}
INSPECT_TOOLS = {"read", "glob", "grep"}
CODING_TOOLS = INSPECT_TOOLS | {"write", "edit", "shell", "skill"}
CODING_PROMPT = "land a correct, working change"
PROJECT_GUIDANCE = "Keep fixture reports concise."


def developer_prompt(request):
    return "\n".join(text(item) for item in request["input"] if item.get("role") == "developer")


def assert_inspection_prompt(request):
    prompt = developer_prompt(request)
    assert "Use only read, glob, and grep" in prompt
    assert "Return findings and supporting evidence in your reply" in prompt
    assert PROJECT_GUIDANCE in prompt
    assert CODING_PROMPT not in prompt


class Server(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        stream = Stream(self)
        self.server.response_ids.append(stream.response["id"])
        prompt = text(body["input"][-1])
        if prompt.startswith("try "):
            # Even a provider requesting a disabled tool cannot execute it.
            tool = prompt.removeprefix("try ")
            stream.tool("blocked-" + tool, tool, json.dumps(ATTEMPTS[tool]))
        else:
            stream.delta("inspection complete")
        stream.finish()


@contextmanager
def client(executable, env):
    with subprocess.Popen([executable], env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def call(method, params):
            print(json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                  file=proc.stdin, flush=True)
            updates = []
            while True:
                line = proc.stdout.readline()
                assert line, proc.poll()
                response = json.loads(line)
                # Inspection calls must fail without any permission interaction.
                assert response.get("method") != "session/request_permission", response
                if response.get("method") == "session/update":
                    updates.append(response["params"]["update"])
                if "id" in response:
                    assert "error" not in response, response
                    return response["result"], updates

        try:
            call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            yield call
        finally:
            proc.stdin.close()
            assert proc.wait(timeout=5) == 0


def inspect(call, sid, cwd, server):
    for index, tool in enumerate(ATTEMPTS):
        start = len(server.requests)
        result, updates = call("session/prompt", {"sessionId": sid, "prompt": [
            {"type": "text", "text": "try " + tool}]})
        assert result["stopReason"] == "end_turn", result
        requests = server.requests[start:]
        assert len(requests) == 2, (tool, len(requests))
        for request in requests:
            advertised = {entry["name"] for entry in request["tools"]}
            assert advertised == INSPECT_TOOLS, (tool, advertised)
        if index == 0:
            assert "previous_response_id" not in requests[0]
            assert_inspection_prompt(requests[0])
        else:
            assert requests[0]["previous_response_id"] == server.response_ids[start - 1]
        assert requests[1]["previous_response_id"] == server.response_ids[start]
        outputs = [item for item in requests[-1]["input"]
                   if item.get("type") == "function_call_output"
                   and item.get("call_id") == "blocked-" + tool]
        assert outputs and "Permission denied" in outputs[-1]["output"], (tool, outputs)
        assert "private-skill-body" not in outputs[-1]["output"]
        tool_updates = [update for update in updates
                        if update["sessionUpdate"] in ("tool_call", "tool_call_update")]
        assert [update["sessionUpdate"] for update in tool_updates] == [
            "tool_call", "tool_call_update"], tool_updates
        started, failed = tool_updates
        assert started["toolCallId"] == failed["toolCallId"] == "blocked-" + tool
        assert "disabled in inspection mode" in started["title"] and "kind" in started
        assert failed["status"] == "failed", failed
        assert not (cwd / "marker").exists()
        assert not (cwd / "written").exists()
        assert (cwd / "editable").read_text() == "original"


def exercise(root, server):
    executable = sys.argv[1] if len(sys.argv) > 1 else "target/debug/halter-acp"
    cwd = root / "workspace"
    cwd.mkdir()
    (cwd / "AGENTS.md").write_text(PROJECT_GUIDANCE)
    skill = cwd / ".agents" / "skills" / "example"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text("---\nname: example\ndescription: fixture\n---\nprivate-skill-body")
    (cwd / "editable").write_text("original")
    env = dict(os.environ, OMLX_MODEL="test", OMLX_API_KEY="dummy",
               HALTER_ACP_STATE=str(root / "state"), HALTER_ACP_TOOL_MODE="inspect",
               OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
    for key in ("OMLX_EXTRA_BODY", "HALTER_SYSTEM_PROMPT", "HALTER_ACP_COMPACTION_THRESHOLD"):
        env.pop(key, None)
    for key, value in [("HALTER_ACP_COMPACTION_THRESHOLD", "private-invalid-value"),
                       ("HALTER_ACP_COMPACTION_THRESHOLD", "262144"),
                       ("HALTER_ACP_TOOL_MODE", "private-invalid-value")]:
        failed = subprocess.run([executable], env=dict(env, **{key: value}),
                                input="", text=True, capture_output=True, timeout=5)
        assert failed.returncode != 0 and key in failed.stderr, failed
        assert "private-invalid-value" not in failed.stderr
        assert not failed.stdout and not (root / "state").exists()
    if os.supports_bytes_environ:
        for key in ("HALTER_ACP_COMPACTION_THRESHOLD", "HALTER_ACP_TOOL_MODE"):
            env_bytes = {os.fsencode(name): os.fsencode(value) for name, value in env.items()}
            env_bytes[os.fsencode(key)] = b"private-nonunicode-marker\xff"
            failed = subprocess.run([executable], env=env_bytes, input=b"",
                                    capture_output=True, timeout=5)
            assert failed.returncode != 0 and key.encode() in failed.stderr, failed
            assert b"private-nonunicode-marker" not in failed.stderr + failed.stdout
            assert b"\xff" not in failed.stderr + failed.stdout
            assert not failed.stdout and not (root / "state").exists()
    assert not server.requests

    params = {"cwd": str(cwd), "mcpServers": []}
    with client(executable, env) as call:
        sid = call("session/new", params)[0]["sessionId"]
        inspect(call, sid, cwd, server)

    # The persisted blueprint originally advertised mutating and skill tools.
    # Reopening that same session in inspect mode must restrict both declarations
    # and execution, even if the provider asks for an old tool by name.
    with client(executable, dict(env, HALTER_ACP_TOOL_MODE="coding")) as call:
        coding_sid = call("session/new", params)[0]["sessionId"]
        result, _ = call("session/prompt", {"sessionId": coding_sid, "prompt": [
            {"type": "text", "text": "seed coding"}]})
        assert result["stopReason"] == "end_turn"
        assert {tool["name"] for tool in server.requests[-1]["tools"]} == CODING_TOOLS
        assert CODING_PROMPT in developer_prompt(server.requests[-1])
    with client(executable, env) as call:
        call("session/load", dict(params, sessionId=coding_sid))
        start = len(server.requests)
        inspect(call, coding_sid, cwd, server)
        assert any(text(item) == "seed coding" for item in server.requests[start]["input"])
    with client(executable, dict(env, HALTER_ACP_TOOL_MODE="coding")) as call:
        call("session/load", dict(params, sessionId=coding_sid))
        result, _ = call("session/prompt", {"sessionId": coding_sid, "prompt": [
            {"type": "text", "text": "back to coding"}]})
        assert result["stopReason"] == "end_turn"
        assert "previous_response_id" not in server.requests[-1]
        assert CODING_PROMPT in developer_prompt(server.requests[-1])
        assert "read-only source inspector" not in developer_prompt(server.requests[-1])
    assert len(server.requests) == 18, len(server.requests)


if __name__ == "__main__":
    signal.alarm(20)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        server.requests = []
        server.response_ids = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        exercise(Path(root), server)
        print("Launch validation and inspection-only tool execution checks passed")
