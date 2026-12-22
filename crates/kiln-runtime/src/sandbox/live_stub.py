"""The provider's stand-in for Kiln's live tests (`live_testkit`): HTTPS on port 443, made-up answers, no model.

Every request is appended to /stub/requests.jsonl. A Messages request of a station's Claude (one that offers the
StructuredOutput tool) is answered with the turn of /stub/turns.json that its number of assistant messages names, where
"{sha}" stands for the last commit id in the conversation. Any other gets the text "ok".
"""

import http.server
import itertools
import json
import re
import ssl

LOG = open("/stub/requests.jsonl", "a", buffering=1, encoding="utf-8")
# Claude takes answers with one id for parts of one message.
IDS = itertools.count()


def turn(request):
    if not any(tool.get("name") == "StructuredOutput" for tool in request.get("tools", [])):
        return [{"type": "text", "text": "ok"}]
    messages = request["messages"]
    with open("/stub/turns.json", encoding="utf-8") as file:
        turns = json.load(file)
    done = sum(message["role"] == "assistant" for message in messages)
    if done >= len(turns):
        return [{"type": "text", "text": "done"}]
    text = json.dumps(turns[done])
    if "{sha}" in text:
        shas = re.findall(r"\b[0-9a-f]{40}\b", json.dumps(messages))
        text = text.replace("{sha}", shas[-1] if shas else "no-sha-seen")
    return [{"id": f"toolu_{done}", **block} if block["type"] == "tool_use" else block for block in json.loads(text)]


def events(message):
    """The message as the Messages API streams it."""
    blocks, usage = message["content"], message["usage"]
    start = {**message, "content": [], "stop_reason": None, "usage": {**usage, "output_tokens": 1}}
    yield {"type": "message_start", "message": start}
    for index, block in enumerate(blocks):
        if block["type"] == "tool_use":
            empty, delta = {**block, "input": {}}, {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
        else:
            empty, delta = {**block, "text": ""}, {"type": "text_delta", "text": block["text"]}
        yield {"type": "content_block_start", "index": index, "content_block": empty}
        yield {"type": "content_block_delta", "index": index, "delta": delta}
        yield {"type": "content_block_stop", "index": index}
    ending = {"stop_reason": message["stop_reason"], "stop_sequence": None}
    yield {"type": "message_delta", "delta": ending, "usage": {"output_tokens": usage["output_tokens"]}}
    yield {"type": "message_stop"}


class Stub(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0))).decode()
        headers = {name.lower(): value for name, value in self.headers.items()}
        LOG.write(json.dumps({"method": self.command, "path": self.path, "headers": headers, "body": body}) + "\n")
        path = self.path.split("?")[0]
        if path == "/v1/messages":
            request = json.loads(body)
            content = turn(request)
            message = {
                "id": f"msg_stub_{next(IDS)}",
                "type": "message",
                "role": "assistant",
                "model": request["model"],
                "content": content,
                "stop_reason": "tool_use" if content[-1]["type"] == "tool_use" else "end_turn",
                "stop_sequence": None,
                "usage": {"input_tokens": 7, "output_tokens": 5},
            }
            if request.get("stream"):
                return self.stream(message)
            return self.send(message)
        return self.send({"input_tokens": 7} if path.endswith("/count_tokens") else {})

    def send(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def stream(self, message):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()
        for event in events(message):
            data = f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode()
            self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
        self.wfile.write(b"0\r\n\r\n")

    do_GET = do_HEAD = do_POST = answer

    def log_message(self, *args):
        pass


context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/stub/leaf.pem", "/stub/leaf.key")
server = http.server.ThreadingHTTPServer(("0.0.0.0", 443), Stub)
server.socket = context.wrap_socket(server.socket, server_side=True)
open("/stub/ready", "w").close()
server.serve_forever()
