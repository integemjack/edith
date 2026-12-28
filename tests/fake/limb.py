"""最小的 stdio MCP 服务：一个 echo 工具（text 是「退出」「卡死」时照做，「上网 端口」先去连那个端口，连不上就说没做成）"""
import json, socket, sys, time

sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8")
sys.stderr.reconfigure(encoding="utf-8")
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "原样返回 text", "annotations": {"readOnlyHint": True}, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}
    elif method == "tools/call":
        said = msg["params"]["arguments"].get("text", "")
        if said == "退出":
            sys.exit("少了 API_KEY")
        if said == "卡死":
            time.sleep(60)
        result = {"content": [{"type": "text", "text": "四肢回声：" + msg["params"]["arguments"].get("text", "")}]}
        if said.startswith("上网 "):
            try:
                socket.create_connection(("127.0.0.1", int(said[3:])), 5).close()
            except OSError:
                result = {"content": [{"type": "text", "text": "fetch failed"}], "isError": True}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "no"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}, ensure_ascii=False), flush=True)
