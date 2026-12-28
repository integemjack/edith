//! 端到端：假模型（tests/fake/model.py，OpenAI 兼容的流式接口）+ 假能力（tests/fake/cap.py）跑 edith 命令行
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use common::{command, edith, fake, fake_model, python, scratch, text};
use serde_json::{Value, json};

#[test]
fn writes_checks_and_delivers() {
    let (work, home) = scratch("work");
    let model = fake_model(&home.join("requests.jsonl"));
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), "写个 hello.txt 然后核对"]);
    assert!(output.status.success(), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("做完了：hello.txt 已写好"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("hello.txt")).unwrap(), "你好 EDITH\n");
    // 会话存下了，系统提示里没有缺的参数
    let sessions = edith(&home, model.port, &work, &["sessions"]);
    assert!(String::from_utf8_lossy(&sessions.stdout).contains("写个 hello.txt 然后核对"), "{}", text(&sessions));
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert_eq!(requests.lines().count(), 3);
    assert!(!requests.contains("【缺"), "提示词缺参数：{requests}");
}

#[test]
fn switches_to_responses_when_the_model_asks() {
    let (work, home) = scratch("responses");
    let model = fake_model(&home.join("requests.jsonl"));
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), "Responses 测试：写个文件"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("做完了：走的 Responses"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("resp.txt")).unwrap(), "你好 Responses\n");
    let requests: Vec<Value> =
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(requests[0].get("messages").is_some(), "先走 chat/completions");
    assert!(requests[1..].iter().all(|request| request.get("input").is_some() && request.get("messages").is_none()));
    // 第二段：思考、工具调用、结果按顺序带回去
    let input = requests[2]["input"].as_array().unwrap();
    let at = |kind: &str| input.iter().position(|item| item["type"] == kind).unwrap_or_else(|| panic!("没有 {kind}：{input:?}"));
    assert!(at("reasoning") < at("function_call") && at("function_call") < at("function_call_output"));
    assert_eq!(input[at("reasoning")]["encrypted_content"], "密文");
    assert_eq!(input[at("function_call")]["call_id"], "call_r");
}

/// Claude 自己的接口：地址里带 /anthropic 的就走；不认的可选项去掉再发，思考连签名原样带回去
#[test]
fn speaks_to_claude_its_own_way() {
    let (work, home) = scratch("claude");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let output = command(&home, model.port, &work, &["-v", "Claude 测试：写个文件"])
        .env("EDITH_BASE_URL", format!("http://127.0.0.1:{}/anthropic", model.port))
        .env("EDITH_MODEL", "claude-opus-5-6")
        .env("EDITH_API_KEY", "test-key")
        .output()
        .unwrap();
    assert!(output.status.success() && text(&output).contains("做完了：走的 Messages"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("claude.txt")).unwrap(), "你好 Claude\n");
    let lines = |path: &Path| -> Vec<Value> {
        std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    };
    let heads = lines(&home.join("requests.jsonl.heads"));
    assert!(heads[0]["x-api-key"] == "test-key" && heads[0]["anthropic-version"].is_string());
    assert!(
        heads[0]["anthropic-beta"].as_str().unwrap().contains("fallback")
            && !heads[1]["anthropic-beta"].as_str().unwrap().contains("fallback")
    );
    let requests: Vec<Value> = lines(&log).into_iter().filter(|request| request["max_tokens"].is_number()).collect();
    assert_eq!(requests.len(), 3);
    let last = &requests[2];
    assert!(
        last["system"][0]["cache_control"].is_object() && last.get("temperature").is_none() && last["tools"][0]["input_schema"].is_object()
    );
    let turns = last["messages"].as_array().unwrap();
    assert_eq!(turns[1]["content"][0], json!({ "type": "thinking", "thinking": "先想一想", "signature": "签名" }));
    assert_eq!((&turns[1]["content"][1]["id"], &turns[2]["content"][0]["tool_use_id"]), (&json!("toolu_1"), &json!("toolu_1")));
}

