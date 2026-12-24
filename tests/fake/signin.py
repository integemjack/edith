"""要登录的 MCP 服务（Streamable HTTP + OAuth 2.1）：一个 whoami 工具。起来先打出端口。
/revoke 作废现在的令牌（试「被拒了续一次」）；/count 回发过几次令牌"""
import base64, hashlib, json, sys, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlencode, urlparse

CLIENTS, CODES, TOKENS, REFRESH = {}, {}, set(), set()
ISSUED = [0]

class Handler(BaseHTTPRequestHandler):
    def end_headers(self):
        # 老式回复（HTTP/1.0）答完就断：说一声，不然对面留着这条连接再用，慢一点的机器上正好撞上它断
        self.send_header("Connection", "close"); super().end_headers()
    def log_message(self, *_): pass
    def reply(self, status, body=None, headers=()):
        data = b"" if body is None else json.dumps(body, ensure_ascii=False).encode()
        self.send_response(status)
        for key, value in headers: self.send_header(key, value)
        self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
    def base(self): return f"http://127.0.0.1:{self.server.server_port}"
    def do_GET(self):
        url = urlparse(self.path); query = {k: v[0] for k, v in parse_qs(url.query).items()}
        if url.path == "/meta": return self.reply(200, {"resource": self.base() + "/mcp", "authorization_servers": [self.base() + "/auth"], "scopes_supported": ["read", "write"]})
        if url.path == "/.well-known/oauth-authorization-server/auth":
            return self.reply(200, {k: f"{self.base()}/auth/{v}" for k, v in {"authorization_endpoint": "authorize", "token_endpoint": "token", "registration_endpoint": "register"}.items()})
        if url.path == "/auth/authorize":
            assert query["redirect_uri"] in CLIENTS[query["client_id"]] and query["code_challenge_method"] == "S256" and query["scope"] == "read write" and query["resource"] == self.base() + "/mcp"
            code = uuid.uuid4().hex; CODES[code] = query
            return self.reply(302, headers=[("Location", query["redirect_uri"] + "?" + urlencode({"code": code, "state": query["state"]}))])
        if url.path == "/revoke": TOKENS.clear(); return self.reply(200, {})
        if url.path == "/count": return self.reply(200, ISSUED[0])
        self.reply(404)
    def issue(self):
        ISSUED[0] += 1; token, refresh = uuid.uuid4().hex, uuid.uuid4().hex
        TOKENS.add(token); REFRESH.clear(); REFRESH.add(refresh)
        self.reply(200, {"access_token": token, "refresh_token": refresh, "token_type": "Bearer", "expires_in": 3600})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        if self.path == "/auth/register":
            asked = json.loads(body); client = uuid.uuid4().hex; CLIENTS[client] = asked["redirect_uris"]
            return self.reply(201, {"client_id": client})
        if self.path == "/auth/token":
            form = {k: v[0] for k, v in parse_qs(body).items()}
            if form["grant_type"] == "refresh_token":
                return self.issue() if form["refresh_token"] in REFRESH else self.reply(400, {"error": "invalid_grant"})
            asked = CODES.pop(form["code"], None)
            proof = base64.urlsafe_b64encode(hashlib.sha256(form["code_verifier"].encode()).digest()).rstrip(b"=").decode()
            good = asked and asked["code_challenge"] == proof and asked["redirect_uri"] == form["redirect_uri"] and asked["client_id"] == form["client_id"]
            return self.issue() if good else self.reply(400, {"error": "invalid_grant", "error_description": "code 不对"})
        if self.headers.get("Authorization", "").removeprefix("Bearer ") not in TOKENS:
            return self.reply(401, {}, [("WWW-Authenticate", f'Bearer resource_metadata="{self.base()}/meta"')])
        asked = json.loads(body); method = asked.get("method")
        if "id" not in asked: return self.reply(202)
        result = {"initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "signin", "version": "1"}},
            "tools/list": {"tools": [{"name": "whoami", "description": "我是谁", "inputSchema": {"type": "object", "properties": {}}}]},
            "tools/call": {"content": [{"type": "text", "text": "登录的人"}]}}.get(method, {})
        self.reply(200, {"jsonrpc": "2.0", "id": asked["id"], "result": result})

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_port, flush=True)
server.serve_forever()
