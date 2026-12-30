"""Exercise real ACP stdio and HTTP using a loopback-only SSE server."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from queue import Queue
import subprocess
import threading
import signal
import tempfile

requests = Queue()
release = threading.Event()
first_chunk = threading.Event()


class Server(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.put((self.path, self.headers.get("Authorization"), body))
        if body["messages"][-1]["content"] == "wait":
            release.wait(10)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for content, reason in [("Hello", None), (" world", None), ("", "stop")]:
            choice = {"delta": {"content": content}, "finish_reason": reason}
            data = json.dumps({"choices": [choice]})
            self.wfile.write(f"data: {data}\n\n".encode())
            if content == "Hello":
                # The first ACP update must arrive before the second HTTP delta.
                if not first_chunk.wait(4):
                    return
        self.wfile.write(b"data: [DONE]\n\n")


def run(proc):
    def send(method, params, n=None):
        msg = dict(jsonrpc="2.0", method=method, params=params)
        if n is not None:
            msg["id"] = n
        print(json.dumps(msg), file=proc.stdin, flush=True)

    def receive(n):
        chunks = []
        while True:
            line = proc.stdout.readline()
            assert line, proc.poll()
            msg = json.loads(line)
            assert "error" not in msg, msg
            if "id" in msg:
                assert msg["id"] == n
                return msg["result"], chunks
            assert msg["method"] == "session/update", msg
            update = msg["params"]["update"]
            assert update["sessionUpdate"] == "agent_message_chunk"
            chunks.append(update["content"]["text"])
            if chunks == ["Hello"]:
                first_chunk.set()

    send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}, 1)
    assert receive(1)[0]["protocolVersion"] == 1
    send("session/new", {"cwd": os.getcwd(), "mcpServers": []}, 2)
    sid = receive(2)[0]["sessionId"]
    for i, text in enumerate(["one", "two", "wait", "again"], 3):
        first_chunk.clear()
        send("session/prompt", {"sessionId": sid, "prompt": [
            {"type": "text", "text": text}]}, i)
        path, auth, body = requests.get(timeout=5)
        assert path == "/v1/chat/completions" and auth == "Bearer dummy"
        assert body["model"] == "test" and body["stream"] is True
        assert body["chat_template_kwargs"] == {"reasoning_effort": "high"}
        assert body["max_tokens"] == 8192
        assert body["thinking_budget"] == 2048 and "tools" in body
        if i == 3: print("Tools", [t["function"]["name"] for t in body["tools"]])
        messages = body["messages"]
        assert messages[-1]["content"] == text, messages
        if i == 3:
            assert len(messages) == 2 and messages[0]["role"] == "system"
            print("System prompt bytes:", len(messages[0]["content"].encode()))
        if i == 4:
            assert messages[-2] == {"role": "assistant", "content": "Hello world"}
        if text == "wait":
            send("session/cancel", {"sessionId": sid})
            assert receive(i)[0]["stopReason"] == "cancelled"
            release.set()
        else:
            result, chunks = receive(i)
            assert result["stopReason"] == "end_turn"
            assert "".join(chunks) == "Hello world", chunks


if __name__ == "__main__":
    signal.alarm(20)
    with tempfile.TemporaryDirectory() as state, ThreadingHTTPServer(("127.0.0.1", 0), Server) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(os.environ, HALTER_ACP_STATE=state, OMLX_MODEL="test", OMLX_API_KEY="dummy",
                   OMLX_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
        env.pop("OMLX_EXTRA_BODY", None)
        env.pop("HALTER_SYSTEM_PROMPT", None)
        with subprocess.Popen(["target/debug/halter-acp"], env=env, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                run(proc)
            finally:
                release.set()
                proc.stdin.close()
                proc.wait(timeout=3)
        assert proc.returncode == 0