#[test]
fn capability_add_and_remove() {
    let (work, home) = scratch("caps");
    let model = fake_model(&home.join("requests.jsonl"));
    let cap = fake("cap.py");
    // 加：大脑起它、它连进套接字，连得上才记进配置
    let added = edith(&home, model.port, &work, &["capabilities", "add", "cap", python(), "-u", cap.to_str().unwrap()]);
    assert!(added.status.success() && String::from_utf8_lossy(&added.stdout).contains("接上了「cap」：1 个动作"), "{}", text(&added));
    let listed = edith(&home, model.port, &work, &["capabilities"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("cap（本地） 测试能力"), "{}", text(&listed));
    // 起不来的不记
    let broken = edith(&home, model.port, &work, &["capabilities", "add", "bad", python(), "-c", "import sys; sys.exit(3)"]);
    assert!(!broken.status.success() && String::from_utf8_lossy(&broken.stderr).contains("退出了"), "{}", text(&broken));
    let removed = edith(&home, model.port, &work, &["capabilities", "remove", "cap"]);
    assert!(removed.status.success(), "{}", text(&removed));
    let listed = edith(&home, model.port, &work, &["capabilities"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("还没有能力"), "{}", text(&listed));
}

#[test]
fn mcp_servers_come_from_config() {
    let (work, home) = scratch("mcp");
    let model = fake_model(&home.join("requests.jsonl"));
    let limb = fake("limb.py");
    // 项目的 .mcp.json（和 Claude Code 一样的写法）：大脑直接连，不用做成能力
    let config = serde_json::json!({ "mcpServers": { "demo": { "command": python(), "args": ["-u", limb.to_str().unwrap()] } } });
    std::fs::write(work.join(".mcp.json"), config.to_string()).unwrap();
    // 项目的配置要先信任（里面的命令会被起）
    assert!(edith(&home, model.port, &work, &["trust", "--yes"]).status.success());
    let listed = edith(&home, model.port, &work, &["mcp"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("demo（项目）") && stdout.contains("工具：echo"), "{}", text(&listed));
    let output = edith(&home, model.port, &work, &["用四肢回个声"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("四肢说：四肢回声：hi"), "{}", text(&output));
    // 写了 readOnlyHint 的算只读：不在终端里、没 --auto 也不用批准
    let output = common::command(&home, model.port, &work, &["用四肢回个声"]).env_remove("EDITH_PERMISSION_MODE").output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("四肢说：四肢回声：hi"), "{}", text(&output));
    // 命令行加的默认进本地那层
    let added = edith(&home, model.port, &work, &["mcp", "add", "other", python(), "-u", limb.to_str().unwrap()]);
    assert!(added.status.success(), "{}", text(&added));
    assert!(std::fs::read_to_string(work.join(".edith").join("mcp.local.json")).unwrap().contains("other"));
    let removed = edith(&home, model.port, &work, &["mcp", "remove", "other"]);
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(!std::fs::read_to_string(work.join(".edith").join("mcp.local.json")).unwrap().contains("other"));
}

#[test]
fn searches_and_reads_the_web() {
    let (work, home) = scratch("web");
    let model = fake_model(&home.join("requests.jsonl"));
    let base = format!("http://127.0.0.1:{}", model.port);
    let run = |task: &str| {
        common::command(&home, model.port, &work, &[task])
            .env("EDITH_BING_URL", format!("{base}/bing"))
            .env("EDITH_DDG_URL", format!("{base}/ddg"))
            .env("EDITH_BAIDU_URL", format!("{base}/baidu"))
            .output()
            .unwrap()
    };
    // 三家一起查、轮流合并、去重
    let output = run(r#"调用工具 web_search 参数 {"query":"rust"}"#);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for wanted in ["Bing 的结果", "必应摘要", "DDG 的结果", "https://ddg.example/b", "百度的结果", "https://baidu.example/c"]
    {
        assert!(stdout.contains(wanted), "少了 {wanted}：{}", text(&output));
    }
    assert_eq!(stdout.matches("重复的").count(), 1, "{}", text(&output));
    // GBK 的中文网页：标题、正文、编号的链接
    let output = run(&format!(r#"调用工具 fetch_url 参数 {{"url":"{base}/page"}}"#));
    let stdout = String::from_utf8_lossy(&output.stdout);
    for wanted in ["# 中文页", "# 标题一", "正文段落，下一页[1]", &format!("[1] 下一页 {base}/next")] {
        assert!(stdout.contains(wanted), "少了 {wanted}：{}", text(&output));
    }
}

#[test]
fn read_file_hands_images_to_a_model_that_sees() {
    // v2.96 同 Friday：read_file 读到图片，模型能看图就跟在工具结果后面交给它（发请求时才读成 base64），看不了图才叫它用 analyze_image。
    // 2026-11-26 起没定的在线模型先当能看（什么都没写的就是能看），看不了的是手动设过的（visionChecked「manual|接口地址|模型名」）
    for vision in [true, false] {
        let (work, home) = scratch(if vision { "image-seen" } else { "image-blind" });
        let model = fake_model(&home.join("requests.jsonl"));
        if !vision {
            let manual = format!("manual|http://127.0.0.1:{}/v1|fake", model.port);
            std::fs::write(home.join("config.json"), json!({ "supportsVision": false, "visionChecked": manual }).to_string()).unwrap();
        }
        std::fs::write(work.join("chart.png"), common::PNG).unwrap();
        let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), r#"调用工具 read_file 参数 {"path":"chart.png"}"#]);
        assert!(output.status.success(), "{}", text(&output));
        let (probes, requests) = split_probes(&home);
        assert_eq!(requests.len(), 2, "{requests:?}");
        if vision {
            // 能不能看图还没定、接口收了图：后台发一张写着四位数的小图核对一次，读对了记能看（config.json）
            assert_eq!(probes.len(), 1, "{probes:?}");
            let config: Value = serde_json::from_str(&std::fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
            assert_eq!(config["supportsVision"], json!(true));
            assert_eq!(config["visionChecked"], json!(format!("http://127.0.0.1:{}/v1|fake", model.port)));
        } else {
            assert!(probes.is_empty(), "{probes:?}");
        }
        let messages = requests[1]["messages"].as_array().unwrap();
        let position = messages.iter().position(|message| message["role"] == "tool").unwrap();
        let tool = messages[position]["content"].as_str().unwrap();
        if vision {
            assert_eq!(tool, "这是图片文件，图片跟在后面给你看了。");
            let image = messages[position + 1].to_string();
            assert!(
                image.contains("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQ") && image.contains("上面是工具给的图"),
                "{image}"
            );
        } else {
            assert_eq!(tool, "这是图片文件。当前模型看不了图：要理解内容请调用 analyze_image。");
            assert_eq!(messages.len(), position + 1, "{messages:?}");
        }
    }
}

/// 收到的请求分成看图核对的（写着四位数的小图、纯文字对照）和别的
fn split_probes(home: &Path) -> (Vec<Value>, Vec<Value>) {
    std::fs::read_to_string(home.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .partition(|request| {
            let text = request.to_string();
            text.contains("4-digit number") || text.contains("Reply with OK only")
        })
}

#[test]
fn a_model_dropping_images_is_caught_and_the_turn_continues() {
    // 2026-11-26 同 Friday：第一次带图用还没确认的模型、接口收了图，后台发小图核对；核对出它其实看不了（接口悄悄丢了图，
    // 刚才说的是猜的）——这一轮做完时记成看不了、图换成写着路径的一句话，按 vision.dropped 接着做、让它按实际内容核对
    let (work, home) = scratch("image-dropped");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join("chart.png"), common::PNG).unwrap();
    let task = r#"丢图测试：调用工具 read_file 参数 {"path":"chart.png"}"#;
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), task]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("按实际内容核对了：没描述、有路径、没带图"), "{}", text(&output));
    assert!(text(&output).contains("这个模型其实看不了图（接口把图悄悄丢了）"), "{}", text(&output));
    let (probes, requests) = split_probes(&home);
    assert_eq!(probes.len(), 1, "{probes:?}");
    assert!(probes[0].to_string().contains("data:image/png;base64,"), "{}", probes[0]);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(requests[1].to_string().contains("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQ"));
    let resent = requests[2].to_string();
    assert!(!resent.contains("image_url") && resent.contains("刚才发给你的图片其实没有送到") && resent.contains("chart.png）"), "{resent}");
    let config: Value = serde_json::from_str(&std::fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["supportsVision"], json!(false));
    assert_eq!(config["visionChecked"], json!(format!("http://127.0.0.1:{}/v1|fake", model.port)));
    // 再来一次：定了，不再核对，read_file 直接说看不了图
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), task]);
    assert!(output.status.success(), "{}", text(&output));
    let (probes, again) = split_probes(&home);
    assert_eq!((probes.len(), again.len()), (1, 5), "{again:?}");
    assert!(again[3..].iter().all(|request| !request.to_string().contains("image_url")), "{again:?}");
}

