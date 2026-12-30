"""Small Responses SSE fixture for the adapter's loopback tests."""
import json
import uuid


def text(item):
    return ''.join(part.get('text', '') for part in item.get('content', []))


class Stream:
    def __init__(self, server):
        self.server = server
        self.seq = 0
        self.response = dict(id="resp_" + uuid.uuid4().hex, model="test",
                             created_at=0, object="response", output=[])
        self.mid = "msg_" + uuid.uuid4().hex
        assert server.path == "/v1/responses"
        server.send_response(200)
        server.send_header("Content-Type", "text/event-stream")
        server.end_headers()
        self.send("response.created", response=dict(self.response, status="in_progress"))

    def send(self, kind, **fields):
        event = dict(type=kind, sequence_number=self.seq, **fields)
        self.seq += 1
        self.server.wfile.write(f"event: {kind}\ndata: {json.dumps(event)}\n\n".encode())

    def delta(self, chunk):
        self.send("response.output_text.delta", item_id=self.mid,
                  content_index=0, output_index=0, delta=chunk, logprobs=[])

    def tool(self, key, name, arguments):
        item = dict(type="function_call", id="fc_" + key, call_id=key, name=name)
        self.send("response.output_item.added", output_index=0,
                  item=dict(item, arguments="", status="in_progress"))
        for delta in (arguments[:5], arguments[5:]):
            self.send("response.function_call_arguments.delta", item_id=item['id'],
                      output_index=0, delta=delta)
        self.send("response.output_item.done", output_index=0,
                  item=dict(item, arguments=arguments, status="completed"))

    def finish(self, reason=None):
        status = 'incomplete' if reason else 'completed'
        if reason:
            self.response['incomplete_details'] = {'reason': reason}
        self.send('response.' + status, response=dict(self.response, status=status))
