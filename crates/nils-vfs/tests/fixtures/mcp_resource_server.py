import json, sys

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        params = message.get("params") or {}
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": params.get("protocolVersion", "2026-07-28"),
            "capabilities": {"resources": {}},
            "serverInfo": {"name": "nils-fixture", "version": "0.1.0"},
        }})
    elif method in ("notifications/initialized", "notifications/cancelled"):
        continue
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": request_id, "result": {}})
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": request_id, "result": {"resources": [
            {"uri": "mem://hello", "name": "hello", "mimeType": "text/plain"}
        ]}})
    elif method == "resources/read":
        uri = (message.get("params") or {}).get("uri", "mem://hello")
        send({"jsonrpc": "2.0", "id": request_id, "result": {"contents": [
            {"uri": uri, "mimeType": "text/plain", "text": "hello from mcp"}
        ]}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": request_id, "result": {}})
    else:
        send({"jsonrpc": "2.0", "id": request_id, "error": {
            "code": -32601, "message": "unsupported: " + str(method)
        }})