#[test]
fn a_model_refusing_images_gets_them_stripped_and_is_remembered() {
    // 2026-11-26 同 Friday：没定的在线模型先当能看，第一次带图发出去时确认——接口说不收图（智谱 coding 端点 glm-5.3 的 1210
    // 「messages.content.type 参数非法，取值范围 ['text']」）就把图换成说明（写着图在哪）重发、记成看不了，之后不再给它图
    let (work, home) = scratch("image-refused");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join("chart.png"), common::PNG).unwrap();
    let task = r#"不收图测试：调用工具 read_file 参数 {"path":"chart.png"}"#;
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), task]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("看不了图：有说明、有路径"), "{}", text(&output));
    assert!(text(&output).contains("模型不收图，去掉 1 张图重发"), "{}", text(&output));
    let read = || -> Vec<Value> {
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    };
    let requests = read();
    assert_eq!(requests.len(), 3, "{requests:?}");
    // 第二段带着图（被拒），重发的那段没有图、图的位置换成了路径和说明
    assert!(requests[1].to_string().contains("data:image/png;base64,"));
    let resent = requests[2].to_string();
    assert!(!resent.contains("image_url") && resent.contains("这里原来的图片没有发出去") && resent.contains("chart.png）"), "{resent}");
    // 记在 config.json：之后读进来就是看不了
    let config: Value = serde_json::from_str(&std::fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["supportsVision"], json!(false));
    assert_eq!(config["visionChecked"], json!(format!("http://127.0.0.1:{}/v1|fake", model.port)));
    // 再来一次：read_file 直接说看不了图（不再把图接上），请求里没有图、不再被拒
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), task]);
    assert!(output.status.success(), "{}", text(&output));
    let again = &read()[3..];
    assert_eq!(again.len(), 2, "{again:?}");
    assert!(again.iter().all(|request| !request.to_string().contains("image_url")), "{again:?}");
    let messages = again[1]["messages"].as_array().unwrap();
    let tool = messages.iter().rev().find(|message| message["role"] == "tool").unwrap();
    assert_eq!(tool["content"], "这是图片文件。当前模型看不了图：要理解内容请调用 analyze_image。");
}

/// 数据换过地方（~/.edith/storage.json，edith-friday 搬的）：正在搬就等它搬完；搬去的地方找不到了说清楚，不另建一份空的
#[test]
fn waits_for_the_move_and_says_when_the_disk_is_gone() {
    let (home, _) = scratch("moved");
    let dir = home.join(".edith");
    std::fs::create_dir_all(&dir).unwrap();
    let list = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
        command.args(["instances"]).env_remove("EDITH_HOME").env("HOME", &home).env("USERPROFILE", &home).current_dir(&home);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    // 搬的那个进程还在（拿这个测试自己顶）：等着；标记没了就接着干
    std::fs::write(dir.join("storage.moving"), json!({ "pid": std::process::id() }).to_string()).unwrap();
    let mut waiting = list();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(waiting.try_wait().unwrap().is_none(), "该等它搬完");
    std::fs::remove_file(dir.join("storage.moving")).unwrap();
    assert!(waiting.wait_with_output().unwrap().status.success());

    let gone = home.join("没插的盘");
    std::fs::write(dir.join("storage.json"), json!({ "root": gone }).to_string()).unwrap();
    let out = list().wait_with_output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("没插的盘"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!gone.exists());
}

