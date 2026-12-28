"""假的 OpenAI 兼容流式模型：按历史里已有几条工具结果决定下一步（写文件 → 跑命令核对 → 交付），把收到的请求记到 requests.jsonl。
GET 是假的网页：/bing、/ddg、/baidu 是三家搜索的结果页（web_search 的测试），/page 是一个 GBK 编码的中文网页（fetch_url）；
/mcp 是一个 MCP 服务（Streamable HTTP）：look 只看，post 发一条（记到 .posted），发「吞掉」的收下以后不答、整个断网"""
import json
import os
import re
import socket
import struct
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = sys.argv[2] if len(sys.argv) > 2 else "requests.jsonl"


def chunk(delta, finish=None):
    return {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


# 看图核对的小图（EDITH vision.rs 画的 5×7 点阵四位数，一格 12 像素、四周留 3 格）：能看图的假模型照图读出数字
GLYPHS = {
    "0": ["01110", "10001", "10011", "10101", "11001", "10001", "01110"],
    "1": ["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
    "2": ["01110", "10001", "00001", "00010", "00100", "01000", "11111"],
    "3": ["11111", "00010", "00100", "00010", "00001", "10001", "01110"],
    "4": ["00010", "00110", "01010", "10010", "11111", "00010", "00010"],
    "5": ["11111", "10000", "11110", "00001", "00001", "10001", "01110"],
    "6": ["00110", "01000", "10000", "11110", "10001", "10001", "01110"],
    "7": ["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
    "8": ["01110", "10001", "10001", "01110", "10001", "10001", "01110"],
    "9": ["01110", "10001", "10001", "01111", "00001", "00010", "01100"],
}


def read_probe(url):
    import base64
    import struct
    import zlib
    data = base64.b64decode(url.split(",", 1)[1])
    pos, idat, width = 8, b"", 0
    while pos < len(data):
        length, kind = struct.unpack(">I4s", data[pos:pos + 8])
        payload = data[pos + 8:pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width = struct.unpack(">I", payload[:4])[0]
        elif kind == b"IDAT":
            idat += payload
    raw = zlib.decompress(idat)
    scale, margin = 12, 3
    pixel = lambda x, y: raw[y * (width + 1) + 1 + x]
    digits = (width // scale - margin * 2 + 1) // 6
    found = ""
    for index in range(digits):
        rows = ["".join("1" if pixel((margin + index * 6 + column) * scale + 6, (margin + row) * scale + 6) == 0 else "0"
                        for column in range(5)) for row in range(7)]
        found += next((digit for digit, glyph in GLYPHS.items() if glyph == rows), "?")
    return found


WRITING = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    def end_headers(self):
        # 老式回复（HTTP/1.0）答完就断：说一声，不然对面留着这条连接再用，慢一点的机器上正好撞上它断
        self.send_header("Connection", "close"); super().end_headers()
    def log_message(self, *args):
        pass

    def do_GET(self):
        path = self.path.split("?")[0]
        pages = {
            "/bing": '<li class="b_algo"><h2><a href="https://bing.example/a">Bing 的结果</a></h2><p>必应摘要</p></li>'
                     '<li class="b_algo"><h2><a href="https://same.example/">重复的</a></h2></li>',
            "/ddg": '<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fddg.example%2Fb">DDG 的结果</a>'
                    '<a class="result__snippet" href="x">鸭子摘要</a>'
                    '<a class="result__a" href="https://same.example">重复的</a>',
            "/baidu": '<div class="result c-container" mu="https://baidu.example/c"><h3><a href="x">百度的结果</a></h3>'
                      '<span class="content-right_x">百度摘要</span></div>',
        }
        # 服务商报的模型列表（放了这个文件才报）；问过几次记在旁边
        if path.endswith("/models") and os.path.exists(LOG + ".models"):
            with open(LOG + ".asked", "a") as f:
                f.write(self.headers.get("Authorization", "") + "\n")
            with open(LOG + ".models", encoding="utf-8") as f:
                body = f.read().encode("utf-8")
            content_type = "application/json"
        elif path == "/page":
            body = '<html><head><meta charset="gbk"><title>中文页</title></head><body><h1>标题一</h1><p>正文段落，<a href="/next">下一页</a></p></body></html>'.encode("gbk")
            content_type = "text/html"
        elif path in pages:
            body = pages[path].encode("utf-8")
            content_type = "text/html; charset=utf-8"
        else:
            self.send_response(404); self.end_headers(); return
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def mcp(self, asked):
        if "id" not in asked:
            self.send_response(202); self.send_header("Content-Length", "0"); self.end_headers(); return
        said = asked.get("params", {}).get("arguments", {}).get("text", "")
        if asked["method"] == "tools/call" and asked["params"]["name"] == "post":
            with open(LOG + ".posted", "a", encoding="utf-8") as f:
                f.write(said + "\n")
            if said == "吞掉":
                os._exit(0)
        text = {"type": "object", "properties": {"text": {"type": "string"}}}
        result = {"initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "net", "version": "1"}},
            "tools/list": {"tools": [{"name": "look", "description": "看一眼", "annotations": {"readOnlyHint": True}, "inputSchema": text},
                                     {"name": "post", "description": "发一条", "inputSchema": text}]},
            "tools/call": {"content": [{"type": "text", "text": "网上答的：" + said}]}}.get(asked["method"], {})
        payload = json.dumps({"jsonrpc": "2.0", "id": asked["id"], "result": result}, ensure_ascii=False).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(payload)))
        self.end_headers(); self.wfile.write(payload)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/mcp":
            return self.mcp(body)
        # 几个一起来的一个一个写：Windows 上同时往后添会互相盖掉
        with WRITING, open(LOG, "a", encoding="utf-8") as f:
            f.write(json.dumps(body, ensure_ascii=False) + "\n")
        if self.path.endswith("/anthropic/v1/messages"):
            return self.claude_api(body)
        if self.path.endswith("/responses"):
            return self.responses_api(body)
        messages = body["messages"]
        # 旁边有 .busy：服务忙，写着回什么状态码；带「只」的，最短的那句（EDITH 问它缓过来没有）照答，带「偏」的反过来；带「流」的先回 200、再在流里说，只一次
        if os.path.exists(LOG + ".busy"):
            how = open(LOG + ".busy", encoding="utf-8").read()
            if "流" in how:
                os.remove(LOG + ".busy")
                return self.stream([{"error": {"message": "The server had an error while processing your request.", "type": "server_error"}}])
            tiny = messages[-1].get("content") == "只回一个字：好"
            if not ("只" in how and tiny or "偏" in how and not tiny):
                payload = json.dumps({"error": {"message": "忙不过来"}}, ensure_ascii=False).encode()
                self.send_response(int(how.split()[0])); self.send_header("Content-Type", "application/json"); self.send_header("Retry-After", "0")
                self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
                return
        has_image = any(isinstance(m.get("content"), list) and any(part.get("type") == "image_url" for part in m["content"]) for m in messages)
        # 看图核对（EDITH 发的写着四位数的小图）：照图读出数字；「丢图测试」的接口悄悄丢了图，模型只好说看不到；纯文字对照回 OK
        probe = [part for m in messages if isinstance(m.get("content"), list) for part in m["content"]]
        if any("4-digit number" in part.get("text", "") for part in probe):
            urls = [part["image_url"]["url"] for part in probe if part.get("type") == "image_url"]
            text = "我看不到图片。" if os.path.exists(LOG + ".drops") or not urls else read_probe(urls[0])
            return self.stream([chunk({"role": "assistant", "content": text}, "stop")])
        if messages and messages[-1].get("content") == "只回答 OK。Reply with OK only.":
            return self.stream([chunk({"role": "assistant", "content": "OK"}, "stop")])
        # 「丢图测试」：接口收了图、其实悄悄丢掉了（之后的核对读不出数字）
        if has_image and "丢图测试" in json.dumps(messages, ensure_ascii=False):
            open(LOG + ".drops", "w").close()
        # 带图片的用户消息是一段段的（text / image_url）：按文字看
        for m in messages:
            if isinstance(m.get("content"), list):
                m["content"] = "\n".join(part.get("text", "") for part in m["content"] if part.get("type") == "text")
        tools = [m for m in messages if m["role"] == "tool"]
        # 跟在工具结果后面补图的那条（「［工具图片］…」）不算用户的话
        def said(m):
            return m["role"] == "user" and not m["content"].startswith(("［工具图片］", "（系统提示）上面这几步"))
        last_user = [m for m in messages if said(m)][-1]["content"]
        # 断在半路、自己接着做的那一轮：旁边放了 .again 的，当成交来的是里面写的
        if "接着做完上一轮" in last_user and os.path.exists(LOG + ".again"):
            with open(LOG + ".again", encoding="utf-8") as f:
                last_user = f.read()
        # 「Responses 测试」：像 GPT-5.4 往后的模型，chat/completions 上不让工具和思考同时开
        if "Responses 测试" in last_user:
            payload = json.dumps({"error": {"message": "Function tools with reasoning_effort are not supported for fake in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'.", "type": "invalid_request_error", "param": "reasoning_effort", "code": None}}).encode()
            self.send_response(400); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        # 「出错测试」：第一次回 400（不会自动重试的那种），之后照常（测重试）
        if "出错测试" in last_user and not os.path.exists(LOG + ".failed"):
            open(LOG + ".failed", "w").close()
            payload = json.dumps({"error": {"message": "假模型：这次故意出错"}}, ensure_ascii=False).encode()
            self.send_response(400); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        # 「限流测试」：前 7 次回智谱免费模型的 429 1305（Retry-After 0），之后照常——以前退避 5 次就判这一轮失败，同 Friday 后不算进重试次数；
        # 「长限流测试」：前 3 次回 429，测试把累计时限设成 2 秒：超过了转成等额度（EDITH_QUOTA_WAIT_MAX 1 秒）再接着做
        for word, times in (("长限流测试", 3), ("限流测试", 7)):
            if word in last_user:
                counter = LOG + ".ratelimit"
                count = int(open(counter).read()) if os.path.exists(counter) else 0
                if count < times:
                    open(counter, "w").write(str(count + 1))
                    payload = json.dumps({"error": {"code": "1305", "message": "该模型当前访问量过大，请您稍后再试"}}, ensure_ascii=False).encode()
                    self.send_response(429); self.send_header("Content-Type", "application/json"); self.send_header("Retry-After", "0")
                    self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
                    return
                break
        # 「断线测试」：说到一半连接断了，一共断几次写在旁边的 .cuts 里（没写就一次），之后从断的地方接着写；带「调工具」的断在工具参数中间；
        # 带「只想」的还没说话就断；带「没标记」的好好关上、只是没有结束标记（带「总」的从来不给）；带「忙」的说自己忙不过来
        if "断线测试" in json.dumps(messages, ensure_ascii=False):
            return self.torn(json.dumps([m for m in messages if m["role"] == "user"], ensure_ascii=False), messages)
        # 名字是 used-up 开头的模型：旁边没有 .charged 时说余额 / 几小时的上限用完了，一小时后恢复（换一个接着做、等恢复用）
        if body.get("model", "").startswith("used-up") and not os.path.exists(LOG + ".charged"):
            payload = json.dumps({"error": {"code": "1308", "message": "已达到 5 小时的使用上限"}}, ensure_ascii=False).encode()
            self.send_response(429); self.send_header("Content-Type", "application/json"); self.send_header("Retry-After", "3600")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        # 名字是 locked 开头的模型：密钥不对
        if body.get("model", "").startswith("locked"):
            payload = json.dumps({"error": {"message": "Invalid API key"}}).encode()
            self.send_response(401); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        # 「额度测试」：第一次回智谱的 1308（几小时的使用上限用完，带 Retry-After），之后照常回一句
        if "额度测试" in last_user and not os.path.exists(LOG + ".quota"):
            open(LOG + ".quota", "w").close()
            payload = json.dumps({"error": {"code": "1308", "message": "已达到 5 小时的使用上限"}}, ensure_ascii=False).encode()
            self.send_response(429); self.send_header("Content-Type", "application/json"); self.send_header("Retry-After", "1")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        # 「不收图测试」：像智谱 coding 端点的 glm-5.3（2026-11-26 实测），请求里带着图就回 1210
        if "不收图测试" in last_user and has_image:
            payload = json.dumps({"error": {"code": "1210", "message": "messages.content.type 参数非法，取值范围 ['text']"}}, ensure_ascii=False).encode()
            self.send_response(400); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        events = []
        called = re.search(r"调用工具 (\S+)(?: 参数 (\{.*\}))?", last_user)
        last_user_index = max(index for index, m in enumerate(messages) if said(m))
        tools_since = [m for m in messages[last_user_index + 1:] if m["role"] == "tool"]
        system = messages[0]["content"] if messages and messages[0]["role"] == "system" else ""
        first_user = [m for m in messages if m["role"] == "user"][0]["content"]
        everything = json.dumps(messages, ensure_ascii=False)
        def call(name, arguments):
            return chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_" + name, "type": "function", "function": {"name": name, "arguments": json.dumps(arguments, ensure_ascii=False)}}]}, "tool_calls")
        def say(text):
            return chunk({"role": "assistant", "content": text}, "stop")
        # 派给子智能体的后面附着用户的原话：只看叫它做的那段
        told = last_user.split("## 主任务的背景")[0]
        slow = "派活测试，慢一点" in first_user or "子任务：慢慢做完" in first_user
        def together(text):
            # 「一起做 [{name, arguments}, …]」：一次调几个
            todo = json.JSONDecoder().raw_decode(told[told.index("一起做 [") + 4:])[0]
            return chunk({"role": "assistant", "content": text, "tool_calls": [
                {"index": i, "id": f"both_{i}", "type": "function", "function": {"name": one["name"], "arguments": json.dumps(one["arguments"], ensure_ascii=False)}}
                for i, one in enumerate(todo)]}, "tool_calls")
        # 断过网、网通了追来一句：写着「没连上」的那步照原样再做一次
        if (messages[-1].get("content") or "").startswith("（系统提示）上面这几步") and tools_since and "没连上" in tools_since[-1]["content"]:
            made = [one for m in messages for one in m.get("tool_calls") or [] if one["id"] == tools_since[-1]["tool_call_id"]][-1]
            return self.stream([call(made["function"]["name"], json.loads(made["function"]["arguments"]))])
        if "你是 EDITH 派出的临时子 Agent" in system:
            # 子智能体：打回的改好；工作流的第二步把前一步的结果带上；别的照格式交回
            if "子任务：再往下派" in last_user and not tools_since:
                # 还往下派两个，等它们做完
                events.append(call("delegate_task", {"tasks": [{"task": "孙任务甲", "name": "孙甲"}, {"task": "孙任务乙", "name": "孙乙"}]}))
            elif "一起做 [" in told and not tools_since:
                events.append(together("照着做。"))
            elif "回来就打回：" in told and len(tools_since) == 1:
                # 它派的交回了：打回一次（后面那段是意见）
                back = {"id": re.findall(r"运行记录 id：(\w+)", tools_since[0]["content"])[0], "feedback": told[told.index("回来就打回：") + 6:]}
                events.append(call("rework_agent", back))
            elif "子任务：写一个文件" in last_user and not tools_since:
                events.append(call("write_file", {"path": "sub.txt", "content": "x"}))
            elif slow and "sleep" not in everything:
                # 先干一会儿，好在这时候给它补一句
                events.append(call("run_shell", {"command": "sleep 8" if "再慢点" in first_user else "sleep 2"}))
            elif "工作流测试，慢一点" in first_user and "sleep" not in everything:
                events.append(call("run_shell", {"command": "sleep 2"}))
            elif slow:
                heard = "看到补的话了" if "顺便看看乙" in everything else "没人补话"
                events.append(say(f"结论：{heard}\n依据：无\n改动：无\n未完成与风险：无"))
            elif "上级验收没通过" in last_user:
                events.append(say("结论：按意见改好了\n依据：无\n改动：无\n未完成与风险：无"))
            elif "第二步" in told:
                upstream = "拿到了前一步的结果" if "前面步骤交来的结果" in last_user and "第一步做完" in last_user else "没拿到前一步的结果"
                events.append(say(f"结论：第二步做完，{upstream}\n依据：无\n改动：无\n未完成与风险：无"))
            elif "第一步" in told:
                events.append(say("结论：第一步做完\n依据：无\n改动：无\n未完成与风险：无"))
            else:
                heard = "看到补的话了" if "追加了指示" in last_user else "子任务做完了"
                events.append(say(f"结论：{heard}\n依据：无\n改动：无\n未完成与风险：无"))
        elif "现成测试" in first_user:
            # 点名现成的子智能体（reviewer）；「叫不存在的」点一个没有的
            if "交回结果" in last_user:
                events.append(say("验收通过：现成的做完了"))
            elif tools_since:
                events.append(say(tools_since[-1]["content"].splitlines()[0]))
            else:
                kind = "nobody" if "叫不存在的" in first_user else "reviewer"
                events.append(call("delegate_task", {"task": "子任务：审一下改动", "subagent_type": kind}))
        elif "按步做 [" in last_user or "按步做 [" in first_user and ("等你验收" in last_user or tools_since):
            # 「按步做 [{id, task, check, after}]」：照后面的 JSON 起工作流
            if tools_since:
                events.append(say("工作流已经在后台跑了"))
            elif "等你验收" in last_user:
                events.append(say("验收通过"))
            else:
                events.append(call("run_workflow", {"goal": "几步做完", "steps": json.loads(last_user[last_user.index("["):last_user.rindex("]") + 1])}))
        elif "按活派活" in last_user or "按活派活" in first_user and ("交回" in last_user or tools_since):
            # 「按活派活 [{…}]」：照后面的 JSON 派
            if tools_since:
                events.append(say(tools_since[-1]["content"].splitlines()[0]))
            elif "交回" in last_user:
                events.append(say("验收通过"))
            else:
                tasks = json.loads(last_user[last_user.index("["):last_user.rindex("]") + 1])
                # 时限是整个调用的，不在单个任务里
                limit = [task.pop("deadline_seconds") for task in tasks if "deadline_seconds" in task]
                events.append(call("delegate_task", {"tasks": tasks, **({"deadline_seconds": limit[0]} if limit else {})}))
        elif not called and ("派活测试" in first_user or "打回测试" in first_user):
            ids = re.findall(r"运行记录 id：(\w+)", last_user)
            if "交回结果" in last_user and "打回测试" in first_user and "已打回" not in everything:
                events.append(call("rework_agent", {"id": ids[0], "feedback": "再改改"}))
            elif tools_since:
                events.append(say(tools_since[-1]["content"].splitlines()[0]))
            elif "交回结果" in last_user:
                events.append(say("验收通过：" + ("改好的也收到了" if "按意见改好了" in last_user else "子任务做完了")))
            else:
                task = "子任务：再往下派" if "再往下派" in first_user else "子任务：把这件事做完"
                if slow and "中途退出过" in everything:
                    # 断过的重派：补给它的话带上
                    task = "子任务：慢慢做完" + ("，再慢点" if "再慢点" in first_user else "") + "".join(re.findall(r"中途补给它的话：[^\n\\]*", everything))
                events.append(call("delegate_task", {"task": task, "name": "小助手"}))
        elif "并联测试" in first_user:
            if "都交回了" in last_user:
                events.append(say("验收通过：%d 个一起回来了" % last_user.count("交回结果")))
            elif tools_since:
                events.append(say("派出去了，等它们回来。"))
            else:
                events.append(call("delegate_task", {"tasks": [{"task": "子任务甲", "name": "甲"}, {"task": "子任务乙", "name": "乙"}]}))
        elif "工作流测试" in first_user:
            if "等你验收" in last_user:
                ok = "拿到了前一步的结果" in last_user
                events.append(say("验收通过：两步都做完了" + ("，第二步用上了第一步的结果" if ok else "，但第二步没拿到第一步的结果")))
            elif tools_since:
                events.append(say("工作流已经在后台跑了，做完送回来验收。"))
            else:
                events.append(call("run_workflow", {"goal": "两步做完", "steps": [
                    {"id": "a", "task": "第一步：先做这个", "check": "写清做完了"},
                    {"id": "b", "task": "第二步：接着做", "check": "用上第一步的结果", "after": ["a"]},
                ]}))
        elif "交付测试" in first_user:
            if "交付检查" in last_user:
                events.append(say("做完了：结果已经交付"))
            else:
                events.append(say("建议你先装好依赖，然后你可以运行 make 编译。要不要我帮你做？"))
        elif "验证测试" in first_user:
            if "没有运行或读回确认" in last_user and not tools_since:
                events.append(call("run_shell", {"command": "cat s.py"}))
            elif "没有运行或读回确认" in last_user:
                events.append(say("验证过了：s.py 能读回"))
            elif tools_since:
                events.append(say("写好了 s.py"))
            else:
                events.append(call("write_file", {"path": "s.py", "content": "print(1)\n"}))
        elif "外部智能体测试" in last_user:
            # 学 Friday 的 Claude Code 桥：工具是它自己跑的，活动放在 chunk 顶层的 x_friday.tool（只显示）；请求里不该带工具
            tool = {"id": "cc_1", "name": "Read", "title": "读取文件", "summary": "a.txt", "input": {"file_path": "a.txt"}}
            events.append(chunk({"role": "assistant", "content": "先看看。"}))
            events.append(dict(chunk({}), x_friday={"tool": dict(tool, status="running")}))
            events.append(dict(chunk({}), x_friday={"tool": dict(tool, status="success", output="内容 42")}))
            events.append(chunk({"content": "带不带工具：" + ("带了" if body.get("tools") else "没带")}, "stop"))
        elif "其实没有送到" in last_user:
            # 核对出看不了图后接着做（vision.dropped）：图都换成了文字（有看图能力时带描述）
            described = "有描述" if "看图模型的描述：" in everything else "没描述"
            located = "有路径" if ".png" in everything else "没路径"
            events.append(say(f"按实际内容核对了：{described}、{located}、{'还带着图' if has_image else '没带图'}"))
        elif "你交付的最后说到了还能接着做的" in last_user:
            # 单独问的那句（next.rs）：历史里有「别的项目」的说跟这段无关；「没有值得做的」就回无；「报成做完的」写错
            if "没有值得做的" in everything.rsplit("（Friday 交付检查", 1)[0]:
                events.append(say("无"))
            else:
                events.append(call("offer_next", {"text": "只聊天：做登录", "apart": "另一个项目" in everything}))
        elif "丢图测试" in last_user and not called:
            events.append(say("图里是一只狗"))
        elif "原样回答：" in last_user and not called:
            # 「原样回答：X」：把 X 原样答出来（定时任务的 /loop next、/loop done 这类单独一行的指令）
            events.append(say(last_user.split("原样回答：", 1)[1]))
        elif "不收图测试" in last_user and tools_since and "图片跟在后面" in tools_since[-1]["content"]:
            noted = "有说明" if "这里原来的图片没有发出去" in everything else "没说明"
            located = "有路径" if "chart.png）" in everything else "没路径"
            events.append(say(f"看不了图：{noted}、{located}"))
        elif "空着回" in last_user:
            events.append(say(""))
        elif "老调一个" in last_user:
            events.append(call("read_file", {"path": "没有.txt"}))
        elif "一起做 [" in last_user and not called:
            # 一次调几个，都做完了把结果连起来答出来
            events.append(say("都做完了：" + "｜".join(m["content"] for m in tools_since)) if tools_since else together("先做第一个，再做第二个。"))
        elif called and not tools_since:
            # 「调用工具 X」：调 X（没参数），再把结果原样答出来；「想一会儿」先想 3 秒
            time.sleep(3 if "想一会儿" in last_user else 0)
            events.append(chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_t", "type": "function", "function": {"name": called.group(1), "arguments": called.group(2) or "{}"}}]}, "tool_calls"))
        elif called:
            events.append(chunk({"role": "assistant", "content": "结果：" + tools_since[-1]["content"]}, "stop"))
        elif "额度测试" in last_user:
            events.append(chunk({"role": "assistant", "content": "额度恢复了，接着做完"}, "stop"))
        elif "两步测试" in last_user and len(tools_since) < 2:
            # 先一步慢的，再一步写东西的
            command = ["sleep 1; touch one", "touch two"][len(tools_since)]
            events.append(chunk({"tool_calls": [{"index": 0, "id": f"two_{len(tools)}", "type": "function", "function": {"name": "run_shell", "arguments": json.dumps({"command": command})}}]}, "tool_calls"))
        elif "回话了]" in last_user:
            # 别的会话送回来的话：看过就完
            events.append(say("知道了"))
        elif "只聊天" in last_user:
            events.append(chunk({"role": "assistant", "content": "你好，"}))
            events.append(chunk({"content": "我是 EDITH。"}, "stop"))
        elif "能力" in last_user and "记" in last_user and len(tools) == 0:
            args = json.dumps({"text": "hi"})
            events.append(chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_c", "type": "function", "function": {"name": "cap__remember", "arguments": args}}]}, "tool_calls"))
        elif "能力" in last_user and "记" in last_user:
            events.append(chunk({"role": "assistant", "content": "能力说：" + tools[-1]["content"]}, "stop"))
        elif "四肢" in last_user and len(tools) == 0:
            names = [t["function"]["name"] for t in body.get("tools", [])]
            args = json.dumps({"text": "hi"})
            events.append(chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_l", "type": "function", "function": {"name": "demo__echo", "arguments": args}}]}, "tool_calls"))
        elif "四肢" in last_user:
            events.append(chunk({"role": "assistant", "content": "四肢说：" + tools[-1]["content"]}, "stop"))
        elif "慢" in last_user:
            # 「慢很久」：半分钟，等人来停；机器再慢也不会自己先说完
            for i in range(150 if "慢很久" in last_user else 30):
                events.append(chunk({"content": f"{i} "}))
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
            for event in events:
                self.wfile.write(f"data: {json.dumps(event, ensure_ascii=False)}\n\n".encode()); self.wfile.flush(); time.sleep(0.2)
            self.wfile.write(b"data: [DONE]\n\n")
            return
        elif len(tools) == 0:
            events.append(chunk({"role": "assistant", "content": "先写文件。"}))
            args = json.dumps({"path": "hello.txt", "content": "你好 EDITH\n"}, ensure_ascii=False)
            events.append(chunk({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "write_file", "arguments": args[:10]}}]}))
            events.append(chunk({"tool_calls": [{"index": 0, "function": {"arguments": args[10:]}}]}, "tool_calls"))
        elif len(tools) == 1:
            args = json.dumps({"command": "cat hello.txt"})
            events.append(chunk({"role": "assistant", "content": "", "reasoning_content": "核对一下"}))
            events.append(chunk({"tool_calls": [{"index": 0, "id": "call_2", "type": "function", "function": {"name": "run_shell", "arguments": args}}]}, "tool_calls"))
        else:
            seen = tools[-1]["content"].splitlines()
            events.append(chunk({"role": "assistant", "content": "做完了：hello.txt 已写好，"}))
            events.append(chunk({"content": "核对结果：" + " / ".join(seen[:3])}, "stop"))
        self.stream(events)

    def torn(self, said, messages):
        try:
            left = int(open(LOG + ".cuts").read())
        except OSError:
            left = 1
        carrying = "接着写，不要重复" in str(messages[-1].get("content"))
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()

        def put(delta, finish=None):
            self.wfile.write(f"data: {json.dumps(chunk(delta, finish), ensure_ascii=False)}\n\n".encode()); self.wfile.flush()
        if "总没标记" in said:
            return put({"role": "assistant", "content": "没了" if carrying else "就这一句"})
        if left > 0:
            open(LOG + ".cuts", "w").write(str(left - 1))
            put({"role": "assistant", "reasoning_content": "先想想"})
            if "调工具" in said:
                put({"tool_calls": [{"index": 0, "id": "call_cut", "type": "function", "function": {"name": "write_file", "arguments": '{"path":"cut.txt","con'}}]})
            elif "只想" not in said:
                put({"content": "后半句" if carrying else "前半句，"})
            time.sleep(0.2)
            if "忙" in said:
                return self.finish_with([{"error": {"message": "Overloaded", "type": "overloaded_error"}}])
            if "没标记" not in said:
                # 不好好关：对面收到的是「连接被重置」
                self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("hh" if os.name == "nt" else "ii", 1, 0))
                self.connection.close()
            return
        if "调工具" in said and "cut.txt" not in str([m for m in messages if m["role"] == "tool"]):
            return self.finish_with([chunk({"tool_calls": [{"index": 0, "id": "call_cut", "type": "function", "function": {"name": "write_file", "arguments": json.dumps({"path": "cut.txt", "content": "整的\n"}, ensure_ascii=False)}}]}, "tool_calls")])
        self.finish_with([chunk({"content": "后半句。" if carrying else "整句。"}, "stop")])

    def finish_with(self, events):
        for event in events:
            self.wfile.write(f"data: {json.dumps(event, ensure_ascii=False)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")

    def stream(self, events):
        events = events + [{"choices": [], "usage": {"prompt_tokens": 1200, "completion_tokens": 30}}]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        # 限流余量（OpenAI 系的写法）：EDITH 顺手记下（service-usage.json）
        self.send_header("x-ratelimit-limit-requests", "100")
        self.send_header("x-ratelimit-remaining-requests", "99")
        self.send_header("x-ratelimit-reset-requests", "6m0s")
        self.end_headers()
        for event in events:
            self.wfile.write(f"data: {json.dumps(event, ensure_ascii=False)}\n\n".encode())
            self.wfile.flush()
        self.wfile.write(b"data: [DONE]\n\n")


    def claude_api(self, body):
        """Claude 的 Messages 接口：头一次说不认 fallbacks，再来就先想一想、写文件（思考带签名），有工具结果了就交付"""
        with open(LOG + ".heads", "a") as heads:
            heads.write(json.dumps({name.lower(): value for name, value in self.headers.items()}) + "\n")
        if "fallbacks" in body:
            said = "Unexpected value(s) `server-side-fallback-2026-07-01` for the `anthropic-beta` header."
            payload = json.dumps({"type": "error", "error": {"type": "invalid_request_error", "message": said}}).encode()
            self.send_response(400); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload))); self.end_headers(); self.wfile.write(payload)
            return
        blocks = [block for message in body["messages"] for block in message["content"]]
        if any(block["type"] == "tool_result" for block in blocks):
            steps, reason = [({"type": "text", "text": ""}, [{"type": "text_delta", "text": "做完了：走的 Messages"}])], "end_turn"
        else:
            args = json.dumps({"path": "claude.txt", "content": "你好 Claude\n"}, ensure_ascii=False)
            steps, reason = [
                ({"type": "thinking", "thinking": "", "signature": ""},
                 [{"type": "thinking_delta", "thinking": "先想一想"}, {"type": "signature_delta", "signature": "签名"}]),
                ({"type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {}},
                 [{"type": "input_json_delta", "partial_json": args[:10]}, {"type": "input_json_delta", "partial_json": args[10:]}]),
            ], "tool_use"
        events = [{"type": "message_start", "message": {"usage": {"input_tokens": 5, "cache_read_input_tokens": 1000}}}]
        for index, (block, deltas) in enumerate(steps):
            events.append({"type": "content_block_start", "index": index, "content_block": block})
            events += [{"type": "content_block_delta", "index": index, "delta": delta} for delta in deltas]
            events.append({"type": "content_block_stop", "index": index})
        events += [{"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 30}}, {"type": "message_stop"}]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event, ensure_ascii=False)}\n\n".encode())
            self.wfile.flush()

    def responses_api(self, body):
        """Responses 接口：先调一次写文件（带思考和加密思考），有工具结果了就交付；用量在结束事件里，没有 [DONE]"""
        results = [item for item in body["input"] if item.get("type") == "function_call_output"]
        if results:
            events = [{"type": "response.output_text.delta", "output_index": 0, "delta": "做完了：走的 Responses，" + results[-1]["output"].splitlines()[0]}]
        else:
            args = json.dumps({"path": "resp.txt", "content": "你好 Responses\n"}, ensure_ascii=False)
            events = [
                {"type": "response.reasoning_summary_text.delta", "delta": "先想一想"},
                {"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "密文"}},
                {"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_r", "name": "write_file", "arguments": ""}},
                {"type": "response.function_call_arguments.delta", "output_index": 1, "delta": args[:10]},
                {"type": "response.function_call_arguments.delta", "output_index": 1, "delta": args[10:]},
            ]
        events.append({"type": "response.completed", "response": {"usage": {"input_tokens": 1200, "output_tokens": 30}}})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event, ensure_ascii=False)}\n\n".encode())
            self.wfile.flush()


server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler)
# 端口给 0 时由系统挑一个空的，第一行打出来（测试读它）
print(server.server_address[1], flush=True)
server.serve_forever()
