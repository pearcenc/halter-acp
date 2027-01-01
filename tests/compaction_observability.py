"""Check compaction provenance and privacy over ACP and a SQLite reload."""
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


PRIVATE = "PRIVATE-CHECKPOINT-MUST-NOT-LEAK"


class Server(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = text(body["input"][-1])
        stream = Stream(self)
        if prompt.startswith("You are performing a CONTEXT CHECKPOINT"):
            self.server.compactions += 1
            stream.delta(PRIVATE)
        else:
            stream.delta("answer")
            # Cross the configured threshold using an authoritative report,
            # rather than an enormous user request carried into the checkpoint.
            input_tokens = self.server.input_tokens if prompt == "first" else 128
            stream.response["usage"] = {
                "input_tokens": input_tokens,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 8,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": input_tokens + 8,
            }
        stream.finish()


@contextmanager
def client(env):
    executable = sys.argv[1] if len(sys.argv) > 1 else "target/debug/halter-acp"
    with subprocess.Popen([executable], env=env, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def call(method, params):
            print(json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                  file=proc.stdin, flush=True)
            updates = []
            while True:
                line = proc.stdout.readline()
                assert line, (proc.poll(), method)
                msg = json.loads(line)
                assert PRIVATE not in line, msg
                if "id" in msg:
                    assert "result" in msg, msg
                    return msg["result"], updates
                assert msg["method"] == "session/update", msg
                updates.append(msg["params"]["update"])

        try:
            call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            yield call
        finally:
            proc.stdin.close()
            assert proc.wait(timeout=5) == 0


def compaction(update):
    return (update.get("_meta") or {}).get("halter", {}).get("compaction")


def exercise(root, server, threshold, input_tokens):
    cwd = root / "workspace"
    cwd.mkdir()
    env = dict(os.environ, OMLX_MODEL="test", OMLX_API_KEY="dummy",
               HALTER_ACP_STATE=str(root / "state"),
               OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
    if threshold is None:
        env.pop("HALTER_ACP_COMPACTION_THRESHOLD", None)
        effective_threshold = 209715
    else:
        env["HALTER_ACP_COMPACTION_THRESHOLD"] = str(threshold)
        effective_threshold = threshold
    server.input_tokens = input_tokens
    before_compactions = server.compactions
    for key in ["OMLX_EXTRA_BODY", "HALTER_SYSTEM_PROMPT", "OMLX_ALTERNATIVES"]:
        env.pop(key, None)
    params = {"cwd": str(cwd), "mcpServers": []}
    with client(env) as call:
        new, _ = call("session/new", params)
        sid = new["sessionId"]
        result, updates = call("session/prompt", {
            "sessionId": sid, "prompt": [{"type": "text", "text": "first"}]})
        assert result["stopReason"] == "end_turn", result
        assert server.compactions == before_compactions + 1, server.compactions
        usage = [u for u in updates if u["sessionUpdate"] == "usage_update"]
        assert any(compaction(u) is None for u in usage)
        snapshot = compaction(usage[-1])
        assert snapshot is not None, usage
        assert set(snapshot) == {"count", "eventSequence", "kind", "beforeTokens",
                                 "afterTokens", "eventSummaryBytes", "retainedMessages",
                                 "compactedPrefixItems"}, snapshot
        assert snapshot["count"] == 1 and snapshot["eventSequence"] > 0
        assert snapshot["kind"] == "compaction"
        assert snapshot["beforeTokens"] >= effective_threshold
        assert snapshot["afterTokens"] < effective_threshold
        assert snapshot["eventSummaryBytes"] > 0 and snapshot["retainedMessages"] > 0
        assert snapshot["afterTokens"] == usage[-1]["used"]
        result, updates = call("session/prompt", {
            "sessionId": sid, "prompt": [{"type": "text", "text": "after"}]})
        assert result["stopReason"] == "end_turn"
        usage = [u for u in updates if u["sessionUpdate"] == "usage_update"]
        assert all(compaction(u) == snapshot for u in usage), usage
        live_tokens = usage[-1]["used"]

    with client(env) as call:
        _, updates = call("session/load", dict(params, sessionId=sid))
        usage = [u for u in updates if u["sessionUpdate"] == "usage_update"]
        assert len(usage) == 1
        assert usage[0]["used"] == live_tokens
        assert compaction(usage[0]) == snapshot, usage
        assert server.compactions == before_compactions + 1


if __name__ == "__main__":
    signal.alarm(30)
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        server.compactions = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for index, (threshold, input_tokens) in enumerate([
                (32768, 40000), (None, 210000), (196608, 200000)]):
            scenario = Path(root) / str(index)
            scenario.mkdir()
            exercise(scenario, server, threshold, input_tokens)
        print("Compaction provenance, replay, usage and checkpoint privacy passed")