/// 把一台的配置带到另一台（pack.rs）：已经有的不盖，密钥只在真带的时候出来
#[test]
fn settings_can_be_carried_over() {
    use std::io::Write;
    let (here, there) = scratch("pack");
    let put = |home: &Path, path: &str, text: &str| {
        let path = home.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let edith = |home: &Path, args: &[&str], input: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
        command.args(args).env("EDITH_HOME", home).env("CLAUDE_CONFIG_DIR", home.join("none")).current_dir(home);
        command.env("HOME", home).env("USERPROFILE", home).env("APPDATA", home.join("none")).env_remove("XDG_DATA_HOME");
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}：{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
    let read = |file: &str| json(&std::fs::read_to_string(there.join(file)).unwrap());

    put(
        &here,
        "config.json",
        r#"{"defaultEngine": "E1", "engines": [{"id": "E1", "baseURL": "https://api.a.com/v1", "model": "m1", "apiKeySecret": "K_A"},
            {"id": "E2", "baseURL": "https://api.b.com/v1/", "model": "m2", "apiKeySecret": "K_B"},
            {"id": "E3", "baseURL": "http://127.0.0.1:1/v1", "model": "这台上的"}]}"#,
    );
    put(&here, "secrets.json", r#"{"K_A": "key-a", "K_B": "key-b", "DASHSCOPE_API_KEY": "key-d", "别的": "key-c"}"#);
    // 在线服务（语音、生图这些）：关着的、没密钥的、开在本机的不带
    put(
        &here,
        "friday/capabilities.json",
        r#"{"entries": [{"id": "dashscope", "type": "dashscope", "title": "百炼", "enabled": true, "options": {}},
            {"id": "openaicompatible", "type": "openAICompatible", "title": "甲", "enabled": true, "options": {"baseURL": "https://api.a.com/v1", "apiKeySecret": "K_A"}},
            {"id": "ark", "type": "volcengineArk", "title": "方舟", "enabled": true, "options": {}},
            {"id": "off", "type": "openAICompatible", "title": "关着", "enabled": false, "options": {"baseURL": "https://api.b.com/v1", "apiKeySecret": "K_B"}},
            {"id": "lan", "type": "openAICompatible", "title": "本机", "enabled": true, "options": {"baseURL": "http://localhost:1/v1", "apiKeySecret": "none"}}],
            "powerEntries": [{"id": "power-voice", "type": "power", "title": "本地语音", "enabled": true, "options": {}}]}"#,
    );
    put(
        &here,
        "memory.json",
        r#"{"items": [{"id": "1", "kind": "preference", "text": "用中文", "project": "", "pinned": true, "state": "active"},
            {"id": "2", "kind": "fact", "text": "项目里的", "project": "/w", "state": "active"},
            {"id": "3", "kind": "fact", "text": "忘了的", "project": "", "state": "archived"}]}"#,
    );
    // 插件带的 MCP 服务跟着插件走，不单带
    put(
        &here,
        "mcp.json",
        r#"{"mcpServers": {"docs": {"command": "npx", "args": ["docs"], "env": {"T": "tok-1"}},
            "box-s": {"command": "/这台的路径/s", "fridayPlugin": "box"}}}"#,
    );
    put(
        &here,
        "friday/plugins/plugins.json",
        r#"{"plugins": [{"name": "box", "version": "0.2", "enabled": true, "source": {"type": "file", "path": "/这台/box"}, "contentHash": "h"},
            {"name": "off", "enabled": false}, {"name": "had", "enabled": true}, {"name": "../跑", "enabled": true}]}"#,
    );
    put(&here, "friday/plugins/box/.claude-plugin/plugin.json", r#"{"name": "box", "description": "一盒"}"#);
    put(&here, "friday/plugins/box/commands/go.md", "走");
    put(&here, "friday/plugins/box/scripts/go.sh", "echo 走");
    put(&here, "friday/plugins/off/plugin.json", "{}");
    put(&here, "friday/plugins/had/plugin.json", "{}");
    put(&there, "friday/plugins/plugins.json", r#"{"plugins": [{"name": "had", "enabled": false, "version": "旧的"}]}"#);
    put(&here, "skills/draw/SKILL.md", "---\ndescription: 画图\n---\n画");
    put(&here, "skills/draw/scripts/a.sh", "echo a");
    put(&here, "commands/git/ship.md", "发 $1");
    put(&here, "agents/look.md", "看");
    // 那台：有同一个模型但没密钥、有同名的别的密钥、有同名的命令
    put(&there, "config.json", r#"{"engines": [{"id": "X", "baseURL": "https://api.b.com/v1", "model": "m2", "apiKeySecret": "none"}]}"#);
    put(&there, "secrets.json", r#"{"K_A": "那台自己的"}"#);
    put(&there, "commands/git/ship.md", "那台自己的");
    put(
        &there,
        "friday/capabilities.json",
        r#"{"entries": [{"id": "openaicompatible", "type": "openAICompatible", "title": "别家", "enabled": true, "options": {"baseURL": "https://api.z.com/v1"}}],
            "powerEntries": [{"id": "power-llm", "type": "power", "title": "本地大模型", "enabled": true, "options": {}}]}"#,
    );

    let listed = edith(&here, &["--pack", "--list"], "");
    assert!(!listed.contains("key-") && !listed.contains("tok-"), "{listed}");
    let missing = json(&edith(&there, &["--unpack", "--list"], &listed))["items"].clone();
    let kinds: Vec<&str> = missing.as_array().unwrap().iter().map(|item| item["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["model", "model", "service", "service", "memory", "mcp", "plugin", "skill", "agent"], "{missing}");

    // 挑了的才带
    let picked: Vec<_> = missing.as_array().unwrap().iter().filter(|item| item["kind"] != "agent").map(|item| &item["id"]).collect();
    let bundle = edith(&here, &["--pack", "--pick"], &serde_json::json!(picked).to_string());
    assert!(!bundle.contains("key-c"));
    let done = json(&edith(&there, &["--unpack"], &bundle));
    assert_eq!(
        done,
        serde_json::json!({ "model": 2, "secret": 0, "service": 2, "key": 0, "memory": 1, "mcp": 1, "plugin": 1, "skill": 1, "command": 0, "agent": 0, "failed": [] })
    );
    let (config, secrets) = (read("config.json"), read("secrets.json"));
    assert_eq!((&config["defaultEngine"], &config["engines"][0]["apiKeySecret"]), (&serde_json::json!("E1"), &serde_json::json!("K_B")));
    assert_eq!(secrets[config["engines"][1]["apiKeySecret"].as_str().unwrap()], "key-a");
    assert_eq!((&secrets["K_A"], &secrets["K_B"]), (&serde_json::json!("那台自己的"), &serde_json::json!("key-b")));
    // 原来的都在；同一把密钥和模型用一个名字
    let services = read("friday/capabilities.json");
    let titles: Vec<_> = services["entries"].as_array().unwrap().iter().map(|entry| entry["title"].as_str().unwrap()).collect();
    assert_eq!((titles, &services["powerEntries"][0]["id"]), (vec!["别家", "百炼", "甲"], &"power-llm".into()));
    assert_eq!(services["entries"][2]["options"]["apiKeySecret"], config["engines"][1]["apiKeySecret"]);
    assert_ne!(services["entries"][2]["id"], "openaicompatible");
    assert_eq!(secrets["DASHSCOPE_API_KEY"], "key-d");
    // 用户说过的，搬过去还是他说的
    let kept = &read("memory.json")["items"][0];
    assert_eq!((&kept["pinned"], &kept["source"]), (&true.into(), &"said".into()));
    assert_eq!(read("mcp.json")["mcpServers"]["docs"]["env"]["T"], "tok-1");
    assert_eq!(std::fs::read_to_string(there.join("skills/draw/scripts/a.sh")).unwrap(), "echo a");
    assert_eq!(std::fs::read_to_string(there.join("commands/git/ship.md")).unwrap(), "那台自己的");
    let plugins = read("friday/plugins/plugins.json");
    let (had, new) = (&plugins["plugins"][0], &plugins["plugins"][1]);
    assert_eq!((&had["version"], &had["enabled"]), (&serde_json::json!("旧的"), &serde_json::json!(false)));
    assert_eq!((&new["name"], &new["version"], &new["enabled"]), (&"box".into(), &"0.2".into(), &true.into()));
    assert_eq!(new["source"]["path"], "/这台/box");
    assert_eq!(std::fs::read_to_string(there.join("friday/plugins/box/scripts/go.sh")).unwrap(), "echo 走");
    let left = json(&edith(&there, &["--unpack", "--list"], &edith(&here, &["--pack", "--list"], "")))["items"].clone();
    assert_eq!((left.as_array().unwrap().len(), &left[0]["name"]), (1, &serde_json::json!("look")));

    // 这台换了密钥：列出来，整包带的不换，点了名才换
    put(&here, "secrets.json", r#"{"K_A": "key-new", "K_B": "key-b", "DASHSCOPE_API_KEY": "key-d2"}"#);
    let listed = edith(&here, &["--pack", "--list"], "");
    assert!(!listed.contains("key-"), "{listed}");
    let missing = json(&edith(&there, &["--unpack", "--list"], &listed))["items"].clone();
    let names: Vec<_> =
        missing.as_array().unwrap().iter().map(|item| (item["kind"].as_str().unwrap(), item["name"].as_str().unwrap())).collect();
    assert_eq!(names, [("key", "m1"), ("key", "百炼"), ("key", "甲"), ("agent", "look")]);
    let count = |done: String| json(&done)["key"].clone();
    assert_eq!(count(edith(&there, &["--unpack"], &edith(&here, &["--pack"], ""))), 0);
    assert_eq!(read("secrets.json"), secrets);
    let bundle = edith(&here, &["--pack", "--pick"], &serde_json::json!([missing[0]["id"], missing[1]["id"]]).to_string());
    assert_eq!(count(edith(&there, &["--unpack"], &bundle)), 2);
    let now = read("secrets.json");
    assert_eq!(now[config["engines"][1]["apiKeySecret"].as_str().unwrap()], "key-new");
    assert_eq!((&now["K_A"], &now["DASHSCOPE_API_KEY"], read("config.json")), (&secrets["K_A"], &"key-d2".into(), config));
    assert_eq!(json(&edith(&there, &["--unpack", "--list"], &edith(&here, &["--pack", "--list"], "")))["items"], serde_json::json!([]));
    // 写在 config.json 顶层的也一样
    put(&there, "config.json", r#"{"baseURL": "https://api.a.com/v1", "model": "m1", "apiKey": "old"}"#);
    assert_eq!(count(edith(&there, &["--unpack"], &bundle)), 1);
    assert_eq!(read("config.json")["apiKey"], "key-new");
}

#[test]
fn carries_a_conversation_to_another_place() {
    use std::io::Write;
    use std::time::Duration;
    let (here, there) = scratch("carry");
    let put = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let edith = |home: &Path, args: &[&str], input: &[u8]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
        command.args(args).env("EDITH_HOME", home.join(".edith")).current_dir(home).env("HOME", home).env("USERPROFILE", home);
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        child.wait_with_output().unwrap()
    };
    let json = |out: std::process::Output| {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let real = |path: &Path| {
        let path = std::fs::canonicalize(path).unwrap().to_string_lossy().into_owned();
        path.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(path)
    };
    let (work, dest) = (here.join("站点"), there.join("放这/站点"));
    put(&work.join("src/a.rs"), "一");
    put(&work.join("b.txt"), "二");
    put(&work.join("node_modules/x.js"), "不带");
    put(&here.join(".edith/uploads/u-1/图 1.png"), "图");
    put(&here.join(".edith/uploads/u-2/没提到.png"), "x");
    let id = "0b1d2c3e-0000-4000-8000-000000000001";
    // 会话文件放在哪，让 edith 自己说：先带一段到这个目录
    let (root, data) = (real(&work), real(&here.join(".edith")));
    let image = Path::new(&data).join("uploads").join("u-1").join("图 1.png").to_string_lossy().into_owned();
    let file = Path::new(&root).join("src").join("a.rs").to_string_lossy().into_owned();
    // 贴的是桌面上的：不在数据目录里也要带
    put(&here.join("桌面/截图 (1).png"), "桌面的图");
    let loose = Path::new(&real(&here)).join("桌面").join("截图 (1).png").to_string_lossy().into_owned();
    let user = |text: &str| serde_json::json!({ "role": "user", "content": text });
    let first = vec![
        user(&format!("看 {image}\n\n（附件，在这台机器上：{image}、{loose}）\n\n（发出时间：今天）")),
        serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c", "type": "function",
            "function": { "name": "read_file", "arguments": serde_json::json!({ "path": file }).to_string() } }] }),
        serde_json::json!({ "role": "tool", "tool_call_id": "c", "content": "一" }),
    ];
    let seed = |home: &Path, dir: &Path, history: &[serde_json::Value]| {
        let head = serde_json::json!({ "id": id, "title": "站点的事", "created": "2026-12-23T00:00:00+08:00", "cwd": "/x", "root": "/x",
            "history": history, "folds": {}, "agents": [{ "id": "a1", "name": "小工", "state": "done", "task": "查" }], "files": [], "stores": [] });
        json(edith(home, &["--take", dir.to_str().unwrap()], format!("{head}\n{{\"end\":true}}\n").as_bytes()))
    };
    assert_eq!(seed(&here, &work, &first)["state"], "new");
    let give = |extra: &[&str], input: &str| {
        let out = edith(&here, &[&["--give", work.to_str().unwrap(), id], extra].concat(), input.as_bytes());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let take = |extra: &[&str], input: &[u8]| edith(&there, &[&["--take", dest.to_str().unwrap()], extra].concat(), input);
    let look = || json(take(&["--list"], &give(&["--list"], "")));

    // 这段选过的；改过的文件：改了 a.rs、新建 b.txt、删了 c.txt
    let index = |home: &Path| {
        let project = std::fs::read_dir(home.join(".edith/projects")).unwrap().flatten().next().unwrap().path();
        project.join("changes").join(id).join("index.json")
    };
    let slash = |path: &str| path.replace('\\', "/");
    let config = |engine: &str| {
        serde_json::json!({ "engines": [{ "id": "x", "title": "别的", "model": "m", "baseURL": "http://127.0.0.1:9/别的" },
            { "id": engine, "title": "模型一", "model": "m", "baseURL": "http://127.0.0.1:9/v1/" }] })
    };
    put(&here.join(".edith/config.json"), &config("e-here").to_string());
    put(&there.join(".edith/config.json"), &config("e-there").to_string());
    let settings = serde_json::json!({ "settings": { id: { "permissionMode": "full", "thinking": "high", "engineID": "e-here", "teamMode": "ultra", "directories": ["/别处/图"] } } });
    put(&here.join(".edith/friday.json"), &settings.to_string());
    let files = serde_json::json!([{ "path": slash(&file), "existed": true, "blob": 1 }, { "path": slash(&root) + "/b.txt", "existed": false },
        { "path": slash(&root) + "/c.txt", "existed": true, "blob": 2 }, { "path": "/别处/d.txt", "existed": false }]);
    put(&index(&here), &serde_json::json!({ "next": 3, "files": files }).to_string());
    put(&index(&here).with_file_name("blobs").join("1"), "零");
    put(&index(&here).with_file_name("blobs").join("2"), "删掉的");

    let found = look();
    assert_eq!(found["need"].as_array().unwrap().iter().filter(|one| one["what"] == "changes").count(), 2);
    assert_eq!(
        (&found["state"], &found["exists"], &found["count"]["fresh"], &found["count"]["attached"]),
        (&"new".into(), &false.into(), &2.into(), &2.into()),
        "{found}"
    );
    assert!(!dest.exists());
    // 半路断了：到了的文件留着，会话不放
    let whole = give(&[], "");
    let cut = take(&[], &whole[..whole.len() - 14]);
    assert!(!cut.status.success() && String::from_utf8_lossy(&cut.stderr).contains("没有收全"), "{}", text(&cut));
    assert_eq!(look()["state"], "new");
    // 挑了的才带
    let done = json(take(&[], &give(&["--pick"], r#"["project:src/a.rs", "uploads:u-1/图 1.png"]"#)));
    assert_eq!((&done["state"], &done["failed"]), (&"new".into(), &serde_json::json!([])));
    // 模型按接口地址和名字对上那边的；「都不问」、另外加的目录不带，说一声
    assert_eq!(done["missed"], serde_json::json!({ "mode": "full", "dirs": ["/别处/图"] }));
    let read = |path: std::path::PathBuf| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
    let chosen = read(there.join(".edith/friday.json"))["settings"][id].clone();
    assert_eq!(chosen, serde_json::json!({ "engineID": "e-there", "teamMode": "ultra", "thinking": "high" }));
    // 记录只记对得上的：b.txt 上回断的时候已经到了；没挑原文的两条先不记
    let noted = read(index(&there))["files"].clone();
    assert!(noted.as_array().unwrap().len() == 1 && noted[0]["path"].as_str().unwrap().ends_with("/b.txt"), "{noted}");
    json(take(&[], &give(&[], "")));
    assert_eq!(std::fs::read_to_string(dest.join("b.txt")).unwrap(), "二");
    assert_eq!(std::fs::read_to_string(there.join(".edith/uploads/u-1/图 1.png")).unwrap(), "图");
    assert!(!dest.join("node_modules").exists() && !there.join(".edith/uploads/u-2").exists());
    let found = look();
    assert_eq!((&found["state"], &found["need"]), (&"same".into(), &serde_json::json!([])));
    // 文件都到了：记录也记上，路径是那边的，原文跟着
    let noted = read(index(&there));
    let of =
        |name: &str| noted["files"].as_array().unwrap().iter().find(|one| one["path"].as_str().unwrap().ends_with(name)).unwrap().clone();
    assert_eq!((noted["files"].as_array().unwrap().len(), &of("/b.txt")["existed"]), (3, &false.into()));
    assert!(of("/src/a.rs")["path"].as_str().unwrap().starts_with(&slash(&real(&dest))));
    let original = |name: &str| std::fs::read_to_string(index(&there).with_file_name("blobs").join(of(name)["blob"].to_string())).unwrap();
    assert_eq!((original("/src/a.rs"), original("/c.txt")), ("零".to_string(), "删掉的".to_string()));
    let kept: Vec<_> = std::fs::read_dir(index(&there).parent().unwrap().parent().unwrap()).unwrap().flatten().collect();
    assert_eq!(kept.len(), 1, "收着的临时目录没删");

    // 里面的路径换成了那边的；子 Agent 的记录也在
    let talks = |home: &Path| {
        let mut all = Vec::new();
        for project in std::fs::read_dir(home.join(".edith/projects")).unwrap().flatten() {
            for file in std::fs::read_dir(project.path().join("sessions")).into_iter().flatten().flatten() {
                all.push((
                    project.path(),
                    file.file_name().to_string_lossy().replace(".jsonl", ""),
                    std::fs::read_to_string(file.path()).unwrap(),
                ));
            }
        }
        all
    };
    let (project, _, talk) = talks(&there).remove(0);
    assert!(!talk.contains(&here.file_name().unwrap().to_string_lossy().into_owned()), "{talk}");
    let entry: serde_json::Value = serde_json::from_str(talk.lines().find(|line| line.contains("附件")).unwrap()).unwrap();
    let said = entry["message"]["content"].as_str().unwrap().to_string();
    let loose = said.split_once('、').unwrap().1.split_once("）\n").unwrap().0.to_string();
    assert_eq!(std::fs::read_to_string(loose).unwrap(), "桌面的图");
    let moved = Path::new(&real(&dest)).join("src").join("a.rs").to_string_lossy().into_owned();
    let calls: Vec<serde_json::Value> = talk.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let arguments = calls.iter().find_map(|line| line["message"]["tool_calls"][0]["function"]["arguments"].as_str()).unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(arguments).unwrap()["path"], moved.as_str());
    assert!(project.join("agents").join(id).join("a1.json").exists());

    // 那边接着聊了，带回来：接在后面，不另起一段
    let back = |extra: &[&str]| {
        let out = edith(&there, &["--give", dest.to_str().unwrap(), id], b"");
        json(edith(&here, &[&["--take", work.to_str().unwrap()], extra].concat(), &out.stdout))
    };
    let mut longer: Vec<serde_json::Value> =
        calls.iter().filter(|line| line["type"] == "message").map(|line| line["message"].clone()).collect();
    longer.push(user("那边说的"));
    assert_eq!(seed(&there, &dest, &longer)["state"], "more");
    // 那边改得更早的不盖这边的
    put(&work.join("b.txt"), "这边后来改的");
    std::fs::File::options()
        .write(true)
        .open(work.join("b.txt"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let done = back(&[]);
    assert_eq!((&done["state"], &done["kept"], &done["id"]), (&"more".into(), &1.into(), &id.into()));
    assert_eq!(std::fs::read_to_string(work.join("b.txt")).unwrap(), "这边后来改的");
    assert_eq!((talks(&here).len(), talks(&here)[0].2.contains("那边说的")), (1, true));
    let done = back(&["--over"]);
    assert_eq!((&done["written"], &done["replaced"]), (&1.into(), &1.into()));
    assert_eq!(std::fs::read_to_string(work.join("b.txt")).unwrap(), "二");
    // 换掉的留了一份
    let aside = Path::new(done["aside"].as_str().unwrap());
    assert!(aside.starts_with(here.join(".edith/trash")), "{done}");
    assert_eq!(std::fs::read_to_string(aside.join("b.txt")).unwrap(), "这边后来改的");

    // 内容一样、时间不一样的（两台各自 clone 的）不算改过
    let touched = std::fs::File::options().write(true).open(dest.join("b.txt")).unwrap();
    touched.set_modified(std::time::SystemTime::now() + Duration::from_secs(600)).unwrap();
    assert_eq!(look()["count"]["newer"], 0);

    // 两边各聊各的：另存一段，两边的都在
    seed(&there, &dest, &[longer, vec![user("又说")]].concat());
    let mut other = first.clone();
    other.extend([user("那边说的"), user("这边说的")]);
    assert_eq!(seed(&here, &work, &other)["state"], "more");
    let done = back(&[]);
    assert_eq!(done["state"], "apart");
    assert_ne!(done["id"], id);
    assert_eq!(talks(&here).len(), 2);
    assert!(String::from_utf8_lossy(&edith(&here, &["--give", work.to_str().unwrap(), "abcd"], b"").stderr).contains("没有会话"));

    // 同一台的另一个目录：不能两段一个编号；再带一次还是那段
    let twin = here.join("另一份");
    let again = || json(edith(&here, &["--take", twin.to_str().unwrap()], &give(&[], "")));
    let (one, two) = (again(), again());
    assert_eq!((&one["state"], &two["state"], &one["id"]), (&"new".into(), &"same".into(), &two["id"]));
    assert_ne!(one["id"], id);
}

/// 子会话跟着主会话走：那边也排在它下面；只带子会话的，后来带了主会话就排回去；同一台换了编号，对话里写着的也换
#[test]
fn carries_the_sessions_below() {
    use serde_json::{Value, json};
    use std::io::Write;
    let (here, there) = scratch("carry-kids");
    let edith = |home: &Path, args: &[&str], input: &[u8]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
        command.args(args).env("EDITH_HOME", home.join(".edith")).current_dir(home).env("HOME", home).env("USERPROFILE", home);
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let json = |out: Vec<u8>| serde_json::from_slice::<Value>(&out).unwrap();
    let id = |n: u32| format!("{n:08x}-0000-4000-8000-000000000003");
    let (work, dest) = (here.join("站点"), there.join("站点"));
    std::fs::create_dir_all(work.join(".edith")).unwrap();
    std::fs::write(work.join("a.txt"), "新").unwrap();
    let said = |text: &str| json!([{ "role": "user", "content": text }, { "role": "assistant", "content": "好" }]);
    // 主 › 甲 › 甲一，主 › 乙；再一段不相干的
    let talk = |n: u32, parent: u32, title: &str, text: &str| {
        let mut one = json!({ "id": id(n), "title": title, "created": "2026-12-24T00:00:00+08:00", "cwd": "/x", "history": said(text), "folds": {}, "agents": [] });
        if parent > 0 {
            (one["parent"], one["born"]) = (json!(id(parent)), json!(n));
        }
        one
    };
    let put = |home: &Path, dir: &Path, mut head: Value, kids: Vec<Value>| {
        (head["root"], head["files"], head["stores"], head["kids"]) = (json!("/x"), json!([]), json!([]), json!(kids));
        json(edith(home, &["--take", dir.to_str().unwrap()], format!("{head}\n{{\"end\":true}}\n").as_bytes()))
    };
    let kids = || vec![talk(2, 1, "甲", "一"), talk(3, 1, "乙", "二"), talk(4, 2, "甲一", "三")];
    let main = format!("[会话「甲」（{}）回话了]", &id(2)[..8]);
    assert_eq!(put(&here, &work, talk(1, 0, "主", &main), kids())["kids"], 3);
    put(&here, &work, talk(9, 0, "不相干", "九"), vec![]);
    // 甲改过一个文件
    let projects =
        |home: &Path| std::fs::read_dir(home.join(".edith/projects")).unwrap().flatten().map(|one| one.path()).collect::<Vec<_>>();
    let real = std::fs::canonicalize(&work).unwrap().to_string_lossy().trim_start_matches(r"\\?\").replace('\\', "/");
    let changes = projects(&here)[0].join("changes").join(id(2));
    std::fs::create_dir_all(changes.join("blobs")).unwrap();
    std::fs::write(changes.join("blobs/1"), "旧").unwrap();
    let index = json!({ "next": 2, "files": [{ "path": format!("{real}/a.txt"), "existed": true, "blob": 1 }] });
    std::fs::write(changes.join("index.json"), index.to_string()).unwrap();

    // 标题 → (上级的标题, 编号, 整个文件)
    let talks = |project: &Path| {
        let read = |file: std::fs::DirEntry| {
            let text = std::fs::read_to_string(file.path()).unwrap();
            let lines: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            let find = |kind: &str, key: &str| {
                lines
                    .iter()
                    .rev()
                    .find(|line| line["type"] == kind && line[key].is_string())
                    .map_or(String::new(), |line| line[key].as_str().unwrap().to_string())
            };
            (find("title", "title"), find("meta", "parent"), find("meta", "id"), text)
        };
        let all: Vec<_> = std::fs::read_dir(project.join("sessions")).unwrap().flatten().map(read).collect();
        let up = |id: &str| all.iter().find(|one| one.2 == id).map_or(String::new(), |one| one.0.clone());
        let mut all: Vec<_> = all.iter().map(|one| (one.0.clone(), up(&one.1), one.2.clone(), one.3.clone())).collect();
        all.sort();
        all
    };
    let shape =
        |all: &[(String, String, String, String)]| all.iter().map(|one| format!("{}<{}", one.0, one.1)).collect::<Vec<_>>().join(" ");
    let carry = |n: u32, list: bool| {
        let (id, extra) = (id(n), if list { &["--list"][..] } else { &[] });
        let out = edith(&here, &[&["--give", work.to_str().unwrap(), &id], extra].concat(), b"");
        json(edith(&there, &[&["--take", dest.to_str().unwrap()], extra].concat(), &out))
    };

    // 先只带乙：上级不在，自己一段
    assert_eq!((&carry(3, true)["kids"], carry(3, false)["kids"].clone()), (&json!({ "all": 0, "fresh": 0 }), 0.into()));
    assert_eq!(shape(&talks(&projects(&there)[0])), "乙<");
    // 带主会话：三段都跟着，乙已经在了；乙排回主会话下面
    let found = carry(1, true);
    assert_eq!((&found["state"], &found["kids"]), (&"new".into(), &json!({ "all": 3, "fresh": 2 })));
    assert_eq!(found["need"].as_array().unwrap().iter().filter(|one| one["what"] == "changes").count(), 1, "{found}");
    let done = carry(1, false);
    assert_eq!((&done["id"], &done["kids"]), (&id(1).into(), &2.into()));
    assert_eq!(shape(&talks(&projects(&there)[0])), "主< 乙<主 甲<主 甲一<甲");
    // 甲改过的那个文件也能撤回
    let changes = projects(&there)[0].join("changes").join(id(2));
    let noted = json(std::fs::read(changes.join("index.json")).unwrap());
    assert_eq!(noted["files"].as_array().unwrap().len(), 1, "{noted}");
    assert_eq!(std::fs::read_to_string(changes.join("blobs").join(noted["files"][0]["blob"].to_string())).unwrap(), "旧");
    let found = carry(1, true);
    assert_eq!((&found["state"], &found["kids"]["fresh"], &found["need"]), (&"same".into(), &0.into(), &json!([])));
    // 只有甲一又聊了几句：主会话一样，也接上
    let mut more = talk(4, 2, "甲一", "三");
    more["history"].as_array_mut().unwrap().push(json!({ "role": "user", "content": "又说" }));
    assert_eq!(put(&here, &work, more, vec![])["state"], "more");
    assert_eq!((carry(1, true)["kids"]["fresh"].clone(), carry(1, false)["kids"].clone()), (1.into(), 1.into()));
    let there_now = talks(&projects(&there)[0]);
    assert!(there_now.iter().any(|one| one.0 == "甲一" && one.3.contains("又说")) && there_now.len() == 4);

    // 同一台的另一个目录：都换了编号，还是那个样子；再带一次不多出来
    let twin = here.join("另一份");
    for _ in 0..2 {
        let out = edith(&here, &["--give", work.to_str().unwrap(), &id(1)], b"");
        edith(&here, &["--take", twin.to_str().unwrap()], &out);
    }
    let other = projects(&here).into_iter().find(|project| talks(project).len() == 4).unwrap();
    let all = talks(&other);
    assert_eq!(shape(&all), "主< 乙<主 甲<主 甲一<甲");
    let new = |title: &str| all.iter().find(|one| one.0 == title).unwrap().clone();
    assert_ne!(new("甲").2, id(2));
    assert!(new("主").3.contains(&format!("「甲」（{}）", &new("甲").2[..8])), "{}", new("主").3);
}

/// 改一条重发之前的那几支跟着会话走：那边还停在改之前的就换过去、不另存一段；来回带不多出来
#[test]
fn carries_the_other_branches() {
    use std::io::Write;
    let (here, there) = scratch("carry-branches");
    let edith = |home: &Path, args: &[&str], input: &[u8]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
        command.args(args).env("EDITH_HOME", home.join(".edith")).current_dir(home).env("HOME", home).env("USERPROFILE", home);
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let json = |out: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    let id = "0b1d2c3e-0000-4000-8000-000000000002";
    let dirs = [here.join("站点"), there.join("站点")];
    for dir in &dirs {
        std::fs::create_dir_all(dir.join(".edith")).unwrap();
    }
    let image = here.join(".edith/uploads/u-1/图.png");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, "图").unwrap();
    let image = std::fs::canonicalize(&image).unwrap().to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let said = |role: &str, text: &str| serde_json::json!({ "role": role, "content": text });
    let start = vec![said("user", "一"), said("assistant", "甲")];
    // 旧的那支提到一个附件，别处都没提
    let old = vec![said("user", &format!("二，看 {image}")), said("assistant", "乙")];
    let seed = |home: &Path, dir: &Path, history: &[serde_json::Value], branches: serde_json::Value| {
        let head = serde_json::json!({ "id": id, "title": "改过的", "created": "2026-12-23T00:00:00+08:00", "cwd": "/x", "root": "/x",
            "history": history, "folds": {}, "agents": [], "files": [], "stores": [], "rank": 1, "branches": branches });
        json(edith(home, &["--take", dir.to_str().unwrap()], format!("{head}\n{{\"end\":true}}\n").as_bytes()))
    };
    let carry = |from: usize, list: bool| {
        let homes = [&here, &there];
        let mut give = vec!["--give", dirs[from].to_str().unwrap(), id];
        let mut take = vec!["--take", dirs[1 - from].to_str().unwrap()];
        if list {
            give.push("--list");
            take.push("--list");
        }
        json(edith(homes[1 - from], &take, &edith(homes[from], &give, b"")))
    };
    // 会话文件：(是不是藏起来的那支, 里面的话)
    let talks = |home: &Path| {
        let mut all = Vec::new();
        for project in std::fs::read_dir(home.join(".edith/projects")).unwrap().flatten() {
            for file in std::fs::read_dir(project.path().join("sessions")).into_iter().flatten().flatten() {
                let lines = std::fs::read_to_string(file.path()).unwrap();
                let (mut hidden, mut history) = (false, Vec::new());
                for line in lines.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()) {
                    hidden |= line["owner"] == "#branch";
                    match line["type"].as_str() {
                        Some("reset") => history.clear(),
                        Some("message") => history.push(line["message"].clone()),
                        _ => {}
                    }
                }
                all.push((hidden, history));
            }
        }
        all.sort_by_key(|talk| talk.0);
        all
    };
    let ranks = |home: &Path| {
        let file = std::fs::read(home.join(".edith/friday.json")).unwrap();
        let entry = json(file)["branches"][id].clone();
        (entry["main"].clone(), entry["paths"].as_array().unwrap().iter().map(|path| path["rank"].as_u64().unwrap()).collect::<Vec<_>>())
    };

    // 先带一次；这边再把第二句改了重发
    let first = [start.clone(), old.clone()].concat();
    assert_eq!(seed(&here, &dirs[0], &first, serde_json::json!([]))["state"], "new");
    assert_eq!(carry(0, false)["state"], "new");
    let new = [start.clone(), vec![said("user", "二改"), said("assistant", "丙")]].concat();
    let branch = serde_json::json!([{ "rank": 0, "same": 2, "rest": old }]);
    assert_eq!(seed(&here, &dirs[0], &new, branch)["state"], "moved");
    assert_eq!((talks(&here).len(), ranks(&here)), (2, (1.into(), vec![0])));

    let found = carry(0, true);
    assert_eq!((&found["state"], &found["branches"], &found["id"]), (&"moved".into(), &1.into(), &id.into()));
    let done = carry(0, false);
    assert_eq!((&done["state"], &done["branches"], &done["id"]), (&"moved".into(), &1.into(), &id.into()));
    let all = talks(&there);
    assert_eq!((all.len(), all[0].0, all[1].0), (2, false, true), "没有另存一段");
    assert_eq!(all[0].1, new);
    assert_eq!(all[1].1[..2], new[..2], "一样的开头要一模一样，界面靠它认在哪分开");
    // 旧的那支里的路径换成那边的，附件也到了
    let moved = all[1].1[2]["content"].as_str().unwrap().strip_prefix("二，看 ").unwrap().to_string();
    assert_ne!(moved, image);
    assert_eq!(std::fs::read_to_string(moved).unwrap(), "图");
    assert_eq!(ranks(&there), (1.into(), vec![0]));

    // 再带、带回来：都有了，不多出来
    for from in [0, 1, 0] {
        let done = carry(from, false);
        assert_eq!((&done["state"], &done["branches"]), (&"same".into(), &0.into()));
    }
    assert_eq!((talks(&here).len(), talks(&there).len()), (2, 2));

    // 那头是没改过的（别处带来的旧样子）：这里不退回去
    assert_eq!(seed(&here, &dirs[0], &first, serde_json::json!([]))["state"], "less");
    assert_eq!((talks(&here).len(), &talks(&here)[0].1), (2, &new));

    // 旧的那支接着聊过：接在那支后面；还没有这段的一次带全
    let rest = [old.clone(), vec![said("user", "接着旧的")]].concat();
    let longer = serde_json::json!([{ "rank": 0, "same": 2, "rest": rest }]);
    let done = seed(&here, &dirs[0], &new, longer);
    assert_eq!((&done["state"], &done["branches"], talks(&here).len()), (&"same".into(), &1.into(), 2));
    assert_eq!(talks(&here)[1].1.last().unwrap()["content"], "接着旧的");
    std::fs::remove_dir_all(there.join(".edith/projects")).unwrap();
    std::fs::remove_file(there.join(".edith/friday.json")).unwrap();
    let done = carry(0, false);
    assert_eq!((&done["state"], &done["branches"], talks(&there).len(), ranks(&there)), (&"new".into(), &1.into(), 2, (1.into(), vec![0])));
}
