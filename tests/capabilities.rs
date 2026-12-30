//! 能力协议端到端（docs/CAPABILITY-PROTOCOL.md）：假模型 + 假能力（tests/fake/cap.py，大脑起它、它连进套接字）
#![allow(clippy::disallowed_methods)]

mod common;

use std::io::Write;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use common::{alive, command, edith, fake, fake_model, fake_server, kill, python, registry, scratch, text};
use serde_json::{Value, json};

/// 写 capabilities.json：假能力，script 是它握手后按时发的消息
fn configure_cap(home: &Path, script: Value, receives: &str) {
    configure_cap_with(home, script, receives, 0.0);
}

fn configure_cap_with(home: &Path, script: Value, receives: &str, act_delay: f64) {
    let config = json!({ "capabilities": [{
        "name": "cap",
        "command": python(),
        "args": ["-u", fake("cap.py").to_str().unwrap()],
        "env": {
            "CAP_LOG": home.join("cap.jsonl").to_str().unwrap(),
            "CAP_SCRIPT": script.to_string(),
            "CAP_RECEIVES": receives,
            "CAP_ACT_DELAY": act_delay.to_string(),
        },
    }]});
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
}

/// 假能力收到的消息
fn received(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("cap.jsonl")).unwrap_or_default().lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

fn events<'a>(messages: &'a [Value], kind: &str) -> Vec<&'a Value> {
    messages
        .iter()
        .filter(|message| message["method"] == "event" && message["params"]["type"] == kind)
        .map(|message| &message["params"])
        .collect()
}

fn response(messages: &[Value], id: i64) -> Option<&Value> {
    messages.iter().find(|message| message["id"] == id && message.get("method").is_none())
}

/// 等到条件成立（最多 seconds 秒）
fn wait_until(seconds: u64, mut condition: impl FnMut() -> bool) -> bool {
    // 打包那几台机器有时慢好几倍：多等只在真没等到时才费时间
    let deadline = Instant::now() + Duration::from_secs(seconds * 3);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 后台跑 edith run；测试完结束它
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(home: &Path, port: u16, work: &Path) -> Running {
    let child = command(home, port, work, &["run", "-C", work.to_str().unwrap()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    Running(child)
}

fn sense(text: &str, urgency: &str) -> Value {
    json!({ "jsonrpc": "2.0", "method": "sense", "params": { "text": text, "kind": "speech", "from": "小明", "urgency": urgency } })
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

#[test]
fn action_called_with_progress() {
    let (work, home) = scratch("act");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(&home, json!([]), "done");
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), "用能力记一下"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("能力说：记住了：hi"), "{}", text(&output));
    // 进度推成了提示；动作带着会话和轮
    assert!(String::from_utf8_lossy(&output.stderr).contains("能力「cap」：在记（50%）"), "{}", text(&output));
    let messages = received(&home);
    let act = messages.iter().find(|message| message["method"] == "act").expect("没收到 act");
    assert_eq!(act["params"]["action"], "remember");
    assert_eq!(act["params"]["arguments"]["text"], "hi");
    assert!(act["params"]["session"].as_str().is_some_and(|session| !session.is_empty()));
    // 握手：EDITH 先发 initialize，再发 initialized
    assert_eq!(messages[0]["method"], "initialize");
    assert_eq!(messages[0]["params"]["protocolVersion"], "1");
    assert_eq!(messages[1]["method"], "initialized");
}

/// 假能力带上两个口子的设置（模型地址、钩子）
fn configure_openings(home: &Path, model_port: u16, mode: &str, approve: &str) {
    let config = json!({ "capabilities": [{
        "name": "cap",
        "command": python(),
        "args": ["-u", fake("cap.py").to_str().unwrap()],
        "env": {
            "CAP_LOG": home.join("cap.jsonl").to_str().unwrap(),
            "CAP_RECEIVES": "done",
            "CAP_MODEL_URL": format!("http://127.0.0.1:{model_port}/v1"),
            "CAP_HOOKS": "PreToolUse,PostToolUse,UserPromptSubmit,Stop",
            "CAP_HOOK_MODE": mode,
            "CAP_APPROVE": approve,
        },
    }]});
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
}

fn requests(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn hooks<'a>(messages: &'a [Value], event: &str) -> Vec<&'a Value> {
    messages
        .iter()
        .filter(|message| message["method"] == "hook" && message["params"]["hook_event_name"] == event)
        .map(|message| &message["params"])
        .collect()
}

#[test]
fn model_endpoint_and_hooks() {
    let (work, home) = scratch("openings");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "change", "");
    // 模型地址不是 http 的：问能力要真地址（它回假模型的），body 并进请求
    let output = command(&home, model.port, &work, &["-C", work.to_str().unwrap(), "用能力记一下"])
        .env("EDITH_BASE_URL", "power://llm")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    // 调用前的钩子改了参数；一轮结束的钩子让它接着做了一次
    assert!(stdout.contains("能力说：记住了：改过"), "{}", text(&output));
    assert!(stdout.contains("我是 EDITH"), "{}", text(&output));
    let sent = requests(&home);
    assert!(sent.len() >= 3 && sent.iter().all(|body| body["x_friday"]["test"] == 1), "{sent:?}");
    let all = Value::Array(sent).to_string();
    assert!(all.contains("[用户配的钩子补充的信息]\\n钩子补的"), "用户消息后面没补上：{all}");
    assert!(all.contains("（调用后用户配的钩子说：钩子看过了）"), "工具结果后面没补上：{all}");
    assert!(all.contains("一轮结束时用户配的钩子没让你停下"), "没接着做：{all}");
    let messages = received(&home);
    let endpoint = messages.iter().find(|message| message["method"] == "model.endpoint").expect("没问模型地址");
    assert_eq!(endpoint["params"]["baseURL"], "power://llm");
    let before = hooks(&messages, "PreToolUse");
    assert_eq!(before[0]["tool_name"], "cap__remember");
    assert_eq!(before[0]["tool_input"]["text"], "hi");
    assert!(before[0]["session_id"].as_str().is_some_and(|session| !session.is_empty()) && before[0]["cwd"].is_string());
    // 是哪一轮的、是不是派出去的在用
    assert!(before[0]["turn"].as_str().is_some_and(|turn| !turn.is_empty()) && before[0]["agent_id"].is_null());
    let after = hooks(&messages, "PostToolUse");
    assert_eq!(after[0]["tool_input"]["text"], "改过", "PostToolUse 交的是改过的参数");
    assert_eq!(after[0]["tool_response"]["success"], true);
    let submit = &hooks(&messages, "UserPromptSubmit")[0];
    assert_eq!((&submit["prompt"], &submit["memories"]), (&json!("用能力记一下"), &json!([])));
    let stops = hooks(&messages, "Stop");
    assert_eq!(stops.len(), 2, "{stops:?}");
    assert!(stops.iter().all(|stop| stop["turn"] == before[0]["turn"]), "{stops:?}");
    assert_eq!((stops[0]["stop_hook_active"].as_bool(), stops[1]["stop_hook_active"].as_bool()), (Some(false), Some(true)));
    let act = messages.iter().find(|message| message["method"] == "act").expect("没收到 act");
    assert_eq!(act["params"]["arguments"]["text"], "改过");
}

/// 派出去的子智能体用工具：钩子看得出是它，不是主智能体
#[test]
fn hooks_know_who_is_acting() {
    let (work, home) = scratch("hook-agent");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "change", "");
    let output = command(&home, model.port, &work, &["-C", work.to_str().unwrap(), "派活测试，再往下派"]).output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let messages = received(&home);
    let calls = hooks(&messages, "PreToolUse");
    let agents: Vec<bool> = calls.iter().map(|call| call["agent_id"].as_str().is_some_and(|id| !id.is_empty())).collect();
    assert_eq!(agents[..2], [false, true], "{calls:?}");
}

#[test]
fn agent_power_model_shows_external_tools() {
    // Friday 的 Claude Code 能力（power://claudecode）：EDITH 的工具不发，桥报的工具活动发成 external 事件、
    // 记进存档，一轮结束的钩子、交付追问都不跑（会被桥当成用户说的下一句）
    agent_power_turn("power://claudecode");
}

fn agent_power_turn(base: &str) {
    let (work, home) = scratch(&base.replace("power://", "agent-"));
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "change", "");
    let output =
        command(&home, model.port, &work, &["-C", work.to_str().unwrap(), "外部智能体测试"]).env("EDITH_BASE_URL", base).output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("带不带工具：没带"), "{}", text(&output));
    assert!(text(&output).contains("Read") && text(&output).contains("内容 42"), "终端没显示工具活动：{}", text(&output));
    // 只数问它的：几套测试同时跑时，别的那套的大脑可能还连着这个端口
    let asked: Vec<Value> = requests(&home).into_iter().filter(|body| body["messages"].to_string().contains("外部智能体测试")).collect();
    assert_eq!(asked.len(), 1, "只该请求一次（不追问、不续写）：{asked:?}");
    let messages = received(&home);
    assert!(hooks(&messages, "Stop").is_empty(), "{base} 的模型不该跑一轮结束的钩子");
    let sessions = common::read_sessions(&home, &work);
    let history = sessions[0]["history"].as_array().unwrap();
    let answer = history.iter().rev().find(|message| message["role"] == "assistant").unwrap();
    let tools = answer["x_edith_tools"].as_array().expect("回答上没记工具活动");
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(
        (tools[0]["id"].as_str(), tools[0]["status"].as_str(), tools[0]["output"].as_str()),
        (Some("cc_1"), Some("success"), Some("内容 42"))
    );
    assert_eq!(tools[0]["offset"], 4, "出现在「先看看。」之后");
}

#[test]
fn hook_denies_and_describes_approval() {
    // 拦下：动作不做，原因交给模型
    let (work, home) = scratch("hook-deny");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "deny", "");
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), "用能力记一下"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("用户配的钩子拦下了这次调用，它说：不许记"), "{}", text(&output));
    assert!(!received(&home).iter().any(|message| message["method"] == "act"), "拦下了还做了");
    // 能力替自己的动作说怎么批准：问的是它说的那句
    let (work, home) = scratch("hook-need");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "need", "deny");
    let output = command(&home, model.port, &work, &["-C", work.to_str().unwrap(), "用能力记一下"])
        .env_remove("EDITH_PERMISSION_MODE")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let messages = received(&home);
    let approve = messages.iter().find(|message| message["method"] == "approve").expect("没问批准");
    assert_eq!(approve["params"]["summary"], "要记东西", "{approve}");
    assert!(!messages.iter().any(|message| message["method"] == "act"), "没批准还做了");
}

#[test]
fn capability_updates_its_actions() {
    let (work, home) = scratch("cap-update");
    let model = fake_model(&home.join("requests.jsonl"));
    // 握手后换一份动作（Friday 的脚本工具加了）：工具清单跟着变
    let update = json!({ "jsonrpc": "2.0", "method": "capability.update", "params": { "actions": [
        { "name": "forget", "description": "忘掉一句话", "parameters": { "type": "object", "properties": {} }, "readOnly": true },
        { "name": "bad name", "description": "名字不合规的不收" },
    ] } });
    configure_cap(&home, json!([{ "delay": 0.3, "send": update }, { "delay": 0.5, "send": request(5, "tools.list", json!({})) }]), "done");
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || response(&received(&home), 5).is_some()), "tools.list 没回话");
    let messages = received(&home);
    let listed = response(&messages, 5).unwrap();
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert!(names.contains(&"cap__forget") && !names.contains(&"cap__remember"), "{names:?}");
    assert!(!names.iter().any(|name| name.contains(' ')), "{names:?}");
    let forget = listed["result"]["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "cap__forget").unwrap();
    assert_eq!(forget["readOnly"], true, "{forget}");
}

#[test]
fn sense_starts_a_turn_and_notes() {
    let (work, home) = scratch("sense");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(
        &home,
        json!([
            { "delay": 0.3, "send": sense("只聊天", "queue") },
            { "after": ["done"], "delay": 0.1, "send": request(7, "sense", json!({ "text": "明天下雨", "urgency": "note" })) },
            // 全权的连接说是用户自己打的：交给模型时不标来源
            { "delay": 0.3, "send": request(9, "sense", json!({ "text": "亲手打的：只聊天", "kind": "user" })) },
            // 助手替用户转达的（说是 user、又带了落款）：前面加一行转达说明；用户点了头才发的、直达的原话各是各的说法
            { "delay": 0.5, "send": request(10, "sense", json!({ "text": "转达的：只聊天", "kind": "user", "from": "助手" })) },
            { "delay": 0.5, "send": request(11, "sense", json!({ "text": "点了头的：只聊天", "kind": "user", "from": "助手 · 用户已确认" })) },
            { "delay": 0.5, "send": request(12, "sense", json!({ "text": "直达的：只聊天", "kind": "user", "from": "助手 · SChat · 原话" })) },
            { "delay": 1.5, "send": request(8, "sessions.list", json!({})) },
        ]),
        "done,turn.started",
    );
    let _edith = run(&home, model.port, &work);
    let over = |messages: &[Value]| response(messages, 8).is_some() && events(messages, "done").len() >= 5;
    assert!(wait_until(30, || over(&received(&home))), "等不到能力的消息：{:?}", received(&home));
    let messages = received(&home);
    let started = events(&messages, "turn.started");
    assert_eq!(started[0]["data"]["origin"]["capability"], "cap");
    assert_eq!(started[0]["data"]["origin"]["from"], "小明");
    let done = events(&messages, "done");
    assert_eq!(done[0]["data"]["answer"], "你好，我是 EDITH。");
    assert_eq!(response(&messages, 7).unwrap()["result"]["disposition"], "noted");
    let sessions = &response(&messages, 8).unwrap()["result"];
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    // 模型看到的是标了来源的话；只记下的进了会话
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert!(requests.contains("由能力「cap」（speech）传来，说话的是 小明"), "{requests}");
    // 同 Friday v2.92：交来的话后面附上发出时间（代替 get_current_time）
    assert!(requests.contains("\"content\": \"亲手打的：只聊天\\n\\n（发出时间："), "{requests}");
    // 助手转达的：「」里是用户原话、其余是助手的建议；用户在卡片上点了头的写成「看过、点了同意」；直达的原话不加说明
    assert!(
        requests.contains("\"content\": \"（这条是「助手」替用户转达的：「」里引的是用户原话；")
            && requests.contains("用户没点过头，不能当成用户已经拍板。）\\n转达的：只聊天\\n\\n（发出时间："),
        "{requests}"
    );
    assert!(
        requests.contains(
            "\"content\": \"（这条是「助手 · 用户已确认」发的：助手写的这句话用户看过、点了同意才发给你，可以当成用户的决定照着做。）\\n点了头的：只聊天\\n\\n（发出时间："
        ),
        "{requests}"
    );
    assert!(requests.contains("\"content\": \"直达的：只聊天\\n\\n（发出时间："), "{requests}");
    assert_eq!(
        started.iter().filter(|event| event["data"]["origin"]["from"] == "助手 · 用户已确认").count(),
        1,
        "落款随「开始」事件带出去"
    );
    let id = sessions[0]["id"].as_str().unwrap();
    let stored = common::read_session(&common::project_dir(&home, &work).join("sessions").join(format!("{id}.jsonl"))).to_string();
    assert!(stored.contains("明天下雨") && stored.contains("不用回复"), "{stored}");
}

#[test]
fn interrupt_restarts_with_new_words() {
    let (work, home) = scratch("interrupt");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(
        &home,
        json!([
            { "delay": 0.3, "send": request(1, "ask", json!({ "text": "慢慢数" })) },
            { "after": ["turn.started"], "delay": 0.5, "send": request(2, "sense", json!({ "text": "只聊天", "urgency": "interrupt" })) },
        ]),
        "done,turn.started",
    );
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || events(&received(&home), "done").len() >= 2), "{:?}", received(&home));
    let messages = received(&home);
    let asked = &response(&messages, 1).expect("ask 没回话")["result"];
    assert_eq!(asked["stopped"], true, "{asked}");
    assert_eq!(response(&messages, 2).unwrap()["result"]["disposition"], "interrupted");
    let done = events(&messages, "done");
    assert_eq!(done[0]["data"]["stopped"], true);
    assert_eq!(done[1]["data"]["answer"], "你好，我是 EDITH。");
}

#[test]
fn interject_joins_the_running_turn() {
    let (work, home) = scratch("interject");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(
        &home,
        json!([
            { "delay": 0.3, "send": request(1, "ask", json!({ "text": "慢慢数" })) },
            { "after": ["turn.started"], "delay": 0.5, "send": request(2, "sense", json!({ "text": "只聊天", "urgency": "interject" })) },
        ]),
        "done,turn.started",
    );
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || events(&received(&home), "done").len() >= 2), "{:?}", received(&home));
    let messages = received(&home);
    // 补充进了正在干的那一轮；那一轮直接答完了，紧接着为补充再干一轮
    assert_eq!(response(&messages, 2).unwrap()["result"]["disposition"], "interjected");
    let asked = &response(&messages, 1).expect("ask 没回话")["result"];
    assert_eq!(asked["stopped"], false);
    assert!(asked["answer"].as_str().unwrap().starts_with("0 1 2"), "{asked}");
    let done = events(&messages, "done");
    assert_eq!(done[1]["data"]["answer"], "你好，我是 EDITH。");
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert!(requests.contains("在你工作时补充了下面这段"), "{requests}");
}

#[test]
fn interject_between_steps() {
    let (work, home) = scratch("between");
    let model = fake_model(&home.join("requests.jsonl"));
    // 动作要做 2 秒：补充在它做的时候来，跑完工具、下一段请求之前塞进去，不另起一轮
    configure_cap_with(
        &home,
        json!([
            { "delay": 0.3, "send": request(1, "ask", json!({ "text": "用能力记一下" })) },
            { "after": ["act"], "delay": 0.1, "send": request(2, "sense", json!({ "text": "顺便记得带伞", "urgency": "interject" })) },
        ]),
        "done,notice",
        2.0,
    );
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || response(&received(&home), 1).is_some()), "{:?}", received(&home));
    std::thread::sleep(Duration::from_millis(500));
    let messages = received(&home);
    assert_eq!(response(&messages, 2).unwrap()["result"]["disposition"], "interjected");
    assert_eq!(response(&messages, 1).unwrap()["result"]["answer"], "能力说：记住了：hi");
    assert_eq!(events(&messages, "done").len(), 1, "补充不该另起一轮");
    assert!(events(&messages, "notice").iter().any(|notice| notice["data"]["text"].as_str().unwrap_or("").contains("收到 1 段补充")));
    let requests: Vec<String> = std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().map(str::to_string).collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("在你工作时补充了下面这段") && requests[1].contains("顺便记得带伞"), "{}", requests[1]);
}

#[test]
fn permissions_limit_what_a_connection_can_do() {
    let (work, home) = scratch("permissions");
    let model = fake_model(&home.join("requests.jsonl"));
    let write = r#"调用工具 write_file 参数 {"path":"x.txt","content":"x"}"#;
    let script = json!([
        { "delay": 0.3, "send": request(1, "sessions.create", json!({})) },
        { "delay": 0.3, "send": request(2, "ask", json!({ "text": write })) },
        { "delay": 0.3, "send": request(3, "ask", json!({ "text": "调用工具 get_current_time" })) },
        { "delay": 0.3, "send": request(4, "ask", json!({ "text": format!(r#"调用工具 fetch_url 参数 {{"url":"http://127.0.0.1:{}/page"}}"#, model.port) })) },
    ]);
    // 能看会话、不能建；它交来的话只能用只读的工具；它替「my phone」开的中转连接权限更窄
    let config = json!({ "capabilities": [{
        "name": "cap",
        "command": python(),
        "args": ["-u", fake("cap.py").to_str().unwrap()],
        "env": {
            "CAP_LOG": home.join("cap.jsonl").to_str().unwrap(),
            "CAP_SCRIPT": script.to_string(),
            "CAP_RECEIVES": "done",
            "CAP_RELAY": "my phone",
        },
        "permissions": { "sessions": "read", "tools": "read", "relay": { "sessions": "read" } },
    }]});
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    let _edith = run(&home, model.port, &work);
    let relayed =
        |messages: &[Value], id: i64| messages.iter().find(|message| message["relay"]["id"] == id).map(|message| message["relay"].clone());
    assert!(
        wait_until(30, || {
            let messages = received(&home);
            // 一句一个线程回，先后不一定
            (1..=4).all(|id| response(&messages, id).is_some()) && [900, 901].iter().all(|id| relayed(&messages, *id).is_some())
        }),
        "{:?}",
        received(&home)
    );
    let messages = received(&home);
    // 越权的回 NOT_PERMITTED
    assert_eq!(response(&messages, 1).unwrap()["error"]["code"], -32006);
    // 它交来的那一轮：写文件的工具不给模型，硬调也不让
    let answer = response(&messages, 2).unwrap()["result"]["answer"].as_str().unwrap_or("").to_string();
    assert!(answer.contains("没有权限用 write_file"), "{answer}");
    assert!(!work.join("x.txt").exists());
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    let asked: Value = serde_json::from_str(requests.lines().find(|line| line.contains("x.txt")).unwrap()).unwrap();
    let tools: Vec<&str> = asked["tools"].as_array().unwrap().iter().filter_map(|tool| tool["function"]["name"].as_str()).collect();
    assert!(tools.contains(&"read_file") && !tools.contains(&"write_file") && !tools.contains(&"run_shell"), "{tools:?}");
    assert!(response(&messages, 3).unwrap()["result"]["answer"].as_str().unwrap_or("").starts_with("结果："));
    // 中转的：名字由大脑定（<能力>-<as>），握手里带着它的权限
    let initialize = messages.iter().find(|message| message["relay"]["method"] == "initialize").unwrap();
    assert_eq!(initialize["relay"]["params"]["name"], "cap-my_phone");
    assert_eq!(initialize["relay"]["params"]["grant"]["tools"], "read");
    assert_eq!(relayed(&messages, 900).unwrap()["error"]["code"], -32006);
    assert!(relayed(&messages, 901).unwrap()["result"].is_array());
    // 主连接的握手也带着
    assert_eq!(messages[0]["params"]["name"], "cap");
    assert_eq!(messages[0]["params"]["grant"]["sessions"], "read");
    // 权限不全的是客人：话进它自己名下的会话（不进主人的），只看得到自己名下的
    let sessions: Vec<Value> = common::read_sessions(&home, &work);
    let owned: Vec<&Value> = sessions.iter().filter(|session| session["owner"] == "cap").collect();
    assert_eq!(owned.len(), 1, "{sessions:?}");
    assert!(owned[0]["history"].to_string().contains("x.txt"));
    let owner_session = sessions.iter().find(|session| session.get("owner").is_none()).expect("主人的会话");
    assert!(!owner_session["history"].to_string().contains("x.txt"), "客人的话进了主人的会话");
    assert_eq!(relayed(&messages, 901).unwrap()["result"].as_array().unwrap().len(), 0, "中转的看到了别人的会话");
    // 客人交来的那一轮不能访问本机 / 内网
    let answer = response(&messages, 4).unwrap()["result"]["answer"].as_str().unwrap_or("").to_string();
    assert!(answer.contains("本机 / 内网"), "{answer}");
}

#[test]
fn capability_can_approve() {
    let (work, home) = scratch("approve");
    let model = fake_model(&home.join("requests.jsonl"));
    let write = r#"调用工具 write_file 参数 {"path":"y.txt","content":"y"}"#;
    // 两段各用各的记录文件（Windows 上前一段的能力程序可能还开着文件，删不掉）
    let log = |decision: &str| home.join(format!("cap-{decision}.jsonl"));
    let read = |decision: &str| -> Vec<Value> {
        std::fs::read_to_string(log(decision)).unwrap_or_default().lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    };
    let configure = |decision: &str| {
        let script = json!([{ "delay": 0.3, "send": request(1, "ask", json!({ "text": write })) }]);
        let config = json!({ "capabilities": [{
            "name": "cap",
            "command": python(),
            "args": ["-u", fake("cap.py").to_str().unwrap()],
            "env": {
                "CAP_LOG": log(decision).to_str().unwrap(),
                "CAP_SCRIPT": script.to_string(),
                "CAP_RECEIVES": "done",
                "CAP_APPROVE": decision,
            },
        }]});
        std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    };
    let start = || {
        command(&home, model.port, &work, &["run"])
            .env_remove("EDITH_PERMISSION_MODE")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(Running)
            .unwrap()
    };
    // 它交来的那一轮要写文件：问它；它说不行
    configure("deny");
    let edith = start();
    assert!(wait_until(30, || response(&read("deny"), 1).is_some()), "{:?}", read("deny"));
    let messages = read("deny");
    let approve = messages.iter().find(|message| message["method"] == "approve").expect("没问它批准");
    assert!(approve["params"]["summary"].as_str().unwrap().contains("写文件"), "{approve}");
    let answer = response(&messages, 1).unwrap()["result"]["answer"].as_str().unwrap_or("").to_string();
    assert!(answer.contains("用户没批准") && answer.contains("先别动"), "{answer}");
    assert!(!work.join("y.txt").exists());
    drop(edith);
    // 说行：写了；订了 approval 的收到等批准、答完的两条
    configure("allow");
    let _edith = start();
    assert!(wait_until(30, || response(&read("allow"), 1).is_some()), "{:?}", read("allow"));
    assert!(work.join("y.txt").exists(), "{:?}", read("allow"));
    let messages = read("allow");
    let waits: Vec<(Value, Value)> =
        events(&messages, "approval").iter().map(|event| (event["data"]["waiting"].clone(), event["data"]["approved"].clone())).collect();
    assert_eq!(waits, vec![(json!(true), Value::Null), (json!(false), json!(true))], "{messages:?}");
    assert!(events(&messages, "approval")[0]["data"]["summary"].as_str().unwrap().contains("写文件"));
}

/// 能力建的会话：带一段专用的系统提示、记在「#」开头的名下；动作声明了 sessions 的只给那几段会话
#[test]
fn session_instructions_and_session_only_actions() {
    let (work, home) = scratch("session-instructions");
    let model = fake_model(&home.join("requests.jsonl"));
    let (mine, other) = ("8f0c2c4e-7a1b-4c55-9d3e-2b6f1a0e9c11", "1d2e3f40-5a6b-4c7d-8e9f-a0b1c2d3e4f5");
    let create = json!({ "id": mine, "cwd": work, "instructions": "你是测试助手：只管派活。", "owner": "#assistant" });
    let script = json!([
        { "delay": 0.3, "send": request(1, "sessions.create", create) },
        { "delay": 0.1, "send": request(2, "sessions.create", json!({ "id": other, "cwd": work })) },
        { "delay": 0.1, "send": request(3, "ask", json!({ "session": mine, "text": "只聊天" })) },
        { "delay": 0.1, "send": request(4, "ask", json!({ "session": other, "text": "只聊天" })) },
        // 已经有这段会话：给了不一样的专用系统提示（助手的人设改了）就换成新的，下一轮起用它
        { "after": [3, 4], "send": request(5, "sessions.create", json!({ "id": mine, "cwd": work, "instructions": "你是测试助手：新的人设。", "owner": "#assistant" })) },
        { "delay": 0.1, "send": request(6, "ask", json!({ "session": mine, "text": "只聊天" })) },
    ]);
    configure_cap(&home, script, "done");
    let config = std::fs::read_to_string(home.join("capabilities.json"))
        .unwrap()
        .replace(r#""CAP_RECEIVES""#, &format!(r#""CAP_ACTION_SESSIONS":"{mine}","CAP_RECEIVES""#));
    std::fs::write(home.join("capabilities.json"), config).unwrap();
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || response(&received(&home), 6).is_some()), "{:?}", received(&home));
    assert_eq!(response(&received(&home), 1).unwrap()["result"]["owner"], "#assistant");
    assert_eq!(response(&received(&home), 5).unwrap()["result"]["id"], mine);
    let requests: Vec<Value> =
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let systems: Vec<String> =
        requests.iter().map(|request| request["messages"][0]["content"].as_str().unwrap_or("").to_string()).collect();
    let assistant = systems.iter().find(|system| system.contains("你是测试助手")).cloned().unwrap_or_default();
    assert!(assistant.contains("你是测试助手：只管派活。") && assistant.contains("cap__remember"), "{assistant}");
    let renewed = systems.iter().rev().find(|system| system.contains("你是测试助手")).cloned().unwrap_or_default();
    assert!(renewed.contains("你是测试助手：新的人设。") && !renewed.contains("只管派活"), "{renewed}");
    let plain = systems.iter().find(|system| !system.contains("你是测试助手")).cloned().unwrap_or_default();
    assert!(!plain.is_empty() && !plain.contains("你是测试助手") && !plain.contains("cap__remember"), "{plain}");
}

/// 2026-11-26 动作声明了 always（要和 sessions 一起）：不按需加载，一直给那几段会话——请求的工具里直接有它，按需的清单里不列；
/// 别的会话照样看不到（Friday 助手管会话的工具：先 load_tools 取回要多占一轮，设了每次最多调用工具几轮时第一次只剩一轮）
#[test]
fn always_actions_are_given_to_their_sessions() {
    let (work, home) = scratch("always-actions");
    let model = fake_model(&home.join("requests.jsonl"));
    let (mine, other) = ("9a0c2c4e-7a1b-4c55-9d3e-2b6f1a0e9c11", "2d2e3f40-5a6b-4c7d-8e9f-a0b1c2d3e4f5");
    let script = json!([
        { "delay": 0.3, "send": request(1, "sessions.create", json!({ "id": mine, "cwd": work, "instructions": "你是测试助手。", "owner": "#assistant" })) },
        { "delay": 0.1, "send": request(2, "sessions.create", json!({ "id": other, "cwd": work })) },
        { "delay": 0.1, "send": request(3, "ask", json!({ "session": mine, "text": "只聊天" })) },
        { "delay": 0.1, "send": request(4, "ask", json!({ "session": other, "text": "只聊天" })) },
    ]);
    configure_cap(&home, script, "done");
    let config = std::fs::read_to_string(home.join("capabilities.json"))
        .unwrap()
        .replace(r#""CAP_RECEIVES""#, &format!(r#""CAP_ACTION_SESSIONS":"{mine}","CAP_ACTION_ALWAYS":"1","CAP_RECEIVES""#));
    std::fs::write(home.join("capabilities.json"), config).unwrap();
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || [3, 4].iter().all(|id| response(&received(&home), *id).is_some())), "{:?}", received(&home));
    let requests: Vec<Value> =
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let tools = |request: &Value| -> Vec<String> {
        request["tools"].as_array().into_iter().flatten().filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string)).collect()
    };
    let system = |request: &Value| request["messages"][0]["content"].as_str().unwrap_or("").to_string();
    let assistant = requests.iter().find(|request| system(request).contains("你是测试助手")).expect("助手那段没发请求");
    assert!(tools(assistant).contains(&"cap__remember".to_string()), "{:?}", tools(assistant));
    assert!(!system(assistant).contains("cap__remember（"), "按需清单里不该再列：{}", system(assistant));
    let plain = requests.iter().find(|request| !system(request).contains("你是测试助手")).expect("别的会话没发请求");
    assert!(!tools(plain).contains(&"cap__remember".to_string()) && !system(plain).contains("cap__remember"), "{:?}", tools(plain));
}

/// 像 Friday 的网关那样连进来：主令牌、说自己能批准；返回读到的消息的通道和写的一头
fn connect_as_approver(home: &Path) -> (std::net::TcpStream, std::sync::mpsc::Receiver<Value>) {
    use std::io::{BufRead, BufReader, Write};
    // 正写着的读不全，再看一眼
    let find = || {
        let entries = std::fs::read_dir(home.join("instances")).ok()?;
        entries.flatten().find_map(|entry| serde_json::from_slice::<Value>(&std::fs::read(entry.path()).ok()?).ok())
    };
    assert!(wait_until(30, || find().is_some()), "没有登记");
    let entry = find().unwrap();
    let mut stream = std::net::TcpStream::connect(entry["address"].as_str().unwrap()).unwrap();
    writeln!(stream, "{}", json!({ "jsonrpc": "2.0", "method": "auth", "params": { "token": entry["token"] } })).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut writer = stream.try_clone().unwrap();
    let reader = BufReader::new(stream.try_clone().unwrap());
    std::thread::spawn(move || {
        for line in reader.lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            if message["method"] == "initialize" {
                let reply = json!({ "jsonrpc": "2.0", "id": message["id"], "result": {
                    "protocolVersion": "1", "name": "friday", "approves": true, "sessions": "all", "receives": ["done"] } });
                let _ = writeln!(writer, "{reply}");
                continue;
            }
            if message["method"] == "initialized" || message["method"] == "event" {
                continue;
            }
            if sender.send(message).is_err() {
                break;
            }
        }
    });
    (stream, receiver)
}

#[test]
fn waits_for_an_approver_to_connect() {
    use std::io::Write;
    let (work, home) = scratch("approver-later");
    let model = fake_model(&home.join("requests.jsonl"));
    // 交话的能力自己不能批；一直开着的大脑没人能批时等，不马上不做
    let write = r#"调用工具 write_file 参数 {"path":"z.txt","content":"z"}"#;
    configure_cap(&home, json!([{ "delay": 0.3, "send": sense(write, "queue") }]), "done");
    // 没人能批时命令行里跑的只等 1 秒；别处交来的不限时
    let _edith = command(&home, model.port, &work, &["run", "-C", work.to_str().unwrap()])
        .env_remove("EDITH_PERMISSION_MODE")
        .env("EDITH_APPROVER_PATIENCE", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(Running)
        .unwrap();
    assert!(wait_until(30, || std::fs::read_dir(home.join("instances")).is_ok_and(|mut dir| dir.next().is_some())), "大脑没登记");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!work.join("z.txt").exists(), "没批准就写了");
    let script = command(&home, model.port, &work, &["attach", &write.replace('z', "s")])
        .env_remove("EDITH_PERMISSION_MODE")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let said = text(&script);
    assert!(said.contains("等能批准的界面连上来") && said.contains("没人能批") && !work.join("s.txt").exists(), "{said}");
    // 能批准的连上来：问它；会话列表报着在干的那一轮
    let (mut stream, messages) = connect_as_approver(&home);
    let approve = messages.recv_timeout(Duration::from_secs(10)).expect("连上来没问它批准");
    assert_eq!(approve["method"], "approve", "{approve}");
    assert!(approve["params"]["call"].as_str().is_some_and(|call| !call.is_empty()), "{approve}");
    writeln!(stream, "{}", json!({ "jsonrpc": "2.0", "id": 7, "method": "sessions.list", "params": {} })).unwrap();
    let listed = messages.recv_timeout(Duration::from_secs(10)).expect("sessions.list 没回话");
    let working = listed["result"].as_array().unwrap().iter().find(|session| session["working"] == true).cloned().expect("没有在干的会话");
    assert_eq!(working["turn"]["text"], write, "{working}");
    writeln!(stream, "{}", json!({ "jsonrpc": "2.0", "id": approve["id"], "result": { "decision": "allow" } })).unwrap();
    assert!(wait_until(30, || work.join("z.txt").exists()), "批准了没写");
}

/// 等批准时用户没点、另外说了话：这件先不做，马上看那句，还要做的再问。话还没看到就要批准的，先看话，不去问
#[test]
fn words_come_before_a_nod() {
    let (work, home) = scratch("instead");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| _ = command.env_remove("EDITH_PERMISSION_MODE"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e94";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let write = |name: &str| format!(r#"调用工具 write_file 参数 {{"path":"{name}","content":"x"}}"#);
    let say = |desk: &mut Desk, text: &str, how: &str| {
        desk.ask("sense", json!({ "text": text, "kind": "user", "session": id, "urgency": how })).unwrap();
    };
    let next = |desk: &mut Desk, what: &str, wanted: &dyn Fn(&Value) -> bool| {
        let early = desk.events.iter().position(wanted);
        early.map(|at| desk.events.remove(at)).unwrap_or_else(|| desk.until(what, wanted))
    };
    let asks = |message: &Value| message["method"] == "approve";
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    let about = |asked: &Value, name: &str| asked["params"]["summary"].as_str().unwrap_or("").contains(name);

    say(&mut desk, &write("a.txt"), "queue");
    let first = next(&mut desk, "问批准", &asks);
    assert!(about(&first, "a.txt"), "{first}");
    say(&mut desk, &write("b.txt"), "interject");
    next(&mut desk, "收掉第一件", &|message| {
        message["method"] == "approve.cancel" && message["params"]["call"] == first["params"]["call"]
    });
    let second = next(&mut desk, "问第二件", &asks);
    assert!(about(&second, "b.txt"), "{second}");
    next(&mut desk, "说这件先不做", &|message| {
        let data = &message["params"]["data"];
        message["params"]["type"] == "approval"
            && data["instead"] == true
            && data["waiting"] == false
            && data["call"] == first["params"]["call"]
    });
    desk.write(json!({ "jsonrpc": "2.0", "id": second["id"], "result": { "decision": "allow" } }));
    next(&mut desk, "做完", &done);
    assert!(work.join("b.txt").exists() && !work.join("a.txt").exists());
    let seen = requests(&home).last().unwrap()["messages"].to_string();
    assert!(seen.contains("先说了别的（就在后面），所以没做"), "{seen}");

    // 它还在想的时候说的：它要写 c 时那句还没看到，先看那句
    say(&mut desk, &format!("想一会儿 {}", write("c.txt")), "queue");
    std::thread::sleep(Duration::from_secs(1));
    say(&mut desk, &write("d.txt"), "interject");
    let third = next(&mut desk, "问批准", &asks);
    assert!(about(&third, "d.txt"), "没看话就先问了：{third}");
    desk.write(json!({ "jsonrpc": "2.0", "id": third["id"], "result": { "decision": "deny" } }));
    next(&mut desk, "做完", &done);
    assert!(!work.join("c.txt").exists() && !work.join("d.txt").exists());

    // 打断（助手那边忙着时说的）：停下这一轮、带着那句重来，也是另外说了话；点了停的不是
    for (name, how) in [("e.txt", "interrupt"), ("f.txt", "stop")] {
        say(&mut desk, &write(name), "queue");
        let asked = next(&mut desk, "问批准", &asks);
        assert!(about(&asked, name), "{asked}");
        match how {
            "stop" => _ = desk.ask("sessions.stop", json!({ "id": id })).unwrap(),
            how => say(&mut desk, "只聊天", how),
        }
        let over = next(&mut desk, "不等了", &|message| {
            let data = &message["params"]["data"];
            message["params"]["type"] == "approval" && data["waiting"] == false && data["call"] == asked["params"]["call"]
        });
        assert_eq!(over["params"]["data"]["instead"] == true, how == "interrupt", "{how}：{over}");
        for _ in 0..if how == "stop" { 1 } else { 2 } {
            next(&mut desk, "做完", &done);
        }
        assert!(!work.join(name).exists());
    }
}

/// 摆着的问题只有用户自己说的话能收掉：派出去的子智能体这时交回来不算
#[test]
fn a_question_outlives_reports() {
    let (work, home) = scratch("question-reports");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e95";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "派活测试，慢一点");
    let text = r#"调用工具 ask_user 参数 {"question":"哪种样式","options":["卡片","列表"]}"#;
    desk.ask("sense", json!({ "text": text, "kind": "user", "session": id })).unwrap();
    let asks = |message: &Value| message["method"] == "question";
    let early = desk.events.iter().position(asks);
    let question = early.map(|at| desk.events.remove(at)).unwrap_or_else(|| desk.until("来问", asks));
    let back = |message: &Value| {
        let data = &message["params"]["data"];
        message["params"]["type"] == "notice" && data["text"].as_str().is_some_and(|text| text.contains("交回了结果"))
    };
    if !desk.events.iter().any(back) {
        desk.until("子智能体交回", back);
    }
    std::thread::sleep(Duration::from_secs(1));
    desk.ask("sessions.list", json!({})).unwrap();
    assert!(!desk.events.iter().any(|message| message["method"] == "question.cancel"), "交回来把题收掉了");
    desk.write(json!({ "jsonrpc": "2.0", "id": question["id"], "result": { "answers": ["列表"] } }));
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    desk.until("做完", done);
    let seen = requests(&home).last().unwrap()["messages"].to_string();
    assert!(seen.contains("哪种样式 → 列表") && seen.contains("交回结果"), "{seen}");
}

/// 子智能体的时限只算它干活的工夫：等人批准时不走
#[test]
fn a_helpers_deadline_stops_while_someone_decides() {
    use std::io::Write;
    let (work, home) = scratch("deadline-waits");
    let model = fake_model(&home.join("requests.jsonl"));
    // 它派出去的在等人批准，它自己的也不走
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let below = dispatch("带头", json!([{ "task": chore("子任务", &[&remove("旧的.txt")]), "name": "清理的" }]));
    let tasks = json!([{ "task": "子任务：写一个文件", "name": "写的", "deadline_seconds": 4 }, { "task": below, "name": "带头的" }]);
    configure_cap(&home, json!([{ "delay": 0.3, "send": sense(&format!("按活派活 {tasks}"), "queue") }]), "done");
    let _edith = command(&home, model.port, &work, &["run", "-C", work.to_str().unwrap()])
        .env_remove("EDITH_PERMISSION_MODE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(Running)
        .unwrap();
    let (mut stream, messages) = connect_as_approver(&home);
    let asked: Vec<Value> = (0..2).map(|_| messages.recv_timeout(Duration::from_secs(30)).expect("没问批准")).collect();
    assert!(asked.iter().all(|approve| approve["params"]["agent"].is_string()), "{asked:?}");
    std::thread::sleep(Duration::from_secs(5));
    for approve in &asked {
        writeln!(stream, "{}", json!({ "jsonrpc": "2.0", "id": approve["id"], "result": { "decision": "allow" } })).unwrap();
    }
    let requests = || std::fs::read_to_string(home.join("requests.jsonl")).unwrap_or_default();
    let back = |name: &str| requests().contains(&format!("子 Agent「{name}」交回结果"));
    assert!(wait_until(30, || ["写的", "清理的", "带头的"].into_iter().all(back)), "没做完：{}", requests());
    assert!(work.join("sub.txt").exists() && !work.join("旧的.txt").exists());
    assert!(!requests().contains("时间到了：先停下手上的"), "{}", requests());
}

#[test]
fn linger_exits_when_idle() {
    let (work, home) = scratch("linger");
    let model = fake_model(&home.join("requests.jsonl"));
    let started = Instant::now();
    let output = command(&home, model.port, &work, &["run", "--idle", "--linger", "2", "-C", work.to_str().unwrap()]).output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert!(started.elapsed() < Duration::from_secs(20), "闲着没退");
    assert!(text(&output).contains("闲了 2 秒"), "{}", text(&output));
    assert!(common::registry(&home).is_empty(), "登记没删");
}

#[test]
fn lost_registration_comes_back() {
    let (work, home) = scratch("lost-registration");
    let model = fake_model(&home.join("requests.jsonl"));
    let _edith = run(&home, model.port, &work);
    let registered = || {
        let entries = std::fs::read_dir(home.join("instances")).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).find(|path| path.extension().is_some_and(|extension| extension == "json"))
    };
    assert!(wait_until(20, || registered().is_some()), "没登记");
    std::fs::remove_file(registered().unwrap()).unwrap();
    assert!(wait_until(20, || registered().is_some()), "登记没补回来");
}

/// 拷一份程序来跑（换的是这份，不动 cargo 编的那个）
fn own_copy(home: &Path) -> std::path::PathBuf {
    let dir = home.join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(if cfg!(windows) { "edith.exe" } else { "edith" });
    std::fs::copy(env!("CARGO_BIN_EXE_edith"), &exe).unwrap();
    exe
}

/// 装新版本：换掉程序文件（Unix 上像部署脚本那样 mv 盖过去；Windows 上跑着的程序文件不能删，改名后放新的）
fn upgrade(exe: &Path) {
    let fresh = exe.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_edith"), &fresh).unwrap();
    std::fs::OpenOptions::new().append(true).open(&fresh).unwrap().write_all(b"\0").unwrap();
    if cfg!(windows) {
        std::fs::rename(exe, exe.with_extension(uuid::Uuid::new_v4().to_string())).unwrap();
    }
    std::fs::rename(&fresh, exe).unwrap();
}

/// 装了新版，大脑手上的活都停在那儿等（等点头、等网，自己的、派出去的）：不等它们完，换成新的，新的接着等。
/// 手上真在做的做完再换；没有界面连着，没人起新的，不换
#[test]
fn an_upgrade_does_not_wait_for_what_only_waits() {
    upgrades("upgrade-waiting", |chore| chore);
}

/// 在做的是派出去的
#[test]
fn an_upgrade_waits_for_the_ones_sent_out() {
    upgrades("upgrade-sent", |chore| dispatch("派去跑", json!([{ "name": "丙", "task": chore }])));
}

fn upgrades(name: &str, sent: impl Fn(String) -> String) {
    let (work, home) = scratch(name);
    let log = home.join("requests.jsonl");
    let mut model = fake_model(&log);
    let (exe, port) = (own_copy(&home), model.port);
    // 赖着不退的：大脑退出时等它 3 秒
    configure_cap(&home, json!({}), "");
    let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
    let stays = "import subprocess, sys, time; subprocess.run(sys.argv[1:]); time.sleep(600)";
    config["capabilities"][0]["args"] = json!(["-c", stays, python(), "-u", fake("cap.py")]);
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    let attach = || {
        Desk::attach_with(&home, port, &work, |command| {
            let mut own = std::process::Command::new(&exe);
            own.args(command.get_args()).current_dir(&work);
            own.envs(command.get_envs().filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned()))));
            *command = own;
            command.env_remove("EDITH_PERMISSION_MODE");
        })
    };
    let brain = || registry(&home).first().map(|entry| entry["pid"].clone()).unwrap_or_default();
    let mut desk = attach();
    let start = |desk: &mut Desk, mode: &str, text: &str| {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user", "mode": mode })).unwrap();
        id
    };
    ["一.txt", "二.txt"].iter().for_each(|file| std::fs::write(work.join(file), "x").unwrap());
    let mine = start(&mut desk, "auto", &chore("自己清", &[&remove("一.txt")]));
    // 派出去的又往下派了一个，来问的是下面那个
    let below = dispatch("带头", json!([{ "name": "乙", "task": chore("清", &[&remove("二.txt")]) }]));
    let team = start(&mut desk, "auto", &dispatch("派出去", json!([{ "name": "甲", "task": below }])));
    let asks = |id: &str| {
        let id = id.to_string();
        move |message: &Value| message["method"] == "approve" && message["params"]["session"] == id.as_str()
    };
    let first = [desk.next("来问自己的", asks(&mine)), desk.next("来问派出去的", asks(&team))];
    desk.next("派出去的那一轮做完", done_in(&team));
    let ran = || std::fs::read(work.join("跑过.txt")).unwrap_or_default().iter().filter(|byte| **byte == b'1').count();
    let busy = start(&mut desk, "full", &sent(chore("跑着", &["echo 1 >> 跑过.txt", "sleep 14", "echo 1 >> 跑过.txt"])));
    assert!(wait_until(30, || ran() == 1));
    model.cut();
    let old = brain();
    upgrade(&exe);
    assert!(wait_until(60, || ran() == 2) && alive(&old), "手上还在做就换了");
    // 界面都走了
    drop(desk);
    std::thread::sleep(Duration::from_secs(14));
    assert!(alive(&old), "没人连着就退了，没人起新的");

    let (seen, since) = (attach(), Instant::now());
    while seen.messages.recv_timeout(Duration::from_secs(30)).is_ok() {}
    assert!(since.elapsed() < Duration::from_secs(30), "停在那儿等的也算在干活，一直不换");
    // 一断就来接：旧的还在等它起的程序退
    let mut desk = attach();
    assert_ne!(brain(), old);
    let again = [desk.next("再来问自己的", asks(&mine)), desk.next("再来问派出去的", asks(&team))];
    assert_eq!([&again[0]["params"], &again[1]["params"]], [&first[0]["params"], &first[1]["params"]]);
    model.back(&log);
    again.iter().for_each(|asked| desk.decide(asked, "allow"));
    for id in [&mine, &team, &busy] {
        desk.all_back(id);
        let talk = desk.talk(id);
        assert!(talk.len() > 1 && !talk.iter().any(|said| said.contains("没做完")), "{talk:?}");
    }
    assert!(!work.join("一.txt").exists() && !work.join("二.txt").exists());
    assert_eq!(ran(), 2, "做过的又做了一遍");
}

#[test]
fn linger_exits_after_upgrade_when_calm() {
    let (work, home) = scratch("linger-upgrade");
    let model = fake_model(&home.join("requests.jsonl"));
    let exe = own_copy(&home);
    let command = command(&home, model.port, &work, &["run", "--idle", "--linger", "600", "-C", work.to_str().unwrap()]);
    let mut child = std::process::Command::new(&exe)
        .args(command.get_args())
        .envs(command.get_envs().filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned()))))
        .current_dir(&work)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let registered = || !common::registry(&home).is_empty();
    assert!(wait_until(20, registered), "没登记");
    upgrade(&exe);
    let started = Instant::now();
    let exited = wait_until(40, || child.try_wait().unwrap().is_some());
    if !exited {
        let _ = child.kill();
    }
    let mut stderr = String::new();
    let _ = std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr);
    assert!(exited, "换了程序文件、闲着也没退：{stderr}");
    assert!(stderr.contains("换成了新版本"), "{stderr}");
    assert!(started.elapsed() < Duration::from_secs(40));
    assert!(!registered(), "登记没删");
}

#[test]
fn session_changes_list_diff_and_revert() {
    let (work, home) = scratch("changes");
    // y.txt 在 git 里：命令改了它也找得到原文
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&work)
            .output()
            .unwrap();
        assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
    };
    git(&["init", "-q"]);
    std::fs::write(work.join("y.txt"), "原来\n").unwrap();
    git(&["add", "y.txt"]);
    git(&["commit", "-q", "-m", "y"]);
    let model = fake_model(&home.join("requests.jsonl"));
    // 工具新建 x.txt；命令往 y.txt 后面加一行
    let wrote = edith(&home, model.port, &work, &[r#"调用工具 write_file 参数 {"path":"x.txt","content":"新的\n"}"#]);
    assert!(wrote.status.success(), "{}", text(&wrote));
    // 英文、Windows 上用 Add-Content（Windows PowerShell 5.1 的 >> 写的是 UTF-16，就不算文本、数不了行）
    let command = if cfg!(windows) { "Add-Content -Encoding ascii y.txt added" } else { "echo added >> y.txt" };
    let call = format!("调用工具 run_shell 参数 {}", json!({ "command": command }));
    let appended = edith(&home, model.port, &work, &["-c", &call]);
    assert!(appended.status.success(), "{}", text(&appended));
    let session = common::read_sessions(&home, &work)[0]["id"].as_str().unwrap().to_string();
    let ask = |script: Value, wanted: i64| -> Vec<Value> {
        configure_cap(&home, script, "done");
        let _edith = run(&home, model.port, &work);
        assert!(wait_until(30, || response(&received(&home), wanted).is_some()), "{:?}", received(&home));
        received(&home)
    };
    let messages = ask(json!([{ "delay": 0.3, "send": request(1, "changes.list", json!({ "session": session })) }]), 1);
    let files = response(&messages, 1).unwrap()["result"]["files"].as_array().unwrap().clone();
    let find = |name: &str| {
        files
            .iter()
            .find(|file| file["path"].as_str().unwrap().ends_with(name))
            .cloned()
            .unwrap_or_else(|| panic!("改动里没有 {name}：{files:?}"))
    };
    let (x, y) = (find("x.txt"), find("y.txt"));
    assert_eq!((x["status"].as_str(), x["added"].as_i64()), (Some("A"), Some(1)));
    assert_eq!(
        (y["status"].as_str(), y["known"].as_bool(), y["added"].as_i64(), y["removed"].as_i64()),
        (Some("M"), Some(true), Some(1), Some(0))
    );
    // 看改动、撤销全部
    let y_path = y["path"].as_str().unwrap().to_string();
    std::fs::remove_file(home.join("cap.jsonl")).unwrap();
    let messages = ask(
        json!([
            { "delay": 0.3, "send": request(2, "changes.diff", json!({ "session": session, "path": y_path })) },
            { "delay": 0.3, "send": request(3, "changes.revert", json!({ "session": session })) },
        ]),
        3,
    );
    let diff = &response(&messages, 2).unwrap()["result"];
    assert_eq!(diff["old"].as_str(), Some("原来\n"), "{diff}");
    assert!(diff["new"].as_str().unwrap().contains("added"), "{diff}");
    assert_eq!(response(&messages, 3).unwrap()["result"]["failed"], json!([]));
    assert_eq!(std::fs::read_to_string(work.join("y.txt")).unwrap(), "原来\n");
    assert!(!work.join("x.txt").exists(), "新建的没删");
}

#[test]
fn every_approver_is_asked_and_the_rest_are_told() {
    use std::io::Write;
    let (work, home) = scratch("approvers");
    let model = fake_model(&home.join("requests.jsonl"));
    let write = r#"调用工具 write_file 参数 {"path":"w.txt","content":"w"}"#;
    configure_cap(&home, json!([{ "delay": 2.0, "send": sense(write, "queue") }]), "done");
    let _edith = command(&home, model.port, &work, &["run", "-C", work.to_str().unwrap()])
        .env_remove("EDITH_PERMISSION_MODE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(Running)
        .unwrap();
    assert!(wait_until(30, || std::fs::read_dir(home.join("instances")).is_ok_and(|mut dir| dir.next().is_some())), "大脑没登记");
    // 两个客户端都连着：两边都问
    let (mut first, first_messages) = connect_as_approver(&home);
    let (_second, second_messages) = connect_as_approver(&home);
    let asked = first_messages.recv_timeout(Duration::from_secs(15)).expect("第一个没被问");
    assert_eq!(asked["method"], "approve", "{asked}");
    let other = second_messages.recv_timeout(Duration::from_secs(15)).expect("第二个没被问");
    assert_eq!(other["method"], "approve", "{other}");
    // 等着的时候才连上来的也问
    let (_late, late_messages) = connect_as_approver(&home);
    let late = late_messages.recv_timeout(Duration::from_secs(5)).expect("后连上来的没被问");
    assert_eq!((late["method"].as_str(), &late["params"]["call"]), (Some("approve"), &asked["params"]["call"]), "{late}");
    // 第一个先答：别的收到 approve.cancel
    writeln!(first, "{}", json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "decision": "allow" } })).unwrap();
    let cancel = second_messages.recv_timeout(Duration::from_secs(10)).expect("第二个没收到 approve.cancel");
    assert_eq!(cancel["method"], "approve.cancel", "{cancel}");
    assert_eq!(cancel["params"]["call"], asked["params"]["call"]);
    let cancel = late_messages.recv_timeout(Duration::from_secs(10)).expect("后来的没收到 approve.cancel");
    assert_eq!(cancel["method"], "approve.cancel", "{cancel}");
    assert!(wait_until(30, || work.join("w.txt").exists()), "批准了没写");
}

#[test]
fn sessions_fork_truncate_and_copy() {
    let (work, home) = scratch("fork");
    let model = fake_model(&home.join("requests.jsonl"));
    assert!(edith(&home, model.port, &work, &["第一句"]).status.success());
    assert!(edith(&home, model.port, &work, &["-c", "第二句"]).status.success());
    let session = common::read_sessions(&home, &work)[0]["id"].as_str().unwrap().to_string();
    let branch = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e6f";
    // 一样样来，等它回了再说下一样
    let mut desk = Desk::attach(&home, model.port, &work);
    // 前两条另存一份；整段藏起来存一份（分出去的另一支）
    let fork = desk.ask("sessions.fork", json!({ "id": session, "keep": 2 })).unwrap()["id"].as_str().unwrap().to_string();
    let hidden = desk.ask("sessions.fork", json!({ "id": session, "newID": branch, "hidden": true })).unwrap();
    assert_eq!(hidden["owner"], "#branch");
    // 截到前两条，再换回整段；藏起来的那份不在列表里
    desk.ask("sessions.truncate", json!({ "id": session, "keep": 2 })).unwrap();
    let listed = desk.ask("sessions.list", json!({})).unwrap();
    let listed: Vec<&str> = listed.as_array().unwrap().iter().filter_map(|item| item["id"].as_str()).collect();
    assert!(listed.contains(&fork.as_str()) && !listed.contains(&branch), "{listed:?}");
    desk.ask("sessions.copy", json!({ "id": session, "from": branch })).unwrap();
    // 用过的 id 不能再用
    desk.ask("sessions.fork", json!({ "id": session, "newID": branch })).unwrap_err();
    let sessions = common::read_sessions(&home, &work);
    let history = |id: &str| sessions.iter().find(|item| item["id"] == id).unwrap()["history"].as_array().unwrap().len();
    // 两轮的全部（截短后又换回来了）
    let full = history(branch);
    assert!(full > 2);
    assert_eq!((history(&fork), history(&session)), (2, full));
}

/// 桌面客户端那一头：`edith --stdio attach 目录`，发一条、等它的回话
/// 等得最久：命令在 GitHub 的 Windows 机器上（32 位、arm64）光起一个 PowerShell 就要十几秒
const SLOW: Duration = Duration::from_secs(90);

struct Desk {
    _child: Running,
    writer: std::process::ChildStdin,
    messages: std::sync::mpsc::Receiver<Value>,
    events: Vec<Value>,
    next: i64,
    /// 来回说了什么、什么时候（毫秒）：没过的时候打出来看卡在哪
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    began: Instant,
    /// 它写到标准错误的
    said: std::path::PathBuf,
}

impl Drop for Desk {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let (log, said) = (self.log.lock().unwrap(), std::fs::read_to_string(&self.said).unwrap_or_default());
            eprintln!("---- 和大脑的来回（最后 80 条）\n{}\n---- 它自己说的\n{said}", log[log.len().saturating_sub(80)..].join("\n"));
        }
    }
}

fn note(log: &std::sync::Mutex<Vec<String>>, began: Instant, way: &str, message: &Value) {
    let text: String = message.to_string().chars().take(300).collect();
    let mut log = log.lock().unwrap();
    // 反复问同一句的只留最近一次：不然全是它
    if let Some(method) = message["method"].as_str().filter(|_| way == ">") {
        let asked = |line: &String| line.contains(" > ") && line.contains(&format!("\"{method}\""));
        if let Some(at) = log.len().checked_sub(2).filter(|at| asked(&log[*at])) {
            log.truncate(at);
        }
    }
    log.push(format!("{:>7} {way} {text}", began.elapsed().as_millis()));
}

impl Desk {
    fn attach(home: &Path, port: u16, work: &Path) -> Desk {
        Desk::attach_with(home, port, work, |_| {})
    }

    fn attach_with(home: &Path, port: u16, work: &Path, change: impl FnOnce(&mut std::process::Command)) -> Desk {
        Desk::attach_saying(home, port, work, change, json!({}))
    }

    /// more：握手的回话里另外带的
    fn attach_saying(home: &Path, port: u16, work: &Path, change: impl FnOnce(&mut std::process::Command), more: Value) -> Desk {
        use std::io::{BufRead, BufReader};
        let mut command = command(home, port, work, &["--stdio", "--linger", "2", "attach", work.to_str().unwrap()]);
        change(&mut command);
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::fs::File::options().create(true).append(true).open(home.join("said.txt")).unwrap())
            .spawn()
            .unwrap();
        let (writer, reader) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let (sender, messages) = std::sync::mpsc::channel();
        let (log, began) = (std::sync::Arc::new(std::sync::Mutex::new(Vec::new())), Instant::now());
        let heard = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str(&line) else { continue };
                note(&heard, began, "<", &message);
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut desk =
            Desk { _child: Running(child), writer, messages, events: Vec::new(), next: 1, log, began, said: home.join("said.txt") };
        let hello = desk.until("起来、来握手", |message| message["method"] == "initialize");
        let mut answer = json!({ "protocolVersion": "1", "name": "desktop", "receives": ["*", "changed", "rest"], "sessions": "all", "approves": true, "asks": true, "secrets": true });
        answer.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        // 不等 initialized，紧跟着就问（early）
        assert_eq!(hello["params"]["early"], true);
        let answer = json!({ "jsonrpc": "2.0", "id": hello["id"], "result": answer });
        write!(desk.writer, "{answer}\n{}\n", request(1, "modes.default", json!({}))).unwrap();
        desk.writer.flush().unwrap();
        desk.until("握完手", |message| message["method"] == "initialized");
        let early = desk.until("回紧跟着问的", |message| message["id"] == 1 && message.get("method").is_none());
        assert!(early["result"]["mode"].is_string(), "{early}");
        desk
    }

    fn write(&mut self, message: Value) {
        note(&self.log, self.began, ">", &message);
        writeln!(self.writer, "{message}").unwrap();
        self.writer.flush().unwrap();
    }

    /// 等到想要的那条。大脑自己起不来的时限是 30 秒：多等一会儿，好让它把原因说出来
    fn until(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = match self.messages.recv_timeout(SLOW) {
                Ok(message) => message,
                Err(error) => panic!("等不到大脑{what}（{error}）；之前说的：{:?}", self.events),
            };
            if wanted(&message) {
                return message;
            }
            self.events.push(message);
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.next += 1;
        let id = self.next;
        self.write(request(id, method, params));
        let answer = self.until(&format!("回 {method}"), |message| message["id"] == id && message.get("method").is_none());
        answer.get("result").cloned().ok_or_else(|| answer["error"].clone())
    }

    /// 发一句，等这一轮做完，回 done 的 data
    fn say(&mut self, session: &str, text: &str) -> Value {
        self.ask("sense", json!({ "text": text, "kind": "user", "session": session })).unwrap();
        let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == session;
        let early = self.events.iter().position(done);
        let event = match early {
            Some(at) => self.events.remove(at),
            None => self.until("做完这一轮", done),
        };
        event["params"]["data"].clone()
    }
}

/// 用户那边和这台机器不在一个时区（连着远程的 UTC 服务器）：告诉模型的是用户的钟点，下次没人说也记得；一样了就不用记
#[test]
fn clocks_follow_the_person_not_the_machine() {
    let (work, home) = scratch("clock");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e8a";
    let noted = home.join("utc-offset");
    // 尼泊尔：哪台机器都不会碰巧一样
    let zone = chrono::FixedOffset::east_opt(345 * 60).unwrap();
    let clock = || chrono::Utc::now().with_timezone(&zone).format("%Y年%-m月%-d日 | %H:").to_string();
    let last = || requests(&home).last().unwrap()["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    // 正好跨过整点的，说之前、说之后的都算
    let told = |before: &str| {
        let (said, after) = (last(), clock());
        let right = [before, &after].iter().any(|clock| clock.split('|').all(|part| said.contains(part)));
        assert!(right && said.contains("，用户那边的时间；这台机器是"), "{before} {said}");
    };
    let before = clock();
    let mut desk = Desk::attach_saying(&home, model.port, &work, |_| {}, json!({ "utcOffset": 345 }));
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "只聊天");
    told(&before);
    assert_eq!(std::fs::read_to_string(&noted).unwrap().trim(), "345");
    drop(desk);
    // 大脑闲够了退掉，再起来的没人说过
    std::thread::sleep(Duration::from_secs(3));
    let before = clock();
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.say(id, "只聊天");
    told(&before);
    drop(desk);
    let here = chrono::Local::now().offset().local_minus_utc() / 60;
    let mut desk = Desk::attach_saying(&home, model.port, &work, |_| {}, json!({ "utcOffset": here }));
    desk.say(id, "只聊天");
    assert!(!last().contains("用户那边"), "一样的不多说：{}", last());
    assert!(!noted.exists());
}

/// 模型什么也不回：再问两次，还是空的就说出来，历史里不留空话；一直做一模一样的一步：先拦下，再停下
#[test]
fn a_model_that_makes_no_sense_is_stopped() {
    let (work, home) = scratch("odd");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e89";
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    assert!(desk.say(id, "空着回")["error"].as_str().unwrap().contains("什么也没回"));
    assert_eq!(requests(&home).len(), 3);
    assert!(desk.say(id, "老调一个")["error"].as_str().unwrap().contains("一模一样"));
    let sent = requests(&home);
    assert_eq!(sent.len(), 3 + 10);
    let last = sent.last().unwrap()["messages"].as_array().unwrap();
    let ran = |text: &str| last.iter().filter(|m| m["role"] == "tool" && m["content"].as_str().unwrap().contains(text)).count();
    assert_eq!((ran("没有执行"), last.iter().filter(|m| m["role"] == "tool").count()), (4, 9), "前 5 次真的做，后面拦下");
    let ids: std::collections::HashSet<String> =
        last.iter().filter_map(|m| m["tool_calls"][0]["id"].as_str().map(str::to_string)).collect();
    assert_eq!(ids.len(), 9, "编号不重");
    assert!(desk.say(id, "只聊天")["error"].is_null());
    let sent = requests(&home);
    let blank = |m: &&Value| m["role"] == "assistant" && m["tool_calls"].is_null() && m["content"].as_str().unwrap().trim().is_empty();
    assert_eq!(sent.last().unwrap()["messages"].as_array().unwrap().iter().filter(blank).count(), 0);
}

/// GBK 的文件：读出来是正常的字，改完还是 GBK，搜得到，改动看得了、撤得回，界面拿得到编码
#[test]
fn old_encodings_stay_what_they_were() {
    let (work, home) = scratch("gbk");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e88";
    // 「波特率 9600\r\n温度过高\r\n」
    let old = b"\xb2\xa8\xcc\xd8\xc2\xca 9600\r\n\xce\xc2\xb6\xc8\xb9\xfd\xb8\xdf\r\n";
    std::fs::write(work.join("uart.c"), old).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let call = |desk: &mut Desk, name: &str, arguments: Value| desk.say(id, &format!("调用工具 {name} 参数 {arguments}")).to_string();
    assert!(call(&mut desk, "read_file", json!({ "path": "uart.c" })).contains("波特率 9600"));
    call(&mut desk, "edit_file", json!({ "path": "uart.c", "old_text": "波特率 9600", "new_text": "波特率 115200" }));
    let now = [&old[..7], b"115200", &old[11..]].concat();
    assert_eq!(std::fs::read(work.join("uart.c")).unwrap(), now);
    // 存不下的字：不改，说是哪个
    assert!(call(&mut desk, "edit_file", json!({ "path": "uart.c", "old_text": "115200", "new_text": "👍" })).contains("存不下「👍」"));
    assert!(call(&mut desk, "search_files", json!({ "pattern": "温度.高" })).contains("uart.c:2"));
    let path = desk.ask("changes.list", json!({ "session": id })).unwrap()["files"][0]["path"].clone();
    let diff = desk.ask("changes.diff", json!({ "session": id, "path": path })).unwrap();
    assert!(diff["old"].as_str().unwrap().contains("波特率 9600") && diff["new"].as_str().unwrap().contains("波特率 115200"), "{diff}");
    assert_eq!(desk.ask("files.get", json!({ "path": path })).unwrap()["charset"], "GBK");
    desk.ask("changes.revert", json!({ "session": id })).unwrap();
    assert_eq!(std::fs::read(work.join("uart.c")).unwrap(), old);
}

/// 两段会话、我自己和它的命令都动了一个文件：撤哪段只退哪段改的
#[test]
fn undoing_one_session_leaves_the_rest() {
    let (work, home) = scratch("undo-both");
    let model = fake_model(&home.join("requests.jsonl"));
    let ids = ["7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e91", "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e92"];
    let file = work.join("a.txt");
    std::fs::write(&file, "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    for id in ids {
        desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    }
    let mut change = |id: &str, old: &str, new: &str| {
        desk.say(id, r#"调用工具 read_file 参数 {"path":"a.txt"}"#);
        desk.say(id, &format!("调用工具 edit_file 参数 {}", json!({ "path": "a.txt", "old_text": old, "new_text": new })));
    };
    change(ids[0], "1", "一");
    change(ids[1], "3", "三");
    let mine = std::fs::read_to_string(&file).unwrap().replace('9', "九");
    std::fs::write(&file, mine).unwrap();
    let python = python().replace('\\', "/");
    let script = "t=open('a.txt',encoding='utf-8').read().replace('5','50');open('a.txt','w',encoding='utf-8',newline='').write(t)";
    let run = format!("{}{python} -c \"{script}\"", if cfg!(windows) { "& " } else { "" });
    desk.say(ids[0], &format!("调用工具 run_shell 参数 {}", json!({ "command": run })));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "一\n2\n三\n4\n50\n6\n7\n8\n九\n");
    let undo = |desk: &mut Desk, id: &str| desk.ask("changes.revert", json!({ "session": id })).unwrap()["failed"].clone();
    assert_eq!(undo(&mut desk, ids[0]), json!([]));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n三\n4\n5\n6\n7\n8\n九\n");
    assert_eq!(undo(&mut desk, ids[1]), json!([]));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n5\n6\n7\n8\n九\n");
}

/// 换个名字：Windows 上有程序在里面时换不了，等它退
fn moved(from: &Path, to: &Path) {
    let done = wait_until(if cfg!(windows) { 20 } else { 0 }, || std::fs::rename(from, to).is_ok());
    assert!(done || std::fs::rename(from, to).is_ok(), "{} 换不了名字", from.display());
}

/// 项目目录改了名：会话、只对这个项目的记忆、改动的基线跟到新目录；挪到别的盘上（认不准）的问一句再接
#[test]
fn sessions_follow_a_renamed_directory() {
    let (work, home) = scratch("renamed");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e77";
    let old = work.join("旧的");
    std::fs::create_dir_all(old.join(".git")).unwrap();
    let project = |dir: &Path| dir.to_string_lossy().replace('\\', "/");
    let mut desk = Desk::attach(&home, model.port, &old);
    desk.ask("sessions.create", json!({ "id": id, "cwd": old })).unwrap();
    desk.say(id, "只聊天");
    drop(desk);
    let memory = |dir: &Path| json!({ "items": [{ "id": "m1", "kind": "fact", "text": "用 pnpm", "project": project(dir) }] }).to_string();
    std::fs::write(home.join("memory.json"), memory(&old)).unwrap();
    let data = std::fs::read_dir(home.join("projects")).unwrap().flatten().next().unwrap().path();
    std::fs::create_dir_all(data.join("changes").join(id)).unwrap();
    let index = json!({ "next": 1, "files": [{ "path": format!("{}/a.txt", project(&old)), "existed": false }] });
    std::fs::write(data.join("changes").join(id).join("index.json"), index.to_string()).unwrap();
    let archive = data.join("sessions").join(format!("{id}.jsonl"));
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(86_400);
    std::fs::File::options().append(true).open(&archive).unwrap().set_modified(long_ago).unwrap();

    let new = work.join("新的");
    moved(&old, &new);
    std::fs::write(new.join("a.txt"), "x\n").unwrap();
    let mut desk = Desk::attach(&home, model.port, &new);
    let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    assert!(row["id"] == id && row["cwd"].as_str().unwrap().ends_with("新的"), "{row}");
    // 排在原来的位置，没跳到最前
    let updated = chrono::DateTime::parse_from_rfc3339(row["updated"].as_str().unwrap()).unwrap();
    assert!(updated.timestamp() <= chrono::Utc::now().timestamp() - 86_000, "{updated}");
    let changed = desk.ask("changes.list", json!({ "session": id })).unwrap();
    assert!(changed["files"][0]["path"].as_str().unwrap().ends_with("新的/a.txt"), "{changed}");
    assert!(std::fs::read_to_string(home.join("memory.json")).unwrap().contains("新的"));
    let left = walk(&data);
    assert!(left.is_empty(), "没挪干净：{left:?}");
    assert!(!data.exists() && desk.ask("sessions.strays", json!({})).unwrap() == json!([]));
    desk.say(id, "只聊天");
    drop(desk);

    // 那边还在干活时改名：先不接，停了再开就接过来（Windows 不让改正用着的目录）
    if !cfg!(windows) {
        let mut busy = Desk::attach(&home, model.port, &new);
        busy.ask("sense", json!({ "text": "慢慢说", "kind": "user", "session": id })).unwrap();
        busy.until("写起来", |message| message["params"]["type"] == "text");
        let newer = work.join("更新的");
        std::fs::rename(&new, &newer).unwrap();
        let mut desk = Desk::attach(&home, model.port, &newer);
        assert_eq!(desk.ask("sessions.list", json!({})).unwrap(), json!([]));
        busy.ask("sessions.stop", json!({ "id": id })).unwrap();
        busy.until("停下", |message| message["params"]["type"] == "done");
        drop((busy, desk));
        std::thread::sleep(Duration::from_secs(4));
        let mut desk = Desk::attach(&home, model.port, &newer);
        assert_eq!(desk.ask("sessions.list", json!({})).unwrap()[0]["id"], id);
        drop(desk);
        std::fs::rename(&newer, &new).unwrap();
        drop(Desk::attach(&home, model.port, &new));
    }

    // 挪到别处（换了一个目录，内容抄过去）：不自己接，问的时候给出来
    let far = work.join("别处").join("新的");
    std::fs::create_dir_all(far.join(".git")).unwrap();
    assert!(wait_until(20, || std::fs::remove_dir_all(&new).is_ok() || !new.exists()));
    let mut desk = Desk::attach(&home, model.port, &far);
    assert_eq!(desk.ask("sessions.list", json!({})).unwrap(), json!([]));
    let strays = desk.ask("sessions.strays", json!({})).unwrap();
    assert!(strays.as_array().unwrap().len() == 1 && strays[0]["count"] == 1, "{strays}");
    assert_eq!(desk.ask("sessions.adopt", json!({ "dir": strays[0]["dir"] })).unwrap()["count"], 1);
    assert_eq!(desk.ask("sessions.list", json!({})).unwrap()[0]["id"], id);
    desk.say(id, "只聊天");
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
    all.flat_map(|path| if path.is_dir() { [vec![path.clone()], walk(&path)].concat() } else { vec![path] }).collect()
}

/// 工作目录、放数据的地方没了（改名、拔盘）：不换到别处干活，不在原处另建一份；放回来接着干
#[test]
#[cfg_attr(windows, ignore = "Windows 不让改正用着的目录的名字")]
fn nothing_happens_elsewhere_when_a_directory_is_gone() {
    let (work, home) = scratch("dir-gone");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e76";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "只聊天");
    for (dir, says) in [(&work, "工作目录找不到了"), (&home, "放对话和设置的地方找不到了")] {
        let away = dir.with_file_name("挪走了");
        std::fs::rename(dir, &away).unwrap();
        // 登记每秒看一眼，没了会补：这时不能补
        std::thread::sleep(Duration::from_millis(1300));
        let refused = desk.ask("sense", json!({ "text": "接着干", "kind": "user", "session": id })).unwrap_err();
        assert!(refused.to_string().contains(says), "{refused}");
        assert!(!dir.exists(), "{} 又被建出来了", dir.display());
        std::fs::rename(&away, dir).unwrap();
        desk.say(id, "只聊天");
    }
}

/// 两个客户端开着同一段会话：一边改名、置顶、选模型、排话、换分支、删，另一边都知道；自己改的不推给自己
#[test]
fn a_change_in_one_client_reaches_the_other() {
    let (work, home) = scratch("two-clients");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut one = Desk::attach(&home, model.port, &work);
    let mut two = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e71";
    let told = |desk: &mut Desk, what: &str| {
        let wanted = |message: &Value| message["params"]["type"] == "changed" && message["params"]["session"] == id;
        let event = match desk.events.iter().position(wanted) {
            Some(at) => desk.events.remove(at),
            None => desk.until(&format!("说会话变了（{what}）"), wanted),
        };
        assert_eq!(event["params"]["data"]["what"], what, "{event}");
    };
    one.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    told(&mut two, "list");
    one.say(id, "只聊天");
    one.ask("sessions.pin", json!({ "id": id })).unwrap();
    told(&mut two, "list");
    // 只是看看选了什么：没变
    one.ask("sessions.prefs", json!({ "id": id })).unwrap();
    one.ask("sessions.prefs", json!({ "id": id, "mode": "plan" })).unwrap();
    told(&mut two, "prefs");
    let row = |desk: &mut Desk| desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    let idle = |desk: &mut Desk| assert!(wait_until(10, || row(desk)["working"] != true), "一直在干活");
    idle(&mut one);
    // 干活时：排一句、拿掉、改名（做完还是新名字）
    let long = one.ask("sense", json!({ "text": "慢很久", "kind": "user", "session": id })).unwrap();
    // 上一轮说完了还要收尾：这时发的会先排一下，多说一次变了
    if long["disposition"] != "started" {
        told(&mut two, "list");
    }
    let begun = |message: &Value| message["params"]["type"] == "turn.started" && message["params"]["data"]["text"] == "慢很久";
    if !two.events.iter().any(begun) {
        two.until("开始慢的那句", begun);
    }
    let queued = one.ask("sense", json!({ "text": "排着的", "kind": "user", "session": id, "urgency": "queue" })).unwrap();
    assert_eq!(queued["disposition"], "queued", "{queued}");
    told(&mut two, "list");
    one.ask("sessions.dequeue", json!({ "id": id, "turn": queued["turn"] })).unwrap();
    told(&mut two, "list");
    one.ask("sessions.rename", json!({ "id": id, "title": "干活时改的" })).unwrap();
    told(&mut two, "list");
    assert!(two.ask("sessions.list", json!({})).unwrap()[0]["working"] == true, "改名时已经做完了");
    one.ask("sense", json!({ "text": "又排一句", "kind": "user", "session": id, "urgency": "queue" })).unwrap();
    told(&mut two, "list");
    one.ask("sessions.stop", json!({ "id": id })).unwrap();
    // 排着的跟着清掉了，也要说
    told(&mut two, "list");
    assert!(two.ask("sessions.list", json!({})).unwrap()[0].get("queue").is_none(), "停了还排着");
    // 可能前面问列表时就到了
    let halted = |message: &Value| message["params"]["type"] == "done" && message["params"]["data"]["stopped"] == true;
    if !two.events.iter().any(halted) {
        two.until("停下", halted);
    }
    idle(&mut two);
    assert_eq!(row(&mut two)["title"], "干活时改的");
    // 另一边改，这边也知道；没经过大脑改的（网关直接写了文件）也能来说一声
    two.ask("sessions.branch", json!({ "id": id, "at": 0 })).unwrap();
    told(&mut one, "history");
    two.ask("sessions.touch", json!({ "id": id, "what": "prefs" })).unwrap();
    told(&mut one, "prefs");
    // 加了模型：不属于哪段会话
    two.ask("models.save", json!({ "baseURL": "http://127.0.0.1:9/v1", "model": "多的一个" })).unwrap();
    one.until("说模型变了", |message| message["params"]["type"] == "changed" && message["params"]["data"]["what"] == "models");
    two.ask("sessions.remove", json!({ "id": id })).unwrap();
    told(&mut one, "gone");
    for desk in [&mut one, &mut two] {
        desk.ask("ping", json!({})).unwrap();
        assert!(!desk.events.iter().any(|event| event["params"]["type"] == "changed"), "多推了：{:?}", desk.events);
    }
}

#[test]
fn a_fresh_machine_is_set_up_from_the_desktop() {
    // 什么模型都没配：大脑照样起来，发话说缺模型；从界面配好就能用
    let (work, home) = scratch("fresh");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL").env_remove("EDITH_API_KEY");
    });
    assert_eq!(desk.ask("models.list", json!({})).unwrap(), json!({ "default": "", "models": [] }));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e70";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let failed = match desk.ask("sense", json!({ "text": "在吗", "kind": "user", "session": id })) {
        Ok(_) => desk.until("说没有模型", |message| message["params"]["type"] == "done")["params"]["data"]["error"].to_string(),
        Err(error) => error.to_string(),
    };
    assert!(failed.contains("模型"), "{failed}");
    let base = format!("http://127.0.0.1:{}/v1", model.port);
    assert!(desk.ask("models.offered", json!({ "baseURL": base })).unwrap_err().to_string().contains("直接填模型名"));
    let saved = desk.ask("models.save", json!({ "baseURL": base, "model": "fake", "apiKey": "k" })).unwrap();
    desk.ask("models.default", json!({ "id": saved["id"] })).unwrap();
    let done = desk.say(id, "只聊天");
    assert!(done["error"].is_null() && !done["answer"].as_str().unwrap().is_empty(), "{done}");
    let archive =
        std::fs::read_dir(home.join("projects")).unwrap().flatten().map(|entry| entry.path().join(format!("sessions/{id}.jsonl")));
    let archive = std::fs::File::options().append(true).open(archive.into_iter().find(|path| path.exists()).unwrap()).unwrap();
    archive.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200)).unwrap();
    let was = desk.ask("sessions.list", json!({})).unwrap()[0]["updated"].clone();
    assert_eq!(desk.ask("sessions.rename", json!({ "id": id, "title": " 新 名字\n" })).unwrap()["title"], "新 名字");
    let now = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    assert_eq!((&now["title"], &now["updated"]), (&json!("新 名字"), &was), "改名不算动过");
    // 带 delta：第一次全给，之后只给变了的、没了的
    assert_eq!(desk.ask("sessions.list", json!({ "delta": true })).unwrap()["sessions"][0]["title"], "新 名字");
    assert_eq!(desk.ask("sessions.list", json!({ "delta": true })).unwrap(), json!({ "sessions": [], "gone": [] }));
    desk.ask("sessions.pin", json!({ "id": id })).unwrap();
    assert_eq!(desk.ask("sessions.list", json!({})).unwrap()[0]["pinned"], true);
    assert_eq!(desk.ask("sessions.list", json!({ "delta": true })).unwrap()["sessions"][0]["pinned"], true);
    let short = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].clone();
    assert_eq!(desk.ask("sessions.list", json!({ "delta": true })).unwrap()["sessions"].as_array().unwrap().len(), 1);
    desk.ask("sessions.remove", json!({ "id": short })).unwrap();
    assert_eq!(desk.ask("sessions.list", json!({ "delta": true })).unwrap(), json!({ "sessions": [], "gone": [short] }));
    desk.ask("sessions.pin", json!({ "id": id, "pinned": false })).unwrap();
    assert!(desk.ask("sessions.list", json!({})).unwrap()[0]["pinned"].is_null());
    assert!(desk.ask("sessions.pin", json!({ "id": "没有" })).is_err());
    std::fs::write(work.join("a.bin"), [1u8, 2, 3]).unwrap();
    let level = desk.ask("files.list", json!({ "path": work })).unwrap();
    assert!(level["items"].as_array().unwrap().iter().any(|item| item["name"] == "a.bin" && item["dir"] == false), "{level}");
    assert!(desk.ask("files.list", json!({ "path": work.join("没有这个") })).is_err());
    let space = desk.ask("space.list", json!({})).unwrap();
    let talks = space["items"].as_array().unwrap().iter().find(|item| item["id"] == "talks").unwrap();
    assert!(talks["bytes"].as_u64() > Some(0) && talks["spare"] == 0, "{space}");
    assert!(desk.ask("space.clear", json!({ "id": "talks" })).is_err());
    assert_eq!(desk.ask("space.clear", json!({ "id": "uploads" })).unwrap()["freed"], 0);
    let got = desk.ask("files.get", json!({ "path": work.join("a.bin"), "offset": 1 })).unwrap();
    let part = desk.ask("files.get", json!({ "path": work.join("a.bin"), "offset": 1, "limit": 1 })).unwrap();
    assert!(part["size"] == got["size"] && part["data"].as_str().unwrap().len() == 4, "{part}");
    assert_eq!((got["size"].as_u64(), got["data"].as_str()), (Some(3), Some("AgM=")));
    // 断了接着要的看它变没变
    let listed = level["items"].as_array().unwrap().iter().find(|item| item["name"] == "a.bin").unwrap();
    assert!(got["modified"].as_u64() > Some(1_600_000_000_000) && got["modified"] == listed["modified"], "{got}");
}

#[test]
fn questions_are_answered_on_the_desktop() {
    let (work, home) = scratch("ask");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    // 答不了题的（这里是命令行）不给这个工具
    assert!(edith(&home, model.port, &work, &["只聊天"]).status.success());
    assert!(!std::fs::read_to_string(&log).unwrap().contains("ask_user"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e71";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let text = r#"调用工具 ask_user 参数 {"questions":[{"question":"哪种样式","options":[{"label":"卡片","detail":"占地方"},"列表"],"recommended":2}]}"#;
    let asked = |desk: &mut Desk| {
        desk.ask("sense", json!({ "text": text, "kind": "user", "session": id })).unwrap();
        let early = desk.events.iter().position(|message| message["method"] == "question");
        early.map(|at| desk.events.remove(at)).unwrap_or_else(|| desk.until("来问", |message| message["method"] == "question"))
    };
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    let question = asked(&mut desk);
    let first = &question["params"]["questions"][0];
    assert_eq!((first["options"][0]["detail"].as_str(), first["recommended"].as_i64()), (Some("占地方"), Some(1)), "{question}");
    // 第一个还连着，换一个后连上的来答：第一个收掉
    let mut other = Desk::attach(&home, model.port, &work);
    let early = other.events.iter().position(|message| message["method"] == "question");
    let same =
        early.map(|at| other.events.remove(at)).unwrap_or_else(|| other.until("也来问", |message| message["method"] == "question"));
    assert_eq!(same["params"], question["params"]);
    // 半路来的补得上前面：说的那句、正在等的那次调用；没要就不带
    let got = other.ask("sessions.get", json!({ "id": id, "live": true })).unwrap();
    let kinds: Vec<&str> = got["live"]["events"].as_array().unwrap().iter().filter_map(|event| event["type"].as_str()).collect();
    assert_eq!((kinds.first(), kinds.last()), (Some(&"turn.started"), Some(&"tool")), "{got}");
    assert_eq!((&got["live"]["turn"], got["live"]["n"].as_u64()), (&got["working"], Some(kinds.len() as u64)), "{got}");
    assert_eq!(got["live"]["events"][0]["data"]["text"], text);
    assert!(other.ask("sessions.get", json!({ "id": id })).unwrap().get("live").is_none());
    other.write(json!({ "jsonrpc": "2.0", "id": same["id"], "result": { "answers": ["卡片"] } }));
    desk.until("第一个收掉", |message| message["method"] == "question.cancel" && message["params"]["session"] == id);
    let answer = desk.until("做完", done)["params"]["data"]["answer"].to_string();
    assert!(answer.contains("哪种样式 → 卡片"), "{answer}");
    let got = other.ask("sessions.get", json!({ "id": id, "live": true })).unwrap();
    assert!(got.get("live").is_none(), "做完了还带着：{got}");
    drop(other);
    // 不点，另外说一句：收掉题，照那句接着做
    asked(&mut desk);
    desk.ask("sense", json!({ "text": "先不管样式，瀑布流", "kind": "user", "session": id, "urgency": "interject" })).unwrap();
    let cancelled = |message: &Value| message["method"] == "question.cancel" && message["params"]["session"] == id;
    if !desk.events.iter().any(cancelled) {
        desk.until("收掉题", cancelled);
    }
    desk.until("做完", done);
    // 在别处答（助手页、聊天工具）：事件里有题；答上了就收掉界面上的，再答一次说没在问
    let question = asked(&mut desk);
    let call = question["params"]["call"].clone();
    let told =
        |waiting: bool| move |message: &Value| message["params"]["type"] == "question" && message["params"]["data"]["waiting"] == waiting;
    let waiting = |desk: &mut Desk| {
        let list = desk.ask("sessions.list", json!({})).unwrap();
        list.as_array().unwrap().iter().find(|one| one["id"] == id).unwrap()["waiting"].clone()
    };
    let now = waiting(&mut desk);
    assert_eq!((&now[0]["type"], &now[0]["data"]["call"]), (&json!("question"), &call), "半路连上的看得到它在问：{now}");
    let answer = json!({ "session": id, "call": call, "answers": ["列表"] });
    assert_eq!(desk.ask("questions.answer", answer.clone()).unwrap()["resolved"], true);
    let result = desk.until("做完", done)["params"]["data"]["answer"].to_string();
    assert!(result.contains("哪种样式 → 列表"), "{result}");
    let events: Vec<Value> = desk.events.iter().filter(|message| told(true)(message) || told(false)(message)).cloned().collect();
    let (began, ended) = (&events[events.len() - 2]["params"]["data"], &events[events.len() - 1]["params"]["data"]);
    assert_eq!((&began["call"], began["questions"][0]["options"][1]["label"].as_str()), (&call, Some("列表")), "{began}");
    assert_eq!((&ended["call"], ended["answer"].as_str()), (&call, Some("已选：列表")), "{ended}");
    assert_eq!(desk.ask("questions.answer", answer).unwrap()["resolved"], false);
    assert!(waiting(&mut desk).as_array().is_none_or(Vec::is_empty));
    // 按内容找会话：用户的话、回答都算，发出时间不算
    let found = desk.ask("sessions.search", json!({ "query": "瀑布流 样式" })).unwrap();
    assert_eq!((found.as_array().unwrap().len(), found[0]["id"].as_str()), (1, Some(id)), "{found}");
    assert!(found[0]["text"].as_str().unwrap().contains("瀑布流"), "{found}");
    assert_eq!(desk.ask("sessions.search", json!({ "query": "发出时间" })).unwrap(), json!([]));
}

/// 做完一轮说还能接着做哪一块：界面会显示的才有这个工具；开着「自动继续」的自己开下一轮，用户没说话最多五轮
#[test]
fn the_next_piece_is_offered_or_just_done() {
    let (work, home) = scratch("next");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e92";
    let offers = |text: &str| format!("调用工具 offer_next 参数 {}", json!({ "text": text }));
    let given = || requests(&home).last().unwrap()["tools"].to_string().contains("offer_next");
    let mut plain = Desk::attach(&home, model.port, &work);
    plain.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    plain.say(id, "只聊天");
    assert!(!given(), "不会显示的界面不给");
    drop(plain);
    let mut desk = Desk::attach_saying(&home, model.port, &work, |_| {}, json!({ "offers": true }));
    assert_eq!(desk.ask("modes.default", json!({})).unwrap()["autoContinue"], false);
    // 没开：说完就停，等人点
    let done = desk.say(id, &offers("只聊天：第二块"));
    assert_eq!((&done["next"], &done["more"]), (&json!("只聊天：第二块"), &Value::Null), "{done}");
    assert!(given() && desk.say(id, "只聊天")["next"].is_null());
    // 计划模式里交的是计划：不给
    desk.ask("sense", json!({ "text": "只聊天", "kind": "user", "session": id, "mode": "plan" })).unwrap();
    let over = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    desk.until("做完", over);
    assert!(!given());
    assert_eq!(desk.ask("modes.default", json!({ "autoContinue": true })).unwrap()["autoContinue"], true);
    // 开着：自己接着做，历史里写明不是用户说的；一直有下一块的，五轮以后停下来等人
    let words = (0..7).fold("只聊天：都好了".to_string(), |next, _| offers(&next));
    desk.events.clear();
    let mut rounds = vec![desk.say(id, &words)];
    while rounds.last().unwrap()["more"] == true {
        rounds.push(desk.until("接着做完一轮", over)["params"]["data"].clone());
    }
    assert_eq!(rounds.len(), 1 + 5, "{rounds:?}");
    assert!(rounds.last().unwrap()["next"].as_str().unwrap().starts_with("调用工具 offer_next"), "停下来时还说得出下一块");
    let began: Vec<Value> = desk
        .events
        .iter()
        .filter(|m| m["params"]["type"] == "turn.started")
        .map(|m| m["params"]["data"]["origin"]["kind"].clone())
        .collect();
    assert_eq!(began.iter().filter(|kind| **kind == "next").count(), 5, "{began:?}");
    let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    let own = got["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user" && m["content"].to_string().contains("开着「自动继续」"))
        .count();
    assert_eq!(own, 5);
    // 跟这段会话无关的：开着也不自己做，等用户另开一段
    let apart = format!("调用工具 offer_next 参数 {}", json!({ "text": "只聊天：另一件事", "apart": true }));
    let done = desk.say(id, &apart);
    assert_eq!((&done["next"], &done["apart"], &done["more"]), (&json!("只聊天：另一件事"), &json!(true), &Value::Null), "{done}");
    // 用户又说了话：重新数；做不下去的（没有下一块）就到此为止
    desk.events.clear();
    assert_eq!(desk.say(id, &offers("只聊天：最后一块"))["more"], true);
    let last = desk.until("接着做完", over)["params"]["data"].clone();
    assert!(last["more"].is_null() && last["next"].is_null(), "{last}");
}

/// 交付里只说了「要接着做就说一声」、没出卡片的：单独问一句，卡片补上；问的、回的都不给人看，也不进历史
#[test]
fn a_next_piece_left_in_words_becomes_a_card() {
    let (work, home) = scratch("nextwords");
    let model = fake_model(&home.join("requests.jsonl"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e93";
    let mut desk = Desk::attach_saying(&home, model.port, &work, |_| {}, json!({ "offers": true }));
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let said = "原样回答：注册做好了。接下来是登录，需要的时候说一声。";
    let done = desk.say(id, said);
    assert_eq!((&done["next"], &done["apart"]), (&json!("只聊天：做登录"), &Value::Null), "{done}");
    assert!(done["answer"].as_str().unwrap().starts_with("注册做好了。接下来是登录，需要的时候说一声。"), "交付还是原来那段：{done}");
    let asked = requests(&home);
    assert_eq!(asked.len(), 2, "只多问一次");
    // 给的是同一套系统提示和工具，前面的都命中缓存
    assert_eq!((&asked[0]["tools"], &asked[0]["messages"][0]), (&asked[1]["tools"], &asked[1]["messages"][0]));
    // say 等到了 done 就回来，done 自己不在 events 里：只看前面的
    let kinds: Vec<&str> = desk.events.iter().filter_map(|m| m["params"]["type"].as_str()).collect();
    let at = |kind: &str| kinds.iter().position(|k| *k == kind).unwrap_or_else(|| panic!("{kind}：{kinds:?}"));
    assert!(at("text") < at("tool") && at("tool") < at("result") && !kinds.contains(&"notice"), "{kinds:?}");
    let history = desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().clone();
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!(history[1]["x_edith_next"]["text"], "只聊天：做登录");
    assert!(!history[1]["x_edith_steps"].to_string().contains("tool"));
    // 再说一句：发给模型的历史里没有这些
    let done = desk.say(id, "原样回答：好。另一个项目的登录还没做，要不要一起做你定。");
    assert_eq!((&done["next"], &done["apart"]), (&json!("只聊天：做登录"), &json!(true)), "{done}");
    let sent = requests(&home)[2]["messages"].to_string();
    assert!(!sent.contains("x_edith") && !sent.contains("交付检查"), "{sent}");
    // 后面排着用户的下一句：不问，直接做那句
    let before = requests(&home).len();
    let over = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    let slow = r#"调用工具 run_shell 参数 {"command":"sleep 1; echo 接下来是登录，需要的时候说一声"}"#;
    desk.ask("sense", json!({ "text": slow, "kind": "user", "session": id, "mode": "full" })).unwrap();
    desk.ask("sense", json!({ "text": "只聊天", "kind": "user", "session": id, "urgency": "queue" })).unwrap();
    let done = desk.until("前一句做完", over)["params"]["data"].clone();
    assert!(done["next"].is_null() && done["answer"].to_string().contains("需要的时候说一声"), "{done}");
    desk.until("排着的做完", over);
    assert!(!requests(&home)[before..].iter().any(|r| r["messages"].to_string().contains("交付检查")));
    // 问了说没有的、没提以后的、不会显示的界面：都没有卡片，后两种不多问
    assert!(desk.say(id, "原样回答：没有值得做的，接下来看你，要不要继续？")["next"].is_null());
    let before = requests(&home).len();
    assert!(desk.say(id, "原样回答：改好了，测试都过。")["next"].is_null());
    assert_eq!(requests(&home).len(), before + 1);
    drop(desk);
    let mut plain = Desk::attach(&home, model.port, &work);
    assert!(plain.say(id, said)["next"].is_null());
    assert_eq!(requests(&home).len(), before + 2);
}

/// 仓库里的子目录：平时接的是整个仓库的；它自己名下有会话的接它自己的
#[test]
fn a_directory_with_its_own_sessions_is_attached_as_it_is() {
    let (work, home) = scratch("ownsessions");
    let model = fake_model(&home.join("requests.jsonl"));
    let (own, plain) = (work.join("own"), work.join("plain"));
    for dir in [&own, &plain] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // 聊过以后外面才建了仓库
    assert!(edith(&home, model.port, &own, &["只聊天：子目录的"]).status.success());
    std::fs::create_dir_all(work.join(".git")).unwrap();
    assert!(edith(&home, model.port, &work, &["只聊天：仓库的"]).status.success());
    for (dir, title) in [(&own, "只聊天：子目录的"), (&plain, "只聊天：仓库的")] {
        let mut desk = Desk::attach(&home, model.port, dir);
        let list = desk.ask("sessions.list", json!({})).unwrap();
        assert_eq!((list.as_array().unwrap().len(), &list[0]["title"]), (1, &json!(title)), "{list}");
        assert!(desk.ask("sessions.get", json!({ "id": list[0]["id"] })).is_ok());
    }
}

#[test]
fn sessions_in_other_directories_are_listed() {
    let (work, home) = scratch("elsewhere");
    let model = fake_model(&home.join("requests.jsonl"));
    let (shop, gone, lab) = (work.with_file_name("shop"), work.with_file_name("gone"), home.join("lab"));
    for (dir, said) in [(&shop, "只聊天：加筛选"), (&gone, "只聊天：旧的"), (&lab, "只聊天：做实验"), (&work, "只聊天：这边的")]
    {
        std::fs::create_dir_all(dir).unwrap();
        assert!(edith(&home, model.port, dir, &[said]).status.success());
    }
    std::fs::remove_dir_all(&gone).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let list = desk.ask("sessions.elsewhere", json!({})).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1, "这个目录的、没了的、数据目录里面的都不算：{list}");
    assert!(list[0]["dir"].as_str().unwrap().ends_with("shop") && list[0]["sessions"][0]["title"] == "只聊天：加筛选", "{list}");
    // 那边又聊了一段：存档变了的重新读
    assert!(edith(&home, model.port, &shop, &["-c", "只聊天：再来"]).status.success());
    assert!(edith(&home, model.port, &shop, &["只聊天：换接口"]).status.success());
    let list = desk.ask("sessions.elsewhere", json!({})).unwrap();
    assert_eq!(list[0]["sessions"].as_array().unwrap().len(), 2, "{list}");
    // 头一轮还在跑的也有名字；在那边置顶的，这边也写着
    let mut there = Desk::attach(&home, model.port, &shop);
    there.ask("sessions.pin", json!({ "id": list[0]["sessions"][1]["id"] })).unwrap();
    let list = desk.ask("sessions.elsewhere", json!({})).unwrap();
    assert_eq!([0, 1].map(|n| list[0]["sessions"][n]["pinned"] == true), [false, true], "{list}");
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e83";
    there.ask("sessions.create", json!({ "id": id, "cwd": shop })).unwrap();
    let text = r#"调用工具 run_shell 参数 {"command":"sleep 3"}"#;
    there.ask("sense", json!({ "text": text, "kind": "user", "session": id })).unwrap();
    there.until("开始跑命令", |message| message["params"]["type"] == "tool");
    let list = desk.ask("sessions.elsewhere", json!({})).unwrap();
    let running = list[0]["sessions"].as_array().unwrap().iter().find(|session| session["id"] == id).unwrap().clone();
    assert!(text.starts_with(running["title"].as_str().filter(|title| !title.is_empty()).unwrap()), "{running}");
}

#[test]
fn secrets_are_asked_for_and_travel_by_name() {
    let (work, home) = scratch("secret");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    assert!(edith(&home, model.port, &work, &["只聊天"]).status.success());
    assert!(!std::fs::read_to_string(&log).unwrap().contains("request_secret"), "填不了密钥的界面不给这个工具");
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e72";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let asked = |desk: &mut Desk, value: Value| {
        let text = r#"调用工具 request_secret 参数 {"name":"demo_key","reason":"发请求用，去 example.com 拿"}"#;
        desk.ask("sense", json!({ "text": text, "kind": "user", "session": id })).unwrap();
        let wanted = |message: &Value| message["method"] == "secret";
        let early = desk.events.iter().position(wanted);
        let request = early.map(|at| desk.events.remove(at)).unwrap_or_else(|| desk.until("来要密钥", wanted));
        desk.write(json!({ "jsonrpc": "2.0", "id": request["id"], "result": value }));
        let done = desk.until("做完", |message| message["params"]["type"] == "done" && message["params"]["session"] == id);
        (request["params"].clone(), done["params"]["data"]["answer"].as_str().unwrap().to_string())
    };
    let (request, answer) = asked(&mut desk, json!({}));
    assert_eq!((request["name"].as_str(), request["reason"].as_str()), (Some("DEMO_KEY"), Some("发请求用，去 example.com 拿")));
    assert!(answer.contains("用户没给密钥 DEMO_KEY"), "{answer}");
    // 等着的时候在设置里加上了：不用再点，接着做
    let text = r#"调用工具 request_secret 参数 {"name":"LATER_KEY","reason":"x"}"#;
    desk.ask("sense", json!({ "text": text, "kind": "user", "session": id })).unwrap();
    if !desk.events.iter().any(|message| message["method"] == "secret") {
        desk.until("来要密钥", |message| message["method"] == "secret");
    }
    desk.ask("secrets.set", json!({ "name": "LATER_KEY", "value": "later" })).unwrap();
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    let early = desk.events.iter().position(done);
    let done = early.map(|at| desk.events.remove(at)).unwrap_or_else(|| desk.until("接着做完", done));
    assert!(done["params"]["data"]["answer"].as_str().unwrap().contains("已经有了"), "{done}");
    desk.ask("secrets.remove", json!({ "name": "LATER_KEY" })).unwrap();
    desk.events.clear();
    let (_, answer) = asked(&mut desk, json!({ "value": " demo-value-0123456789 " }));
    assert!(answer.contains("已经存好") && answer.contains("${secret:DEMO_KEY}"), "{answer}");
    // 有了就不再问
    let text = r#"调用工具 request_secret 参数 {"name":"DEMO_KEY","reason":"x"}"#;
    assert!(desk.say(id, text)["answer"].as_str().unwrap().contains("已经有了"));
    // 真执行时是值；写进文件的是值；读回来给模型看的又是名字
    let write = r#"调用工具 write_file 参数 {"path":"k.txt","content":"key=${secret:DEMO_KEY}"}"#;
    desk.say(id, write);
    assert_eq!(std::fs::read_to_string(work.join("k.txt")).unwrap(), "key=demo-value-0123456789");
    let answer = desk.say(id, r#"调用工具 read_file 参数 {"path":"k.txt"}"#)["answer"].to_string();
    assert!(answer.contains("key=${secret:DEMO_KEY}"), "{answer}");
    assert!(!std::fs::read_to_string(&log).unwrap().contains("demo-value"), "明文交给了模型");
    let got = desk.ask("sessions.get", json!({ "id": id })).unwrap().to_string();
    assert!(!got.contains("demo-value"), "明文进了存档：{got}");
    // 设置里：列名字和谁在用、加、删
    desk.ask("mcp.add", json!({ "name": "demo", "what": "https://example.invalid/mcp?key=${secret:DEMO_KEY}" })).unwrap();
    assert_eq!(desk.ask("secrets.list", json!({})).unwrap(), json!({ "secrets": [{ "name": "DEMO_KEY", "users": ["demo"] }] }));
    assert!(desk.ask("secrets.set", json!({ "name": "中文", "value": "x" })).is_err());
    desk.ask("secrets.set", json!({ "name": "other", "value": "1" })).unwrap();
    desk.ask("secrets.remove", json!({ "name": "DEMO_KEY" })).unwrap();
    assert_eq!(desk.ask("secrets.list", json!({})).unwrap(), json!({ "secrets": [{ "name": "OTHER", "users": [] }] }));
}

#[test]
fn old_talks_are_swept() {
    let (work, home) = scratch("sweep");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e74";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "先聊一句");
    // 会自动收之前存下的那种：存档里直接有明文
    let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    let projects = std::fs::read_dir(home.join("projects")).unwrap().flatten().map(|one| one.path());
    let file = projects.map(|one| one.join("sessions").join(format!("{id}.jsonl"))).find(|path| path.exists()).unwrap();
    let line = json!({ "type": "message", "message": { "role": "user", "content": format!("用 {token} 推") } });
    std::fs::write(&file, format!("{}{line}\n", std::fs::read_to_string(&file).unwrap())).unwrap();
    let seen = desk.ask("secrets.scan", json!({})).unwrap();
    assert!(!seen.to_string().contains(&token), "{seen}");
    let one = &seen["found"][0];
    assert_eq!((&one["name"], &one["sure"], &one["title"]), (&json!("GITHUB_TOKEN"), &json!(true), &json!("先聊一句")));
    let done = desk.ask("secrets.sweep", json!({ "ids": [one["id"]] })).unwrap();
    assert_eq!(done, json!({ "secrets": 1, "talks": 1, "busy": 0, "failed": [] }));
    assert_eq!(desk.ask("secrets.scan", json!({})).unwrap(), json!({ "found": [] }));
    // 接着聊：交给模型的、存下的都是名字，用的时候换得回去
    desk.say(id, r#"调用工具 write_file 参数 {"path":"t.txt","content":"${secret:GITHUB_TOKEN}"}"#);
    assert_eq!(std::fs::read_to_string(work.join("t.txt")).unwrap(), token);
    let all = std::fs::read_to_string(&log).unwrap() + &std::fs::read_to_string(&file).unwrap();
    assert!(!all.contains(&token) && all.contains("用 ${secret:GITHUB_TOKEN} 推"), "明文漏出去了");
    let list = desk.ask("secrets.list", json!({})).unwrap();
    assert_eq!(list["secrets"][0]["from"], "以前的对话记录");
    // 认错了：说不是密钥，以后也不列
    desk.ask("secrets.release", json!({ "name": "GITHUB_TOKEN" })).unwrap();
    std::fs::write(&file, format!("{}{line}\n", std::fs::read_to_string(&file).unwrap())).unwrap();
    assert_eq!(desk.ask("secrets.scan", json!({})).unwrap(), json!({ "found": [] }));
}

#[test]
fn pasted_secrets_are_put_away() {
    let (work, home) = scratch("paste");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e73";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    // 话里贴的：收进库、告诉界面叫什么，事件、存档、交给模型的都是名字
    let pasted = "ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
    let said = json!({ "text": format!("只聊天，用 {pasted}"), "kind": "user", "session": id });
    assert_eq!(desk.ask("sense", said).unwrap()["secrets"], json!(["GITHUB_TOKEN"]));
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    if !desk.events.iter().any(done) {
        desk.until("做完", done);
    }
    let started = desk.events.iter().find(|message| message["params"]["type"] == "turn.started").unwrap();
    assert_eq!(started["params"]["data"]["text"], "只聊天，用 ${secret:GITHUB_TOKEN}");
    desk.events.clear();
    assert!(std::fs::read_to_string(&log).unwrap().contains("## 密钥"), "没告诉模型怎么用");
    // 工具结果里冒出来的也收；同一个还用原来的名字
    std::fs::write(work.join("env.txt"), format!("GH={pasted}\nDB_PASSWORD=Tr0ub4dor-9x\n")).unwrap();
    let answer = desk.say(id, r#"调用工具 read_file 参数 {"path":"env.txt"}"#)["answer"].to_string();
    assert!(answer.contains("GH=${secret:GITHUB_TOKEN}") && answer.contains("DB_PASSWORD=${secret:DB_PASSWORD}"), "{answer}");
    let all = std::fs::read_to_string(&log).unwrap() + &desk.ask("sessions.get", json!({ "id": id })).unwrap().to_string();
    assert!(!all.contains(pasted) && !all.contains("Tr0ub4dor"), "明文漏出去了");
    let list = desk.ask("secrets.list", json!({})).unwrap();
    let from: Vec<(&str, &str)> =
        list["secrets"].as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap(), s["from"].as_str().unwrap())).collect();
    assert_eq!(from, [("DB_PASSWORD", "工具 read_file 的结果"), ("GITHUB_TOKEN", "你在对话里发的消息")]);
    // 说了不是密钥：以后不收；写着名字的照样换得回去
    desk.ask("secrets.release", json!({ "name": "DB_PASSWORD" })).unwrap();
    let answer = desk.say(id, r#"调用工具 read_file 参数 {"path":"env.txt"}"#)["answer"].to_string();
    assert!(answer.contains("DB_PASSWORD=Tr0ub4dor-9x"), "{answer}");
    desk.say(id, r#"调用工具 write_file 参数 {"path":"out.txt","content":"${secret:DB_PASSWORD} ${secret:GITHUB_TOKEN}"}"#);
    assert_eq!(std::fs::read_to_string(work.join("out.txt")).unwrap(), format!("Tr0ub4dor-9x {pasted}"));
    // 自己再存一遍：不再算自动收进来的
    desk.ask("secrets.set", json!({ "name": "GITHUB_TOKEN", "value": pasted })).unwrap();
    assert_eq!(desk.ask("secrets.list", json!({})).unwrap(), json!({ "secrets": [{ "name": "GITHUB_TOKEN", "users": [] }] }));
}

/// 插件带的命令、技能：从插件的文件夹读，名字前面带插件名；里面写的插件文件夹换成真的，放开的脚本不用批准；关掉就没有
#[cfg(unix)]
#[test]
fn commands_and_skills_that_plugins_bring() {
    let (work, home) = scratch("plugins");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let write = |path: std::path::PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let plugins = home.join("friday/plugins");
    let register = |on: bool| {
        let list = json!([{ "name": "ant", "enabled": on }, { "name": "关了的", "enabled": false }, { "name": "../ant" }]);
        write(plugins.join("plugins.json"), &json!({ "plugins": list }).to_string());
    };
    register(true);
    write(plugins.join("ant/scripts/say.sh"), "echo \"脚本 $1\"; cat");
    let script = r#"sh \"${CLAUDE_PLUGIN_ROOT}/scripts/say.sh\""#;
    write(
        plugins.join("ant/commands/status.md"),
        &format!(
            "---\ndescription: 看登录\nallowed-tools: Bash({} status), Bash({} ask:*)\n---\n现在：!`{} status`\n调用工具 run_shell 参数 {}",
            script.replace('\\', ""),
            script.replace('\\', ""),
            script.replace('\\', ""),
            format!(r#"{{"command":"{script} ask <<'QQ'\n$(touch 不该有); rm x\nQQ"}}"#)
        ),
    );
    write(plugins.join("关了的/commands/x.md"), "x");
    write(
        plugins.join("ant/skills/cli/SKILL.md"),
        "---\nname: cli\ndescription: 用命令行\n---\n只聊天：在 ${CLAUDE_PLUGIN_ROOT}/scripts 里",
    );
    // 网关给以前的大脑链的那份：不重复列
    std::fs::create_dir_all(home.join("skills")).unwrap();
    std::os::unix::fs::symlink(plugins.join("ant/skills/cli"), home.join("skills/ant-cli")).unwrap();
    write(home.join("skills/.friday-plugins.json"), r#"{"links":["ant-cli"]}"#);
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| _ = command.env_remove("EDITH_PERMISSION_MODE"));
    let names = |desk: &mut Desk| -> Vec<String> {
        let list = desk.ask("commands.list", json!({})).unwrap();
        list.as_array().unwrap().iter().map(|c| format!("{}｜{}", c["name"].as_str().unwrap(), c["source"].as_str().unwrap())).collect()
    };
    let brought = |names: Vec<String>| names.into_iter().filter(|name| name.contains("插件") || name.contains("cli")).collect::<Vec<_>>();
    assert_eq!(brought(names(&mut desk)), ["ant:status｜插件", "ant:cli｜插件"]);

    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e8a";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let over =
        |message: &Value| message["method"] == "approve" || message["params"]["type"] == "done" && message["params"]["session"] == id;
    let say = |desk: &mut Desk, said: &str| {
        desk.ask("sense", json!({ "text": said, "kind": "user", "session": id, "commands": true })).unwrap();
        let last = desk.until("做完或者要批准", over);
        if last["method"] == "approve" {
            return last.to_string();
        }
        std::fs::read_to_string(&log).unwrap().lines().last().unwrap().to_string()
    };
    let root = plugins.join("ant").to_string_lossy().into_owned();
    // 短名字只有一个对得上也认
    for typed in ["/ant:status", "/status"] {
        let sent = say(&mut desk, typed);
        let last = sent.split("用户用了命令").last().unwrap();
        assert!(last.contains("现在：脚本 status") && last.contains(&root), "{last}");
        assert!(last.contains("脚本 ask") && last.contains("$(touch 不该有); rm x"), "放开了的不用批准：{last}");
    }
    assert!(!work.join("不该有").exists());
    let sent = say(&mut desk, "/ant:cli");
    assert!(sent.contains(&format!("在 {root}/scripts 里")) && sent.contains(&format!("插件的文件夹 {root}")), "{sent}");
    // 让模型按那个路径读插件里的文件：不用批准；插件文件夹外面的照旧要
    let said = say(&mut desk, &format!(r#"调用工具 read_file 参数 {{"path":"{root}/scripts/say.sh"}}"#));
    assert!(said.split("role\":\"tool").last().unwrap().contains("脚本 $1"), "{said}");
    register(false);
    assert_eq!(brought(names(&mut desk)), [""; 0]);
    // 关掉了：不是装来给它看的了
    let asked = say(&mut desk, &format!(r#"调用工具 read_file 参数 {{"path":"{root}/scripts/say.sh"}}"#));
    assert!(asked.contains("读敏感的文件"), "{asked}");
    // 没人点头它会一直等：停掉，别留在后台
    desk.ask("sessions.stop", json!({ "id": id })).unwrap();
}

#[test]
fn slash_commands_and_files_from_the_desktop() {
    let (work, home) = scratch("slash");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let write = |path: std::path::PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(home.join("commands/git/发版.md"), "---\ndescription: 打标签发出去\nargument-hint: 版本号\n---\n只聊天：给 $1 打标签");
    write(home.join("skills/pdf/SKILL.md"), "---\nname: pdf\ndescription: 处理 PDF\n---\n只聊天：先装 qpdf");
    write(work.join("src/main.rs"), "");
    let mut desk = Desk::attach(&home, model.port, &work);
    let list = desk.ask("commands.list", json!({})).unwrap();
    let one = |name: &str| list.as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{list}")).clone();
    assert_eq!((one("git:发版")["hint"].as_str(), one("git:发版")["kind"].as_str()), (Some("版本号"), Some("command")));
    assert_eq!((one("pdf")["description"].as_str(), one("pdf")["kind"].as_str()), (Some("处理 PDF"), Some("skill")));
    assert_eq!(desk.ask("files.find", json!({ "query": "main" })).unwrap(), json!(["src/main.rs"]));

    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e81";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    for said in ["/git:发版 1.2", "/PDF", "/没有的 x"] {
        desk.ask("sense", json!({ "text": said, "kind": "user", "session": id, "commands": true })).unwrap();
        desk.until("做完", done);
    }
    // 头里的 model、allowed-tools；正文里的 !`命令`：放开了的先跑好，没放开的让模型跑（那时照常问）
    write(
        home.join("commands/看.md"),
        "---\nmodel: 小号\nallowed-tools: Bash(echo:*), Read\n---\n现在：!`echo 甲$1`\n然后：!`touch 不该有`\n调用工具 run_shell 参数 {\"command\":\"echo 跑到了\"}",
    );
    write(
        home.join("config.json"),
        &json!({ "permissions": { "deny": ["run_shell(touch*)"] }, "engines": [{ "id": "small", "title": "小号", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "fake-small", "apiKey": "k" }] }).to_string(),
    );
    desk.ask("sense", json!({ "text": "/看 乙", "kind": "user", "session": id, "commands": true })).unwrap();
    desk.until("做完", done);
    let sent = std::fs::read_to_string(&log).unwrap();
    let last = sent.lines().last().unwrap();
    assert!(
        last.contains("fake-small") && last.contains("甲乙") && last.contains("先用 run_shell 运行 `touch 不该有`"),
        "没展开对：{}",
        last.split("用户用了命令").last().unwrap()
    );
    assert!(last.contains("跑到了") && !last.contains("没做："), "放开了的不用批准");
    assert!(!work.join("不该有").exists());
    // 没说 commands 的（Friday 的网关自己展开）：原样
    desk.say(id, "/git:发版 只聊天");
    let stored = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    let said: Vec<(String, Value)> = stored["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .map(|item| (item["content"].as_str().unwrap().to_string(), item["x_edith_typed"].clone()))
        .collect();
    assert!(said[0].0.contains("用户用了命令 /git:发版（参数：1.2）") && said[0].0.contains("给 1.2 打标签"), "{said:?}");
    assert!(said[1].0.contains("先装 qpdf"), "{said:?}");
    assert_eq!((&said[0].1, &said[1].1), (&json!("/git:发版 1.2"), &json!("/PDF")));
    assert!(said[2].0.starts_with("/没有的 x") && said[2].1.is_null(), "{said:?}");
    assert!(said.last().unwrap().0.starts_with("/git:发版 只聊天") && said.last().unwrap().1.is_null(), "{said:?}");
    let sent = std::fs::read_to_string(&log).unwrap();
    assert!(sent.contains("给 1.2 打标签") && !sent.contains("x_edith_typed"));
    // 标题、搜索按打的那句
    let sessions = desk.ask("sessions.list", json!({})).unwrap();
    assert_eq!(sessions[0]["title"], "/git:发版 1.2");
    assert_eq!(desk.ask("sessions.search", json!({ "query": "qpdf" })).unwrap(), json!([]));
    // 正在干时打命令：自己是一件事，排到后面；别的话照旧补充进去
    let slow = r#"调用工具 run_shell 参数 {"command":"sleep 2"}"#;
    desk.ask("sense", json!({ "text": slow, "kind": "user", "session": id, "mode": "full" })).unwrap();
    let mut join = |text: &str| {
        let params = json!({ "text": text, "kind": "user", "session": id, "commands": true, "urgency": "interject" });
        desk.ask("sense", params).unwrap()["disposition"].as_str().unwrap().to_string()
    };
    assert_eq!((join("/pdf"), join("/没有的")), ("queued".into(), "interjected".into()));
}

/// 给一段会话另外加一个目录：提示词里告诉它，打「@」找得到（给全路径）；只管这一段
#[test]
fn a_session_takes_in_another_directory() {
    let (work, home) = scratch("dirs");
    let model = fake_model(&home.join("requests.jsonl"));
    let other = work.with_file_name("另一个 项目");
    std::fs::create_dir_all(other.join("src")).unwrap();
    std::fs::write(other.join("src/logo.svg"), "").unwrap();
    let shown = other.to_string_lossy().into_owned();
    let mut desk = Desk::attach(&home, model.port, &work);
    let mut open = || desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let (id, plain) = (open(), open());
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": id })).unwrap()["dirs"], json!([]));
    assert!(desk.ask("sessions.prefs", json!({ "id": id, "dirs": [other.join("没有")] })).is_err());
    // 重复的、工作目录自己不算
    let given = json!([shown, format!("{shown}/"), work]);
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": id, "dirs": given })).unwrap()["dirs"], json!([shown]));
    // 改别的不动它
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": id, "thinking": "low" })).unwrap()["dirs"], json!([shown]));
    let find = |desk: &mut Desk, id: &str| desk.ask("files.find", json!({ "query": "logo", "session": id })).unwrap();
    assert_eq!(find(&mut desk, &id), json!([format!("{}/src/logo.svg", shown.replace('\\', "/"))]));
    assert_eq!(find(&mut desk, &plain), json!([]));
    let mut told = |id: &str| {
        desk.say(id, "只聊天");
        requests(&home).last().unwrap()["messages"][0]["content"].to_string().contains("另一个 项目")
    };
    assert_eq!((told(&id), told(&plain)), (true, false));
    desk.ask("sessions.prefs", json!({ "id": id, "dirs": [] })).unwrap();
    desk.say(&id, "只聊天");
    assert!(!requests(&home).last().unwrap()["messages"][0]["content"].to_string().contains("另一个 项目"));
    let saved = std::fs::read_to_string(home.join("friday.json")).unwrap();
    assert!(!saved.contains("另一个 项目") && saved.contains("low"), "{saved}");
}

/// 子会话照上级另外加的目录：还没建出来就看得到，自己去掉过的不再照；智能体开的也一样
#[test]
fn a_child_session_keeps_the_added_directories() {
    let (work, home) = scratch("dirs-child");
    let model = fake_model(&home.join("requests.jsonl"));
    let other = work.with_file_name("另一个 项目");
    std::fs::create_dir_all(&other).unwrap();
    let shown = json!([other]);
    let mut desk = Desk::attach(&home, model.port, &work);
    let top = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].clone();
    desk.ask("sessions.prefs", json!({ "id": top, "dirs": shown })).unwrap();
    let (kid, bare) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": kid, "parent": top })).unwrap()["dirs"], shown);
    desk.ask("sessions.prefs", json!({ "id": bare, "dirs": [] })).unwrap();
    for id in [&kid, &bare] {
        desk.ask("sessions.create", json!({ "id": id, "cwd": work, "parent": top })).unwrap();
    }
    let mut dirs = |id: &str| desk.ask("sessions.prefs", json!({ "id": id, "parent": top })).unwrap()["dirs"].clone();
    assert_eq!((dirs(&kid), dirs(&bare)), (shown.clone(), json!([])));
    // 目录后来不在了：照样能建、能带着改别的
    std::fs::remove_dir_all(&other).unwrap();
    let call = json!({ "message": "只聊天", "title": "智能体开的" });
    desk.say(top.as_str().unwrap(), &format!("调用工具 create_session 参数 {call}"));
    let all = desk.ask("sessions.list", json!({})).unwrap();
    let made = all.as_array().unwrap().iter().find(|session| session["title"] == "智能体开的").expect("开好了")["id"].clone();
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": made })).unwrap()["dirs"], shown);
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": made, "dirs": shown, "thinking": "low" })).unwrap()["thinking"], "low");
}

/// 建会话时带着第一句：一次做完；断开了再来一遍不说两遍；交不成的不留空的
#[test]
fn a_session_starts_with_its_first_words() {
    let (work, home) = scratch("first");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = uuid::Uuid::new_v4().to_string();
    let create = |id: &str, first: Value| json!({ "id": id, "cwd": work, "first": first });
    let words = json!({ "text": "原样回答：图压好了", "kind": "user", "urgency": "queue" });
    assert_eq!(desk.ask("sessions.create", create(&id, words.clone())).unwrap()["first"], true);
    let get = |desk: &mut Desk| desk.ask("sessions.get", json!({ "id": id })).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(20);
    // 正在说、说完了，再来都不算
    assert_eq!(desk.ask("sessions.create", create(&id, words.clone())).unwrap()["first"], false);
    while get(&mut desk)["history"].as_array().unwrap().len() < 2 || !get(&mut desk)["working"].is_null() {
        assert!(std::time::Instant::now() < until, "{}", get(&mut desk));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(desk.ask("sessions.create", create(&id, words)).unwrap()["first"], false);
    assert_eq!(get(&mut desk)["history"].as_array().unwrap().len(), 2);
    // 上一遍还在大脑手上就又来了：一起做也只说一遍。来得有早有晚，正好赶上它在建、在交、刚说完的
    let ids: Vec<String> = (0..24).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let mut again: Vec<Desk> = (0..3).map(|_| Desk::attach(&home, model.port, &work)).collect();
    for id in &ids {
        for one in &mut again {
            one.write(request(9_000, "sessions.create", create(id, json!({ "text": "原样回答：好", "kind": "user" }))));
        }
    }
    let mut fresh = 0;
    for one in &mut again {
        for _ in &ids {
            let made = one.until("回建会话", |message| message["id"] == 9_000 && message.get("method").is_none());
            assert!(made["result"]["first"].is_boolean(), "{made}");
            fresh += usize::from(made["result"]["first"] == true);
        }
    }
    assert_eq!(fresh, ids.len());
    for id in &ids {
        let users = |desk: &mut Desk| {
            let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
            let users = got["history"].as_array().unwrap().iter().filter(|one| one["role"] == "user").count();
            (users > 0 && got["working"].is_null()).then_some(users)
        };
        let until = std::time::Instant::now() + Duration::from_secs(60);
        let users = std::iter::repeat_with(|| {
            assert!(std::time::Instant::now() < until, "没说完");
            std::thread::sleep(Duration::from_millis(20));
            users(&mut desk)
        });
        assert_eq!(users.flatten().next(), Some(1), "{id}");
    }
    // 话里贴着密钥：收进库里叫什么，和 sense 一样回
    let pasted = json!({ "text": format!("原样回答：密钥 {}", ["sk-", &"a1B2c3D4".repeat(5)].concat()), "kind": "user" });
    let made = desk.ask("sessions.create", create(&uuid::Uuid::new_v4().to_string(), pasted)).unwrap();
    assert!(made["first"] == true && made["secrets"].as_array().is_some_and(|names| names.len() == 1), "{made}");
    // 空话交不成：这段也不留；只建不说的照旧
    let (bad, bare) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
    assert!(desk.ask("sessions.create", create(&bad, json!({ "text": "" }))).is_err());
    assert!(desk.ask("sessions.get", json!({ "id": bad })).is_err());
    assert!(desk.ask("sessions.create", json!({ "id": bare, "cwd": work })).unwrap().get("first").is_none());
}

/// 每句带着编号：断开了又来一遍的不再说，大脑中途被杀、换了一个也认得；改了重发和分开是一次做的
#[test]
fn the_same_words_are_said_once() {
    let (work, home) = scratch("once");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let words = |text: &str, once: &str| json!({ "session": id, "text": text, "kind": "user", "urgency": "interject", "once": once });
    let how = |desk: &mut Desk, params: Value| desk.ask("sense", params).unwrap()["disposition"].as_str().unwrap().to_string();
    let said = |desk: &mut Desk| -> Vec<String> {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
            if got["working"].is_null() {
                let user = got["history"].as_array().unwrap().iter().filter(|one| one["role"] == "user").cloned().collect::<Vec<_>>();
                return user
                    .iter()
                    .map(|one| one["content"].as_str().unwrap().lines().find(|line| line.contains('号')).unwrap_or("").into())
                    .collect();
            }
            assert!(std::time::Instant::now() < until, "{got}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // 在做：再来、再补充一遍、再来那句补充，都只算一遍
    let slow = format!("调用工具 run_shell 参数 {}", json!({ "command": "sleep 2 # 1号" }));
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    let first = {
        let mut one = words(&slow, "one");
        one["mode"] = json!("full");
        one
    };
    assert_eq!(how(&mut desk, first.clone()), "started");
    assert_eq!(how(&mut desk, first.clone()), "repeated");
    assert_eq!(
        (how(&mut desk, words("只聊天 2号", "two")), how(&mut desk, words("只聊天 2号", "two"))),
        ("interjected".into(), "repeated".into())
    );
    assert_eq!(said(&mut desk).len(), 2);
    assert_eq!((how(&mut desk, first), how(&mut desk, words("只聊天 2号", "two"))), ("repeated".into(), "repeated".into()));
    // 没给编号的照旧：一样的话说几遍都行
    assert_eq!((desk.say(&id, "只聊天 3号")["error"].clone(), desk.say(&id, "只聊天 3号")["error"].clone()), (Value::Null, Value::Null));
    assert_eq!(said(&mut desk).len(), 4);
    // 正说着被杀：换一个大脑来，那句、补充的、排着的都认得
    assert_eq!(
        how(&mut desk, {
            let mut one = words(&slow, "four");
            one["mode"] = json!("full");
            one
        }),
        "started"
    );
    let mut later = words("只聊天 5号", "five");
    later["urgency"] = json!("queue");
    assert_eq!(how(&mut desk, later.clone()), "queued");
    std::thread::sleep(Duration::from_millis(400));
    kill_brains(&home);
    let mut desk = Desk::attach(&home, model.port, &work);
    assert_eq!(
        (how(&mut desk, words(&slow, "four")), how(&mut desk, later), how(&mut desk, words("只聊天 2号", "two"))),
        ("repeated".into(), "repeated".into(), "repeated".into())
    );
    assert_eq!(said(&mut desk).len(), 6);
    // 没成、什么也没留下的不算说过
    if !cfg!(windows) {
        // Windows 不让改正用着的目录的名字
        let away = work.with_file_name("挪走了");
        std::fs::rename(&work, &away).unwrap();
        assert!(desk.ask("sense", words("只聊天 6号", "six")).is_err());
        std::fs::rename(&away, &work).unwrap();
    }
    assert_eq!(how(&mut desk, words("只聊天 6号", "six")), "started");
    assert_eq!(said(&mut desk).len(), 7);
    // 改了重发：分开、交话一次做；又来一遍不再分
    let at = desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().len() - 2;
    let mut again = words("只聊天 7号", "seven");
    again["at"] = json!(at);
    let reply = desk.ask("sense", again.clone()).unwrap();
    assert!(reply["disposition"] == "started" && reply["branches"].as_array().unwrap().len() == 1, "{reply}");
    assert!(said(&mut desk).last().unwrap().contains("7号"));
    let reply = desk.ask("sense", again.clone()).unwrap();
    assert!(reply["disposition"] == "repeated" && reply["branches"][0]["choices"].as_array().unwrap().len() == 2, "{reply}");
    assert_eq!(said(&mut desk).len(), 7);
    // 没有那一条：不分也不说
    (again["at"], again["once"]) = (json!(999), json!("nine"));
    assert!(desk.ask("sense", again).is_err());
    assert_eq!(said(&mut desk).len(), 7);
}

/// 正开着的大脑都杀掉（断电、被系统结束）
fn kill_brains(home: &Path) {
    for entry in registry(home) {
        assert!(kill(&entry["pid"]), "{entry}");
    }
    let entries = std::fs::read_dir(home.join("instances")).unwrap().flatten().map(|entry| entry.path());
    for path in entries.filter(|path| path.extension().is_some_and(|kind| kind == "json")) {
        std::fs::remove_file(path).unwrap();
    }
}

/// 测试完了手上还有活的大脑：模型没了它会一直等，跟着假模型收掉
#[test]
fn a_test_leaves_no_brain_behind() {
    let (work, home) = scratch("behind");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].clone();
    desk.ask("sense", json!({ "session": id, "text": "慢很久", "kind": "user" })).unwrap();
    let brains = registry(&home);
    assert_eq!(brains.len(), 1);
    drop(desk);
    drop(model);
    assert!(wait_until(3, || !alive(&brains[0]["pid"])), "它还在");
}

impl Desk {
    /// 来了的、或者等它来
    fn next(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        match self.events.iter().position(&wanted) {
            Some(at) => self.events.remove(at),
            None => self.until(what, wanted),
        }
    }

    fn history(&mut self, id: &str) -> Vec<Value> {
        self.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().clone()
    }

    /// 等这段会话手上的、排着的都做完
    fn rest(&mut self, id: &str) {
        let since = Instant::now();
        loop {
            let rows = self.ask("sessions.list", json!({})).unwrap();
            let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
            if row["working"] != true && row["queue"].is_null() {
                return;
            }
            assert!(since.elapsed() < SLOW, "没做完：{row}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 这段会话里用户的话、回答（不带附上的时间）
    fn talk(&mut self, id: &str) -> Vec<String> {
        let first = |one: &Value| one["content"].as_str().unwrap_or("").split("\n\n").next().unwrap().to_string();
        self.history(id).iter().filter(|one| one["role"] != "tool" && one["content"] != "").map(first).collect()
    }
}

/// 平常测试里是都不问的
fn desk_that_asks(home: &Path, port: u16, work: &Path) -> Desk {
    Desk::attach_with(home, port, work, |command| {
        command.env_remove("EDITH_PERMISSION_MODE");
    })
}

fn done_in(id: &str) -> impl Fn(&Value) -> bool {
    move |message| message["params"]["type"] == "done" && message["params"]["session"] == id
}

/// 选了「完全」的，本机 / 内网的网页也直接打开；「自动」的还是先问
#[test]
fn full_access_opens_addresses_without_asking() {
    let (work, home) = scratch("addresses");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let text = format!(r#"调用工具 fetch_url 参数 {{"url":"http://127.0.0.1:{}/page"}}"#, model.port);
    for mode in ["full", "auto"] {
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user", "mode": mode })).unwrap();
        if mode == "auto" {
            let asked = desk.next("来问", |message| message["method"] == "approve");
            assert!(asked["params"]["summary"].as_str().unwrap().starts_with("访问本机 / 内网地址"), "{asked}");
            desk.decide(&asked, "allow");
        }
        let done = desk.next("做完", done_in(&id));
        assert!(!desk.events.iter().any(|message| message["method"] == "approve"), "{mode}");
        assert!(done["params"]["data"]["answer"].as_str().unwrap().contains("正文段落"), "{done}");
    }
}

/// 「这个会话里都行」：放开的是点的那一类、只在这段会话里；别的界面知道，看得到、收得回；大脑重启了也算
#[test]
fn what_was_allowed_for_the_session_lasts() {
    let (work, home) = scratch("allowed");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let write = |file: &str| json!({ "name": "write_file", "arguments": { "path": file, "content": "x" } });
    let shell = |command: &str| json!({ "name": "run_shell", "arguments": { "command": command } });
    let say = |id: &str, calls: &[Value]| json!({ "session": id, "text": format!("一起做 {}", json!(calls)), "kind": "user" });
    let mut desk = desk_that_asks(&home, model.port, &work);
    let mut other = desk_that_asks(&home, model.port, &work);
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let id = make(&mut desk);
    let outside = work.with_file_name("外面.txt");

    // 写项目里的、跑这条命令：各点一次「都行」，同类的不再问；外面的、别的命令、敏感的照样问
    let first = [
        write("a.txt"),
        write("b.txt"),
        shell("echo 1"),
        shell("echo 1"),
        shell("echo 2"),
        write(outside.to_str().unwrap()),
        write(".env"),
    ];
    desk.ask("sense", say(&id, &first)).unwrap();
    let mut seen = Vec::new();
    for decision in ["always", "always", "deny", "deny", "deny"] {
        let asked = desk.next("来问", asks);
        seen.push((asked["params"]["target"].as_str().unwrap().to_string(), asked["params"]["always"].as_str().unwrap().to_string()));
        desk.decide(&asked, decision);
    }
    desk.next("做完", done_in(&id));
    let end = |text: &str| text.rsplit(['/', '\\']).next().unwrap().to_string();
    let targets: Vec<String> = seen.iter().map(|one| end(&one.0)).collect();
    assert_eq!(targets, ["a.txt", "echo 1", "echo 2", "外面.txt", ".env"], "{seen:?}");
    assert!(seen[0].1.starts_with("写、改 ") && seen[0].1.ends_with(" 里的文件") && seen[1].1 == "跑命令：echo 1", "{seen:?}");
    assert!(seen[3].1.ends_with("外面.txt") && seen[4].1.ends_with(".env"), "{seen:?}");
    assert!(work.join("a.txt").exists() && work.join("b.txt").exists() && !outside.exists() && !work.join(".env").exists());

    // 别的界面也知道；看得到放开了什么
    let told = |message: &Value| message["params"]["type"] == "changed" && message["params"]["data"]["what"] == "prefs";
    assert_eq!(other.next("告诉别的界面", told)["params"]["session"], json!(id));
    let list = |desk: &mut Desk, id: &str| desk.ask("sessions.prefs", json!({ "id": id })).unwrap()["allowed"].clone();
    let all = list(&mut other, &id);
    assert_eq!(all.as_array().unwrap().iter().map(|one| one["text"].clone()).collect::<Vec<_>>(), [json!(seen[0].1), json!(seen[1].1)]);

    // 大脑没了再起来还算；别的会话不算
    kill_brains(&home);
    drop(other);
    let mut desk = desk_that_asks(&home, model.port, &work);
    std::fs::remove_file(work.join("a.txt")).unwrap();
    desk.ask("sense", say(&id, &[write("a.txt"), shell("echo 1")])).unwrap();
    let next = desk.next("没再问就做完了", |message| asks(message) || done_in(&id)(message));
    assert!(next["params"]["type"] == "done" && work.join("a.txt").exists(), "{next}");
    let another = make(&mut desk);
    assert_eq!(list(&mut desk, &another), json!([]));
    desk.ask("sense", say(&another, &[shell("echo 1")])).unwrap();
    let asked = desk.next("别的会话照样问", asks);
    desk.decide(&asked, "deny");
    desk.next("做完", done_in(&another));

    // 项目里的链接指到敏感的上：照样问
    #[cfg(unix)]
    {
        std::fs::write(work.join(".env"), "KEY=1").unwrap();
        std::os::unix::fs::symlink(work.join(".env"), work.join("笔记")).unwrap();
        desk.ask("sense", say(&id, &[write("笔记")])).unwrap();
        let asked = desk.next("顺着链接的来问", asks);
        assert!(asked["params"]["always"].as_str().unwrap().ends_with("笔记"), "{asked}");
        desk.decide(&asked, "deny");
        desk.next("做完", done_in(&id));
    }

    // 收回一条：又问了。从这里只能收回，加不进去
    let mut keep = vec![all[0].clone(), json!({ "tool": "run_shell", "target": "" })];
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": id, "allowed": keep })).unwrap()["allowed"], json!([all[0]]));
    desk.ask("sense", say(&id, &[shell("echo 1")])).unwrap();
    let asked = desk.next("收回了又问", asks);
    desk.decide(&asked, "deny");
    desk.next("做完", done_in(&id));
    keep.clear();
    desk.ask("sessions.prefs", json!({ "id": id, "allowed": keep })).unwrap();

    // 几个子智能体一起等着同一类的：点一个「都行」，都放行
    let tasks: Vec<Value> = (0..3).map(|n| json!({ "task": chore("子任务", &["echo 一样的"]), "name": format!("第{n}个") })).collect();
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {}", json!(tasks)), "kind": "user" })).unwrap();
    let asked: Vec<Value> = (0..3).map(|_| desk.next("都来问", asks)).collect();
    desk.decide(&asked[1], "always");
    desk.all_back(&id);
    assert!(desk.agents(&id).iter().all(|agent| agent["state"] == "done"), "{:?}", desk.agents(&id));
    for other in [&asked[0], &asked[2]] {
        desk.next("别的两张卡片收掉", |message| {
            message["method"] == "approve.cancel" && message["params"]["agent"] == other["params"]["agent"]
        });
    }
}

/// 已经在等点头的：改选了权限，照新的不用问的不等了、直接做；还要问的接着等，别的会话的不动
#[test]
fn what_waits_follows_the_mode() {
    let (work, home) = scratch("mode-waiting");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = desk_that_asks(&home, model.port, &work);
    std::fs::create_dir_all(work.join("旧的")).unwrap();
    std::fs::write(work.join(".env"), "KEY=1").unwrap();
    let remove = if cfg!(windows) { "Remove-Item -Recurse -Force 旧的" } else { "rm -rf 旧的" };
    let shell = |command: &str| json!([{ "name": "run_shell", "arguments": { "command": command } }]);
    let secret = json!([{ "name": "read_file", "arguments": { "path": ".env" } }]);
    let each = [("甲", shell("echo 1 > 甲.txt")), ("乙", shell(remove)), ("丙", secret)];
    let tasks: Vec<Value> = each.iter().map(|(name, todo)| json!({ "name": name, "task": format!("一起做 {todo}") })).collect();
    let asks = |message: &Value| message["method"] == "approve";
    let start = |desk: &mut Desk, text: String| {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        desk.ask("sessions.prefs", json!({ "id": id, "mode": "plan" })).unwrap();
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user", "mode": "plan" })).unwrap();
        id
    };
    let other = start(&mut desk, format!("一起做 {}", shell("echo 2 > 别的.txt")));
    let aside = desk.next("别的会话来问", asks);
    let id = start(&mut desk, format!("按活派活 {}", json!(tasks)));
    let asked: Vec<Value> = (0..3).map(|_| desk.next("都来问", asks)).collect();
    let one = |what: &str| asked.iter().find(|one| one["params"]["target"].as_str().unwrap().contains(what)).unwrap()["params"].clone();
    let (first, second, third) = (one("甲.txt"), one("旧的"), one(".env"));
    let gone = |which: &Value| {
        let which = which["agent"].clone();
        move |message: &Value| message["method"] == "approve.cancel" && message["params"]["agent"] == which
    };
    // 「自动」：删除的、敏感的还要问
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "auto" })).unwrap();
    let next = desk.next("放行的卡片收掉", |message| message["method"] == "approve.cancel");
    assert!(gone(&first)(&next), "{next}");
    // 「完全」：别的程序直接改了 friday.json、没跟大脑说的也算；敏感的照样等，deny 拦着的不放
    let set = |permissions: Value| std::fs::write(home.join("config.json"), json!({ "permissions": permissions }).to_string()).unwrap();
    set(json!({ "deny": [format!("run_shell({remove})")] }));
    let path = home.join("friday.json");
    let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    kept["settings"][id.to_lowercase()]["permissionMode"] = json!("full");
    std::fs::write(&path, kept.to_string()).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(work.join("旧的").exists());
    set(json!({}));
    let next = desk.next("放行的卡片收掉", |message| message["method"] == "approve.cancel");
    assert!(gone(&second)(&next), "{next}");
    assert!(wait_until(SLOW.as_secs(), || work.join("甲.txt").exists() && !work.join("旧的").exists()));
    std::thread::sleep(Duration::from_millis(1200));
    let rows = desk.ask("sessions.list", json!({})).unwrap();
    let row = |id: &str| rows.as_array().unwrap().iter().find(|row| row["id"] == *id).unwrap().clone();
    assert_eq!(row(&id)["asking"].as_array().unwrap().len(), 1, "{rows}");
    assert!(row(&other)["waiting"][0]["data"]["waiting"] == true && !work.join("别的.txt").exists(), "{rows}");
    let asked = asked.iter().find(|one| one["params"]["agent"] == third["agent"]).unwrap();
    desk.decide(asked, "deny");
    desk.all_back(&id);
    // 设置里加了一条不用问的，等着的也算
    set(json!({ "allow": ["run_shell(echo 2*)"] }));
    desk.next("做完", done_in(&other));
    assert!(work.join("别的.txt").exists(), "{aside}");
}

/// 用户配的钩子说一定要问的：选了「完全」也问，等着时改选了还是等
#[test]
fn what_a_hook_asks_waits_in_any_mode() {
    let (work, home) = scratch("hook-asks");
    let model = fake_model(&home.join("requests.jsonl"));
    let change = |command: &mut std::process::Command| _ = command.env_remove("EDITH_PERMISSION_MODE");
    let mut desk = Desk::attach_saying(&home, model.port, &work, change, json!({ "hooks": ["PreToolUse"] }));
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let run = r#"调用工具 run_shell 参数 {"command":"echo 1 > 问过.txt"}"#;
    desk.ask("sense", json!({ "session": id, "text": run, "kind": "user", "mode": "full" })).unwrap();
    let hook = desk.next("问钩子", |message| message["method"] == "hook");
    let reply = json!({ "permissionDecision": "ask", "permissionDecisionReason": "先看一眼" });
    desk.write(json!({ "jsonrpc": "2.0", "id": hook["id"], "result": reply }));
    let asked = desk.next("来问", |message| message["method"] == "approve");
    assert!(asked["params"]["summary"].as_str().unwrap().contains("（钩子：先看一眼）"), "{asked}");
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!work.join("问过.txt").exists());
    desk.decide(&asked, "allow");
    desk.next("做完", done_in(&id));
    assert!(work.join("问过.txt").exists());
}

/// 停在那儿等批准时大脑没了：再起来还是问同一件，做过的不重做，排着的照旧排着；答题、填密钥、等额度也一样
#[test]
fn what_waits_for_the_person_outlives_the_brain() {
    let (work, home) = scratch("outlive");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let remove = if cfg!(windows) { "del 旧的.txt" } else { "rm 旧的.txt" };
    let both = json!([
        { "name": "run_shell", "arguments": { "command": "echo 1 >> 做过.txt" } },
        { "name": "run_shell", "arguments": { "command": remove } },
        { "name": "read_file", "arguments": { "path": "做过.txt" } },
    ]);
    let say = |text: &str, urgency: &str, once: &str| json!({ "session": id, "text": text, "kind": "user", "urgency": urgency, "once": once, "mode": "auto" });
    desk.ask("sense", say(&format!("一起做 {both}"), "queue", "one")).unwrap();
    let asks = |message: &Value| message["method"] == "approve";
    let first = desk.next("来问", asks);
    assert_eq!(first["params"]["call"], "both_1", "{first}");
    desk.ask("sense", say("只聊天 后面的", "queue", "two")).unwrap();
    let before = desk.ask("sessions.get", json!({ "id": id, "live": true })).unwrap();

    // 在同一个目录里跑一句命令行的不碰它
    kill_brains(&home);
    assert!(edith(&home, model.port, &work, &["只聊天"]).status.success());
    // 没人连着时又没了一回，也还在
    for _ in 0..2 {
        desk = desk_that_asks(&home, model.port, &work);
        let again = desk.next("再来问", asks);
        assert_eq!(again["params"], first["params"]);
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
        assert_eq!((&row["waiting"][0]["data"]["call"], &row["queue"][0]["text"]), (&json!("both_1"), &json!("只聊天 后面的")), "{row}");
        let now = desk.ask("sessions.get", json!({ "id": id, "live": true })).unwrap();
        assert_eq!((&now["live"], &now["history"]), (&before["live"], &before["history"]), "界面上还是那个样子");
        assert_eq!(desk.ask("sense", say("只聊天 后面的", "queue", "two")).unwrap()["disposition"], "repeated");
        if work.join("旧的.txt").exists() && home.join("第二回").exists() {
            break;
        }
        std::fs::write(home.join("第二回"), "").unwrap();
        kill_brains(&home);
    }
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("再来问", asks);
    desk.write(json!({ "jsonrpc": "2.0", "id": again["id"], "result": { "decision": "allow" } }));
    let done = desk.next("做完", done_in(&id));
    assert_eq!((&done["params"]["turn"], &done["params"]["data"]["error"]), (&first["params"]["turn"], &Value::Null), "{done}");
    assert!(!work.join("旧的.txt").exists());
    // Windows 的 PowerShell 写出来是 UTF-16：数字节
    let wrote = std::fs::read(work.join("做过.txt")).unwrap();
    assert_eq!(wrote.iter().filter(|byte| **byte == b'1').count(), 1, "做过的又做了一遍");
    desk.rest(&id);
    let history = desk.history(&id);
    let results: Vec<&Value> = history.iter().filter(|one| one["role"] == "tool").map(|one| &one["tool_call_id"]).collect();
    assert_eq!(results, ["both_0", "both_1", "both_2"], "{history:?}");
    let steps: Vec<Value> = history.iter().flat_map(|one| one["x_edith_steps"].as_array().cloned().unwrap_or_default()).collect();
    let tools: Vec<(&Value, &Value)> =
        steps.iter().filter(|step| step["type"] == "tool").map(|step| (&step["call"], &step["ok"])).collect();
    assert_eq!(tools, [(&json!("both_0"), &json!(true)), (&json!("both_1"), &json!(true)), (&json!("both_2"), &json!(true))], "{steps:?}");
    let talk = desk.talk(&id);
    assert!(talk[2].starts_with("都做完了：") && talk[3] == "只聊天 后面的" && talk.len() == 5, "{talk:?}");
    let kept = || {
        std::fs::read_dir(home.join("projects"))
            .unwrap()
            .flatten()
            .flat_map(|project| std::fs::read_dir(project.path().join("sessions")).into_iter().flatten().flatten())
            .any(|one| one.path().extension().is_some_and(|kind| kind == "going" || kind == "ledger"))
    };
    assert!(wait_until(10, || !kept()), "做完了还留着");

    // 答题：等着时另外说的话照样算数
    let ask = r#"调用工具 ask_user 参数 {"question":"哪种样式","options":["卡片","列表"]}"#;
    let questions = |message: &Value| message["method"] == "question";
    desk.ask("sense", say(ask, "queue", "three")).unwrap();
    let question = desk.next("来问", questions);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let same = desk.next("再来问", questions);
    assert_eq!(same["params"], question["params"]);
    desk.write(json!({ "jsonrpc": "2.0", "id": same["id"], "result": { "answers": ["列表"] } }));
    assert!(desk.next("做完", done_in(&id))["params"]["data"]["answer"].as_str().unwrap().contains("哪种样式 → 列表"));

    // 要密钥
    let ask = r#"调用工具 request_secret 参数 {"name":"DEMO_KEY","reason":"发请求用"}"#;
    let secrets = |message: &Value| message["method"] == "secret";
    desk.ask("sense", say(ask, "queue", "four")).unwrap();
    desk.next("来要", secrets);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let same = desk.next("再来要", secrets);
    desk.write(json!({ "jsonrpc": "2.0", "id": same["id"], "result": { "value": "demo-value-0123456789" } }));
    assert!(desk.next("做完", done_in(&id))["params"]["data"]["answer"].as_str().unwrap().contains("已经存好"));

    // 停下了的不再问
    desk.ask("sense", say(ask, "queue", "five")).unwrap();
    desk.next("做完", done_in(&id));
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    desk.ask("sense", say(&format!("调用工具 run_shell 参数 {}", json!({ "command": remove })), "queue", "six")).unwrap();
    desk.next("来问", asks);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    desk.next("再来问", asks);
    desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    assert_eq!(desk.next("停下", done_in(&id))["params"]["data"]["stopped"], true);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    assert!(desk.ask("sessions.get", json!({ "id": id })).unwrap()["working"].is_null() && work.join("旧的.txt").exists());
}

/// 等额度的、会话里开出来的子会话、别的目录里的也一样；接着问之前就答了的不丢
#[test]
fn waiting_outlives_the_brain_everywhere() {
    let (work, home) = scratch("outlive-more");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let mut desk = desk_that_asks(&home, model.port, &work);
    let make =
        |desk: &mut Desk, dir: &Path| desk.ask("sessions.create", json!({ "cwd": dir })).unwrap()["id"].as_str().unwrap().to_string();
    let row = |desk: &mut Desk, id: &str| {
        desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone()
    };
    let remove = |name: &str| {
        std::fs::write(work.join(name), "x").unwrap();
        format!("调用工具 run_shell 参数 {}", json!({ "command": format!("{} {name}", if cfg!(windows) { "del" } else { "rm" }) }))
    };
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });

    // 会话里开的子会话在等：批准了做完，回话照样送回开它的那段
    let main = make(&mut desk, &work);
    let opens = json!({ "message": remove("a.txt"), "title": "小的" });
    desk.ask("sense", say(&main, &format!("{}调用工具 create_session 参数 {opens}", "，".repeat(40)))).unwrap();
    let small = desk.next("子会话来问", asks)["params"]["session"].as_str().unwrap().to_string();
    assert_ne!(small, main);
    desk.next("开的那一轮做完", done_in(&main));
    kill_brains(&home);
    // 刚被杀的过一会儿才放开它锁着的：等它放开，不当成别人在做的
    let going = walk(&home).into_iter().find(|path| path.ends_with(format!("{small}.going"))).unwrap();
    let going = std::fs::File::options().read(true).write(true).open(going).unwrap();
    going.lock().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        drop(going);
    });
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("子会话再来问", asks);
    assert_eq!((again["params"]["session"].as_str(), row(&mut desk, &main)["more"] == true), (Some(small.as_str()), true));
    desk.write(json!({ "jsonrpc": "2.0", "id": again["id"], "result": { "decision": "allow" } }));
    let told = |desk: &mut Desk| {
        desk.history(&main)
            .iter()
            .any(|one| one["content"].as_str().is_some_and(|text| text.starts_with("[会话「小的」（") && text.contains("回话了]")))
    };
    assert!(wait_until(30, || told(&mut desk)), "没送回去：{:?}", desk.history(&main));
    assert!(!work.join("a.txt").exists());
    desk.rest(&main);

    // 刚起来、它还没接着问，别处就替用户答了：收着
    configure_cap(&home, json!([]), "done");
    let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_LATE"] = json!("2");
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    desk.ask("sense", say(&main, &remove("b.txt"))).unwrap();
    let call = desk.next("来问", asks)["params"]["call"].clone();
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let answer = json!({ "session": main, "call": call, "decision": "allow" });
    assert_eq!(desk.ask("approvals.resolve", answer.clone()).unwrap()["resolved"], true);
    assert_eq!(desk.ask("approvals.resolve", answer).unwrap()["resolved"], false, "只算一回");
    desk.rest(&main);
    assert!(!work.join("b.txt").exists() && !desk.events.iter().any(asks));
    std::fs::remove_file(home.join("capabilities.json")).unwrap();

    // 别的目录里的在等：那边没开着，列表里也看得出来
    let shop = work.with_file_name("shop");
    std::fs::create_dir_all(&shop).unwrap();
    let mut there = desk_that_asks(&home, model.port, &shop);
    let far = make(&mut there, &shop);
    std::fs::write(shop.join("c.txt"), "x").unwrap();
    there.ask("sense", say(&far, &remove("c.txt"))).unwrap();
    there.next("来问", asks);
    drop(there);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let there = |desk: &mut Desk| desk.ask("sessions.elsewhere", json!({})).unwrap()[0]["sessions"][0].clone();
    assert_eq!((&there(&mut desk)["id"], &there(&mut desk)["asks"]), (&json!(far), &json!("approval")));

    let mut back = desk_that_asks(&home, model.port, &shop);
    let again = back.next("再来问", asks);
    back.write(json!({ "jsonrpc": "2.0", "id": again["id"], "result": { "decision": "deny" } }));
    back.rest(&far);
    assert!(shop.join("c.txt").exists() && there(&mut desk)["asks"].is_null());
}

/// 等额度时大脑没了：再起来接着等，恢复了自己做完
#[test]
fn waiting_for_quota_outlives_the_brain() {
    let (work, home) = scratch("outlive-quota");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = json!({ "id": "main", "title": "m", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "used-up", "apiKeySecret": "none" });
    std::fs::write(home.join("config.json"), json!({ "defaultEngine": "main", "engines": [engine] }).to_string()).unwrap();
    let attach = || {
        Desk::attach_with(&home, model.port, &work, |command| {
            command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
        })
    };
    let mut desk = attach();
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    desk.ask("sense", json!({ "session": id, "text": "只聊天", "kind": "user" })).unwrap();
    let waits = |message: &Value| message["params"]["data"]["quota"].is_object();
    desk.next("说在等额度", waits);
    until_paused(&home, &format!("{id}.going"));
    kill_brains(&home);
    // 上一次说的时候还早一分钟：「还有几分钟」不一样了，也是同一句
    let going = walk(&home).into_iter().find(|path| path.ends_with(format!("{id}.going"))).unwrap();
    // Windows 上刚被杀的过一会儿才放开它锁着的，这会儿读不了
    let mut text = String::new();
    assert!(wait_until(10, || std::fs::read_to_string(&going).map(|now| text = now).is_ok()));
    assert!(text.contains(" 1 小时"), "{text}");
    std::fs::write(&going, text.replace(" 1 小时", " 2 小时")).unwrap();
    // 记着等的是哪家的、等到几点（edith-friday 到点把大脑叫起来）；别的目录的列表里也看得出来
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    let rests = &last["paused"]["quota"];
    let at = rests["resumeAt"].as_str().unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|at| at > chrono::Utc::now()), "{rests}");
    assert_eq!((&rests["kind"], &rests["key"]), (&json!("usage"), &json!(format!("http://127.0.0.1:{}/v1|none", model.port))));
    let shop = work.with_file_name("shop");
    std::fs::create_dir_all(&shop).unwrap();
    let mut there = Desk::attach(&home, model.port, &shop);
    let row = there.ask("sessions.elsewhere", json!({})).unwrap()[0]["sessions"][0].clone();
    assert_eq!((&row["id"], &row["rests"], &row["asks"]), (&json!(id), &json!(at), &Value::Null));
    drop(there);
    kill_brains(&home);
    desk = attach();
    std::thread::sleep(Duration::from_millis(500));
    let got = desk.ask("sessions.get", json!({ "id": id, "live": true })).unwrap();
    let told = got["live"]["events"].as_array().unwrap().iter().filter(|event| event["data"]["quota"].is_object()).count();
    assert_eq!((got["working"].is_null(), told), (false, 1), "还在等，说过的不再说一遍：{got}");
    kill_brains(&home);
    std::fs::write(format!("{}.charged", log.display()), "").unwrap();
    desk = attach();
    desk.rest(&id);
    let talk = desk.talk(&id);
    assert!(talk.len() == 2 && talk[1].contains("我是 EDITH"), "{talk:?}");
}

/// 断网了不算没做成：用成过的服务连不上，等它，通了接着做；等的时候大脑没了也接得着；叫停就停。从没用成过的（多半地址不对）照旧报错
#[test]
fn a_lost_network_is_waited_for() {
    let (work, home) = scratch("offline");
    let log = home.join("requests.jsonl");
    let mut model = fake_model(&log);
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |desk: &mut Desk, text: &str| desk.ask("sense", json!({ "session": id, "text": text, "kind": "user" })).unwrap();
    say(&mut desk, "只聊天");
    desk.next("用成过", done_in(&id));
    model.cut();
    let offline = |message: &Value| message["params"]["data"]["quota"]["kind"] == "network";
    say(&mut desk, "只聊天");
    let told = desk.next("说没网", offline)["params"]["data"].clone();
    let text = told["text"].as_str().unwrap();
    assert!(text.contains(&format!("连不上 127.0.0.1:{}", model.port)) && text.ends_with("等连上了自己接着做"), "{text}");
    // 叫现在再试：还是没有，接着等
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    desk.next("还是没有", offline);
    until_paused(&home, &format!("{id}.going"));
    kill_brains(&home);
    let going = walk(&home).into_iter().find(|path| path.ends_with(format!("{id}.going"))).unwrap();
    let mut last = Value::Null;
    assert!(wait_until(10, || {
        let text = std::fs::read_to_string(&going).unwrap_or_default();
        last = text.lines().last().and_then(|line| serde_json::from_str(line).ok()).unwrap_or_default();
        !last.is_null()
    }));
    let rests = &last["paused"]["quota"];
    // 不用等到几点：edith-friday 一看见就把大脑叫起来
    let at = chrono::DateTime::parse_from_rfc3339(rests["resumeAt"].as_str().unwrap()).unwrap();
    assert!(rests["kind"] == "network" && at <= chrono::Utc::now(), "{rests}");
    desk = Desk::attach(&home, model.port, &work);
    let since = Instant::now();
    while desk.ask("sessions.list", json!({})).unwrap()[0]["working"] != true {
        assert!(since.elapsed() < SLOW, "起来了没接着等");
        std::thread::sleep(Duration::from_millis(50));
    }
    model.back(&log);
    desk.rest(&id);
    let talk = desk.talk(&id);
    assert!(talk.len() == 4 && talk[3].contains("我是 EDITH"), "{talk:?}");
    // 等着的时候叫停
    model.cut();
    desk.events.clear();
    say(&mut desk, "只聊天");
    desk.next("说没网", offline);
    desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    let done = desk.next("停了", done_in(&id));
    assert!(done["params"]["data"]["stopped"] == true, "{done}");
    // 没用成过的
    let _ = std::fs::remove_file(home.join("service-usage.json"));
    let mut wrong = Desk::attach_with(&home, 1, work.parent().unwrap(), |_| {});
    let other = wrong.ask("sessions.create", json!({ "cwd": work.parent() })).unwrap()["id"].as_str().unwrap().to_string();
    wrong.ask("sense", json!({ "session": other, "text": "只聊天", "kind": "user" })).unwrap();
    let said = wrong.next("照旧重试", |message| message["params"]["type"] == "notice")["params"]["data"].clone();
    assert!(said["quota"].is_null() && said["text"].as_str().unwrap().contains("第 1 次"), "{said}");
}

/// 工具要上网、偏偏这会儿没网：搜网页、看网页、连 MCP 服务都等通了再做，不算没做成；发过去了、不知道那边做了没有的不再发一遍
#[test]
fn a_tool_waits_for_the_network() {
    let (work, home) = scratch("offline-tool");
    let mut net = Net::new(&work, &home);
    let id = net.id.clone();
    net.run(json!([net.load(&["net", "limb"])]));
    let port = net.model.port;
    let page = json!({ "url": format!("http://127.0.0.1:{port}/page") });
    let steps = [
        (json!({ "name": "web_search", "arguments": { "query": "rust" } }), "没有网，搜不了网页", "Bing 的结果"),
        (json!({ "name": "fetch_url", "arguments": page }), "没有网，打不开 127.0.0.1", "正文段落"),
        (json!({ "name": "net__look", "arguments": { "text": "一" } }), "没有网，MCP 服务「net」没做成", "网上答的：一"),
        (json!({ "name": "net__post", "arguments": { "text": "二" } }), "没有网，MCP 服务「net」没做成", "网上答的：二"),
        (
            json!({ "name": "limb__echo", "arguments": { "text": format!("上网 {port}") } }),
            "没有网，MCP 服务「limb」没做成",
            "四肢回声：上网",
        ),
        (net.load(&["late"]), "没有网，连不上 MCP 服务「late」", "late__look"),
    ];
    for (step, told, got) in steps {
        net.cut_under(json!([step]));
        let said = net.offline();
        assert!(said.starts_with(told) && said.ends_with("——等连上了自己接着做"), "{said}");
        net.model.back(&net.log);
        net.desk.rest(&id);
        let result = net.results().pop().unwrap();
        assert!(result.contains(got), "{told}：{result}");
    }
    assert_eq!(net.posted(), ["二"]);
    // 收下了、没答就断了：不知道做了没有，照旧交给模型看着办，不再发一遍
    net.cut_under(json!([{ "name": "net__post", "arguments": { "text": "吞掉" } }]));
    let said = net.offline();
    assert!(said.starts_with("连不上 127.0.0.1"), "等的是模型：{said}");
    net.model.back(&net.log);
    net.desk.rest(&id);
    assert!(net.results().pop().unwrap().contains("MCP 服务「net」出错"), "{:?}", net.results());
    assert_eq!(net.posted(), ["二", "吞掉"]);
}

/// 等着的时候：叫现在再试、大脑没了、改选还答得了的模型、叫停，都照样管用
#[test]
fn a_waiting_tool_can_be_told() {
    let (work, home) = scratch("offline-tool-told");
    let mut net = Net::new(&work, &home);
    let id = net.id.clone();
    net.run(json!([net.load(&["net"])]));
    let look = |text: &str| json!([{ "name": "net__look", "arguments": { "text": text } }]);
    net.cut_under(look("一"));
    net.offline();
    assert_eq!(net.desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    net.offline();
    // 大脑没了：起来接着等，前面做完的不再做，说过的不再说
    until_paused(&home, &format!("{id}.going"));
    kill_brains(&home);
    net.desk = net.attach(net.model.port);
    let since = Instant::now();
    while net.desk.ask("sessions.list", json!({})).unwrap()[0]["working"] != true {
        assert!(since.elapsed() < SLOW, "起来了没接着等");
        std::thread::sleep(Duration::from_millis(50));
    }
    net.model.back(&net.log);
    net.desk.rest(&id);
    let results = net.results();
    assert!(results.len() == 2 && results[1].contains("网上答的：一"), "{results:?}");
    let events = net.desk.events.iter().filter(|event| event["params"]["data"]["quota"].is_object()).count();
    assert_eq!(events, 0, "说过的又说一遍");
    // 改选了还答得了的：这一步就算没做成，由它接着说
    net.cut_under(look("二"));
    net.offline();
    net.desk.ask("sessions.prefs", json!({ "id": id, "engine": "spare" })).unwrap();
    net.desk.next("用另一个做完", done_in(&id));
    assert!(net.results()[1].contains("MCP 服务「net」出错"), "{:?}", net.results());
    assert!(std::fs::read_to_string(home.join("spare.jsonl")).unwrap().contains("出错"), "没用它接着说");
    net.desk.ask("sessions.prefs", json!({ "id": id, "engine": "main" })).unwrap();
    net.model.back(&net.log);
    // 叫停
    net.desk.events.clear();
    net.cut_under(look("三"));
    net.offline();
    net.desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    assert_eq!(net.desk.next("停了", done_in(&id))["params"]["data"]["stopped"], true);
    let history = net.desk.history(&id);
    let told = history.iter().rev().find(|message| message["role"] == "tool").unwrap();
    assert!(told["content"].as_str().unwrap().starts_with("（用户停下了"), "停下的写成没做成：{told}");
}

/// 不是没有网（模型还问得到）：地址错了、搜索引擎打不开的，照旧当场说没做成
#[test]
fn a_dead_address_is_not_waited_for() {
    let (work, home) = scratch("dead-address");
    let mut net = Net::new(&work, &home);
    kill_brains(&home);
    net.desk = net.attach(1);
    let add = json!({ "name": "gone", "what": "http://127.0.0.1:1/mcp" });
    net.desk.ask("mcp.add", add).unwrap();
    net.run(json!([
        net.load(&["limb", "gone"]),
        { "name": "web_search", "arguments": { "query": "rust" } },
        { "name": "fetch_url", "arguments": { "url": "http://127.0.0.1:1/" } },
        { "name": "limb__echo", "arguments": { "text": "上网 1" } },
    ]));
    let results = net.results();
    let wanted = ["MCP 服务「gone」连不上：那边没在跑，或者端口不对", "Bing（那边没在跑", "打不开 http://127.0.0.1:1/：", "fetch failed"];
    for (result, wanted) in results.iter().zip(wanted) {
        assert!(result.contains(wanted) && !result.contains("还没发过去"), "少了 {wanted}：{result}");
    }
    assert!(!net.desk.events.iter().any(|event| event["params"]["data"]["quota"].is_object()), "{:?}", net.desk.events);
}

/// 派出去的也一样
#[test]
fn a_helpers_tool_waits_for_the_network() {
    let (work, home) = scratch("offline-tool-helper");
    let mut net = Net::new(&work, &home);
    let id = net.id.clone();
    let steps = json!([net.gate(), { "name": "web_search", "arguments": { "query": "rust" } }]);
    let tasks = json!([{ "task": format!("子任务：一起做 {steps}"), "name": "搜的" }]);
    net.desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {tasks}"), "kind": "user" })).unwrap();
    net.desk.next("派完", done_in(&id));
    net.desk.next("它动手了", |message| message["params"]["type"] == "agent.event" && message["params"]["data"]["type"] == "tool");
    net.model.cut();
    std::fs::write(work.join("go"), "").unwrap();
    net.desk
        .next("说它没网", |message| message["params"]["type"] == "agent" && message["params"]["data"]["activity"]["of"] == "network");
    net.model.back(&net.log);
    net.desk.all_back(&id);
    let agent = net.desk.agent(&id, "搜的");
    let found = agent["transcript"].as_array().unwrap().iter().filter(|piece| piece["name"] == "web_search").collect::<Vec<_>>();
    assert!(found.len() == 1 && found[0]["result"].as_str().unwrap().contains("Bing 的结果"), "{agent}");
    assert_eq!(net.desk.talk(&id).last().unwrap(), "验收通过");
}

/// 模型、搜索引擎、网页、MCP 服务（net）都在一处的「网」：一断都断。limb 是在这台上跑、自己去上网的 MCP 服务
struct Net {
    model: common::FakeModel,
    desk: Desk,
    id: String,
    log: std::path::PathBuf,
    home: std::path::PathBuf,
    work: std::path::PathBuf,
    /// 不在「网」上的另一个模型
    _spare: common::FakeModel,
}

impl Net {
    fn new(work: &Path, home: &Path) -> Net {
        let log = home.join("requests.jsonl");
        let model = fake_model(&log);
        let at = format!("http://127.0.0.1:{}/mcp", model.port);
        let limb = json!({ "command": python(), "args": ["-u", fake("limb.py")] });
        let servers = json!({ "net": { "url": at }, "late": { "url": at }, "limb": limb });
        std::fs::write(home.join("mcp.json"), json!({ "mcpServers": servers }).to_string()).unwrap();
        let spare = fake_model(&home.join("spare.jsonl"));
        let engine = |id: &str, port: u16| json!({ "id": id, "title": id, "model": id, "baseURL": format!("http://127.0.0.1:{port}/v1") });
        let engines = [engine("main", model.port), engine("spare", spare.port)];
        std::fs::write(home.join("config.json"), json!({ "defaultEngine": "main", "engines": engines }).to_string()).unwrap();
        let mut desk = Net::open(home, model.port, work, model.port);
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        Net { model, desk, id, log, home: home.into(), work: work.into(), _spare: spare }
    }

    fn open(home: &Path, model: u16, work: &Path, web: u16) -> Desk {
        Desk::attach_with(home, model, work, |command| {
            for (name, page) in [("EDITH_BING_URL", "bing"), ("EDITH_DDG_URL", "ddg"), ("EDITH_BAIDU_URL", "baidu")] {
                command.env(name, format!("http://127.0.0.1:{web}/{page}"));
            }
            command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
        })
    }

    /// web：搜索引擎在哪个端口上
    fn attach(&self, web: u16) -> Desk {
        Net::open(&self.home, self.model.port, &self.work, web)
    }

    fn load(&self, names: &[&str]) -> Value {
        json!({ "name": "load_tools", "arguments": { "names": names } })
    }

    /// 等到有 go 这个文件
    fn gate(&self) -> Value {
        let _ = std::fs::remove_file(self.work.join("go"));
        let wait =
            if cfg!(windows) { "while (!(Test-Path go)) { Start-Sleep -Milliseconds 100 }" } else { "until [ -e go ]; do sleep 0.1; done" };
        json!({ "name": "run_shell", "arguments": { "command": wait } })
    }

    fn say(&mut self, steps: &Value) {
        let text = format!("一起做 {steps}");
        self.desk.ask("sense", json!({ "session": self.id, "text": text, "kind": "user", "mode": "full" })).unwrap();
    }

    fn run(&mut self, steps: Value) {
        self.say(&steps);
        let id = self.id.clone();
        self.next("做完", done_in(&id));
    }

    /// 先跑着一条命令，这时候断网，再做这几步（要问的都点批准）
    fn cut_under(&mut self, steps: Value) {
        self.desk.events.clear();
        let mut all = vec![self.gate()];
        all.extend(steps.as_array().unwrap().iter().cloned());
        self.say(&json!(all));
        self.desk.next("跑着命令", |message| message["params"]["type"] == "tool");
        if !steps.to_string().contains("吞掉") {
            self.model.cut();
        }
        std::fs::write(self.work.join("go"), "").unwrap();
    }

    /// 等到想要的；看本机网页的要问一声，都批准
    fn next(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.desk.next(what, |message| wanted(message) || message["method"] == "approve");
            if message["method"] != "approve" {
                return message;
            }
            self.desk.decide(&message, "approve");
        }
    }

    /// 等它说没有网，回它怎么说的
    fn offline(&mut self) -> String {
        let told = self.next("说没网", |message| message["params"]["data"]["quota"]["kind"] == "network");
        told["params"]["data"]["text"].as_str().unwrap().to_string()
    }

    /// 最后一句以后各步的结果
    fn results(&mut self) -> Vec<String> {
        let id = self.id.clone();
        let history = self.desk.history(&id);
        let said = |one: &Value| one["role"] == "user" && !one["content"].as_str().is_some_and(|text| text.starts_with("（系统提示）"));
        let last = history.iter().rposition(said).unwrap();
        history[last..].iter().filter(|one| one["role"] == "tool").map(|one| one["content"].as_str().unwrap().to_string()).collect()
    }

    fn posted(&self) -> Vec<String> {
        let path = format!("{}.posted", self.log.display());
        std::fs::read_to_string(path).unwrap_or_default().lines().map(str::to_string).collect()
    }
}

/// 命令断网没做成（推送、装依赖）：网通了模型才读到，补一句断过网，它再做一次。又断了、大脑没了再起来，也只补一句；派出去的也是
#[test]
fn a_command_that_met_no_network_is_tried_again() {
    let (work, home) = scratch("command-away");
    let mut net = Net::new(&work, &home);
    let push = if cfg!(windows) {
        "if (Test-Path online) { '推上去了' } else { '没连上'; exit 128 }"
    } else {
        "if [ -e online ]; then echo 推上去了; else echo 没连上; exit 128; fi"
    };
    let push = json!([{ "name": "run_shell", "arguments": { "command": push } }]);
    let online = work.join("online");
    // 用成过一次才算数
    let id = net.id.clone();
    net.desk.ask("sense", json!({ "session": id, "text": "只聊天", "kind": "user" })).unwrap();
    net.desk.next("聊完", done_in(&id));
    let redone = |net: &mut Net| {
        let history = net.desk.history(&net.id.clone());
        let last = history.iter().rposition(|one| one["content"].as_str().is_some_and(|text| text.contains("一起做"))).unwrap();
        let note = |one: &&Value| one["role"] == "user" && one["content"].as_str().unwrap().starts_with("（系统提示）");
        let tools: Vec<&str> =
            history[last..].iter().filter(|one| one["role"] == "tool").map(|one| one["content"].as_str().unwrap()).collect();
        assert!(tools.len() == 3 && tools[1].contains("没连上") && tools[2].contains("推上去了"), "没再做一次：{tools:?}");
        assert_eq!(history[last..].iter().filter(note).count(), 1, "补的不是一句：{history:?}");
    };
    net.cut_under(push.clone());
    net.offline();
    // 叫它现在再试，还是没有
    net.desk.ask("sessions.retry", json!({ "id": id })).unwrap();
    net.offline();
    std::fs::write(&online, "").unwrap();
    net.model.back(&net.log);
    net.desk.next("做完", done_in(&id));
    redone(&mut net);
    // 等着的时候大脑没了，起来时网已经通了
    std::fs::remove_file(&online).unwrap();
    net.cut_under(push.clone());
    net.offline();
    until_paused(&home, &id);
    kill_brains(&home);
    std::fs::write(&online, "").unwrap();
    net.model.back(&net.log);
    net.desk = net.attach(net.model.port);
    net.desk.rest(&id);
    redone(&mut net);
    // 派出去的
    std::fs::remove_file(&online).unwrap();
    let top = net.desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let steps = json!([net.gate(), push[0]]);
    let tasks = json!([{ "task": format!("子任务：一起做 {steps}"), "name": "推的" }]);
    net.desk.ask("sense", json!({ "session": top, "text": format!("按活派活 {tasks}"), "kind": "user", "mode": "full" })).unwrap();
    net.desk.next("派完", done_in(&top));
    net.desk.next("它动手了", |message| message["params"]["type"] == "agent.event" && message["params"]["data"]["type"] == "tool");
    net.model.cut();
    std::fs::write(work.join("go"), "").unwrap();
    net.desk
        .next("说它没网", |message| message["params"]["type"] == "agent" && message["params"]["data"]["activity"]["of"] == "network");
    std::fs::write(&online, "").unwrap();
    net.model.back(&net.log);
    net.desk.all_back(&top);
    let agent = net.desk.agent(&top, "推的");
    let ran: Vec<&str> = agent["transcript"].as_array().unwrap().iter().filter_map(|piece| piece["result"].as_str()).collect();
    assert!(ran.len() == 3 && ran[1].contains("没连上") && ran[2].contains("推上去了"), "{ran:?}");
}

/// 服务一直说自己忙：等它缓过来接着做，大脑没了也接得着；别的都答、就这一段老是不行的，不一直等；没答过的模型照旧算没做成
#[test]
fn a_busy_service_is_waited_for() {
    let (work, home) = scratch("busy");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let state = std::path::PathBuf::from(format!("{}.busy", log.display()));
    let quick = |command: &mut std::process::Command| {
        command.env("EDITH_QUOTA_WAIT_MAX", "0.5");
    };
    let mut desk = Desk::attach_with(&home, model.port, &work, quick);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |desk: &mut Desk, text: &str| {
        desk.events.clear();
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user" })).unwrap();
    };
    let failed = |desk: &mut Desk| desk.next("做完", done_in(&id))["params"]["data"]["error"].as_str().unwrap_or("").to_string();
    // 没答过的
    std::fs::write(&state, "503").unwrap();
    say(&mut desk, "只聊天");
    assert!(failed(&mut desk).contains("HTTP 503"));
    assert_eq!(requests(&home).len(), 6);
    std::fs::remove_file(&state).unwrap();
    say(&mut desk, "只聊天");
    assert_eq!(failed(&mut desk), "");
    // 在流里说自己出错：过一会儿重发
    std::fs::write(&state, "流").unwrap();
    say(&mut desk, "只聊天");
    let told = desk.next("说一声", |message| message["params"]["type"] == "notice");
    assert!(told["params"]["data"]["text"].as_str().unwrap().contains("第 1 次"), "{told}");
    assert_eq!(failed(&mut desk), "");
    // 一直忙：等着，叫现在再试也还是忙
    std::fs::write(&state, "503").unwrap();
    let busy = |message: &Value| message["params"]["data"]["quota"]["kind"] == "busy";
    say(&mut desk, "只聊天");
    let told = desk.next("说在等", busy)["params"]["data"].clone();
    assert_eq!(told["text"], "服务繁忙（HTTP 503）——等它缓过来自己接着做");
    desk.ask("sessions.retry", json!({ "id": id })).unwrap();
    desk.next("还是忙", busy);
    let before = requests(&home).len();
    assert!(wait_until(20, || requests(&home).len() > before + 1), "没再问它");
    assert_eq!(requests(&home).last().unwrap()["messages"].as_array().unwrap().last().unwrap()["content"], "只回一个字：好");
    until_paused(&home, &format!("{id}.going"));
    kill_brains(&home);
    desk = Desk::attach_with(&home, model.port, &work, quick);
    let since = Instant::now();
    while desk.ask("sessions.list", json!({})).unwrap()[0]["working"] != true {
        assert!(since.elapsed() < SLOW, "起来了没接着等");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_file(&state).unwrap();
    desk.rest(&id);
    assert!(desk.talk(&id).last().unwrap().contains("我是 EDITH"));
    // 偏不答最短的那句：过一阵拿这一段真的试一次
    std::fs::write(&state, "503").unwrap();
    say(&mut desk, "只聊天");
    desk.next("说在等", busy);
    std::fs::write(&state, "503 偏").unwrap();
    assert_eq!(failed(&mut desk), "");
    // 最短的那句它答，这一段老是不行：试几回就算没做成
    std::fs::write(&state, "500 只").unwrap();
    let before = requests(&home).len();
    say(&mut desk, "只聊天");
    assert!(failed(&mut desk).contains("HTTP 500"));
    assert_eq!(requests(&home).len() - before, 6 + 3 * 3);
}

/// 派出去的也一样：没网了等着，界面上看得出，通了接着做完、交回
#[test]
fn a_helper_waits_for_the_network() {
    let (work, home) = scratch("offline-helper");
    let log = home.join("requests.jsonl");
    let mut model = fake_model(&log);
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let wait =
        if cfg!(windows) { "while (!(Test-Path go)) { Start-Sleep -Milliseconds 100 }" } else { "until [ -e go ]; do sleep 0.1; done" };
    let tasks = json!([{ "task": chore("子任务", &[wait]), "name": "等的" }]);
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {tasks}"), "kind": "user" })).unwrap();
    desk.next("派完", done_in(&id));
    desk.next("它动手了", |message| message["params"]["type"] == "agent.event" && message["params"]["data"]["type"] == "tool");
    model.cut();
    std::fs::write(work.join("go"), "").unwrap();
    desk.next("说它没网", |message| message["params"]["type"] == "agent" && message["params"]["data"]["activity"]["of"] == "network");
    let rows = desk.ask("sessions.list", json!({})).unwrap();
    assert_eq!((&rows[0]["resting"][0]["kind"], rows[0]["resting"].as_array().unwrap().len()), (&json!("network"), 1), "{rows}");
    model.back(&log);
    desk.all_back(&id);
    let talk = desk.talk(&id);
    assert!(
        talk.iter().any(|text| text.contains("「等的」") && text.contains("交回结果")) && talk.last().unwrap() == "验收通过",
        "{talk:?}"
    );
}

/// 答到一半断了：说了的照收，从断的地方接着写；工具断在参数中间的重新调；还没说话的重来
#[test]
fn a_torn_answer_is_continued() {
    let (work, home) = scratch("torn");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let cuts = |times: u32| std::fs::write(format!("{}.cuts", log.display()), times.to_string()).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let mut turn = |text: &str| {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        let before = requests(&home).len();
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user" })).unwrap();
        let done = desk.next("做完", done_in(&id))["params"]["data"].clone();
        (done, desk.history(&id), requests(&home).len() - before)
    };
    for text in ["断线测试", "断线测试 没标记", "断线测试 忙"] {
        cuts(1);
        let (done, history, asked) = turn(text);
        assert_eq!((&done["error"], &done["answer"], asked), (&Value::Null, &json!("前半句，后半句。"), 2), "{text}：{done}");
        assert_eq!(history.iter().filter(|one| one["role"] == "assistant").count(), 2, "{history:?}");
    }
    cuts(1);
    let (done, history, asked) = turn("断线测试 只想");
    assert_eq!((&done["error"], &done["answer"], asked), (&Value::Null, &json!("整句。"), 2), "{done}");
    assert_eq!(history.len(), 2, "{history:?}");
    // 断在工具的参数中间：没说过话，整个重来
    cuts(1);
    let (done, history, asked) = turn("断线测试 调工具");
    assert_eq!((&done["error"], asked), (&Value::Null, 3), "{done}");
    assert_eq!(std::fs::read_to_string(work.join("cut.txt")).unwrap(), "整的\n");
    assert_eq!(history.iter().filter(|one| one["tool_calls"].is_array()).count(), 1, "{history:?}");
    // 老是断：没说完，不当成做完了
    cuts(50);
    let (done, ..) = turn("断线测试 没标记");
    assert!(done["error"].as_str().is_some_and(|error| !error.is_empty()), "{done}");
    // 从来不给结束标记的（换个名字：上面那个见过标记）：头一回多问一句，认出来以后不当成断了
    drop(desk);
    kill_brains(&home);
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env("EDITH_MODEL", "plain");
    });
    let mut asked = Vec::new();
    for _ in 0..2 {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        let before = requests(&home).len();
        desk.ask("sense", json!({ "session": id, "text": "断线测试 总没标记", "kind": "user" })).unwrap();
        let done = desk.next("做完", done_in(&id));
        assert_eq!(done["params"]["data"]["error"], Value::Null, "{done}");
        asked.push(requests(&home).len() - before);
    }
    assert_eq!(asked, [2, 1]);
}

/// 叫它去做的一件事：命令一条条跑（一起做）
fn chore(what: &str, commands: &[&str]) -> String {
    let one = |command: &&str| json!({ "name": "run_shell", "arguments": { "command": command, "timeout_seconds": 600 } });
    let all: Vec<Value> = commands.iter().map(one).collect();
    format!("{what}：一起做 {}", json!(all))
}

/// 叫它往下派这几个（tasks 同 delegate_task 的）
fn dispatch(what: &str, tasks: Value) -> String {
    format!("{what}：一起做 {}", json!([{ "name": "delegate_task", "arguments": { "tasks": tasks } }]))
}

fn remove(file: &str) -> String {
    format!("{} {file}", if cfg!(windows) { "del" } else { "rm" })
}

impl Desk {
    fn agents(&mut self, id: &str) -> Vec<Value> {
        self.ask("agents.list", json!({ "session": id })).unwrap().as_array().unwrap().clone()
    }

    fn agent(&mut self, id: &str, name: &str) -> Value {
        self.agents(id).into_iter().find(|agent| agent["name"] == name).unwrap()
    }

    /// 批准、拒绝来问的那一件
    fn decide(&mut self, asked: &Value, decision: &str) {
        self.write(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "decision": decision } }));
    }

    /// 等派出去的都交回、验收完
    fn all_back(&mut self, id: &str) {
        let since = Instant::now();
        while self.ask("sessions.list", json!({})).unwrap().as_array().unwrap().iter().any(|row| row["id"] == id && row["more"] == true) {
            assert!(since.elapsed() < SLOW, "没交回：{:?}", self.agents(id));
            std::thread::sleep(Duration::from_millis(50));
        }
        self.rest(id);
    }
}

/// 等它记下停在那儿了（说在等的那一下还没记）
fn until_paused(home: &Path, which: &str) {
    let last = |text: String| text.lines().last().unwrap_or("").contains("\"paused\":{");
    // Windows 上锁着的读不了：多等一会儿
    let paused = |path: &std::path::PathBuf| std::fs::read_to_string(path).map_or(cfg!(windows), last);
    let there = |path: &std::path::PathBuf| path.to_string_lossy().contains(which);
    assert!(wait_until(30, || unfinished(home).iter().any(|path| there(path) && paused(path))), "没停下来等：{:?}", unfinished(home));
    std::thread::sleep(Duration::from_millis(if cfg!(windows) { 5000 } else { 0 }));
}

/// 还没做完的都记在这几种文件里
fn unfinished(home: &Path) -> Vec<std::path::PathBuf> {
    let kept = |path: &std::path::PathBuf| {
        path.extension().is_some_and(|kind| kind == "going" || kind == "ledger") || path.parent().is_some_and(|dir| dir.ends_with("going"))
    };
    walk(home).into_iter().filter(kept).collect()
}

/// 派出去的子智能体停在那儿等批准时大脑没了：再起来还是问同一件，做过的不重做，补给它的话还在，做完照样交回；打回的也一样
#[test]
fn a_helper_that_waits_outlives_the_brain() {
    let (work, home) = scratch("outlive-helper");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let tasks = json!([{ "task": chore("子任务", &["echo 1 >> 做过.txt", &remove("旧的.txt"), "echo 好了"]), "name": "清理的" }]);
    desk.ask("sense", say(&id, &format!("按活派活 {tasks}"))).unwrap();
    let first = desk.next("子智能体来问", asks);
    let helper = first["params"]["agent"].as_str().unwrap().to_string();
    assert_eq!(first["params"]["call"], "both_1", "{first}");
    desk.next("派完", done_in(&id));
    desk.ask("agents.send", json!({ "id": helper, "text": "顺便看看乙" })).unwrap();
    let before = desk.agent(&id, "清理的");

    kill_brains(&home);
    // 那边没开着：别处的列表里也看得出来它在等
    let shop = work.with_file_name("shop");
    std::fs::create_dir_all(&shop).unwrap();
    let mut there = desk_that_asks(&home, model.port, &shop);
    let row = there.ask("sessions.elsewhere", json!({})).unwrap()[0]["sessions"][0].clone();
    assert_eq!((&row["id"], &row["asks"]), (&json!(id), &json!("approval")), "{row}");
    // 在同一个目录里跑一句命令行的不碰它；没人答又没了一回，也还在
    assert!(edith(&home, model.port, &work, &["只聊天"]).status.success());
    for round in 0..2 {
        desk = desk_that_asks(&home, model.port, &work);
        let again = desk.next("再来问", asks);
        assert_eq!(again["params"], first["params"]);
        let now = desk.agent(&id, "清理的");
        let same = |key: &str| assert_eq!(now[key], before[key], "{key}");
        ["id", "task", "call", "state", "started", "steps", "activity", "transcript", "inbox"].into_iter().for_each(same);
        assert_eq!(now["inbox"][0]["text"], "顺便看看乙", "{now}");
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
        assert_eq!((&row["working"], &row["more"], &row["team"]), (&json!(false), &json!(true), &json!(1)), "{row}");
        assert_eq!((&row["asking"][0]["data"]["agent"], &row["asking"][0]["data"]["call"]), (&json!(helper), &json!("both_1")), "{row}");
        if round == 0 {
            kill_brains(&home);
        } else {
            desk.decide(&again, "allow");
        }
    }
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(!work.join("旧的.txt").exists());
    let wrote = |file: &str| std::fs::read(work.join(file)).unwrap().iter().filter(|byte| **byte == b'1').count();
    assert_eq!(wrote("做过.txt"), 1, "做过的又做了一遍");
    let now = desk.agent(&id, "清理的");
    let calls = |agent: &Value| -> Vec<(Value, Value)> {
        let pieces = agent["transcript"].as_array().unwrap().iter().filter(|piece| piece["type"] == "tool");
        pieces.map(|piece| (piece["call"].clone(), piece["status"].clone())).collect()
    };
    let good = |call: &str| (json!(call), json!("succeeded"));
    assert_eq!((now["state"].as_str(), calls(&now)), (Some("done"), vec![good("both_0"), good("both_1"), good("both_2")]), "{now}");
    let talk = desk.talk(&id);
    assert!(
        talk.iter().any(|text| text.contains("「清理的」") && text.contains("交回结果")) && talk.last().unwrap() == "验收通过",
        "{talk:?}"
    );
    let sent = requests(&home);
    let helper_saw = |sent: &[Value]| {
        let of = |request: &&Value| request["messages"][0]["content"].as_str().is_some_and(|text| text.contains("临时子 Agent「清理的」"));
        sent.iter().rfind(of).unwrap()["messages"].to_string()
    };
    assert!(helper_saw(&sent).contains("顺便看看乙") && helper_saw(&sent).matches("both_1").count() == 2, "{}", helper_saw(&sent));
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 打回的停下来等：接在它原来的对话后面
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let back = json!({ "id": &helper[..8], "feedback": chore("还有", &["echo 1 >> 又做.txt", &remove("旧的.txt")]) });
    desk.ask("sense", say(&id, &format!("调用工具 rework_agent 参数 {back}"))).unwrap();
    let first = desk.next("打回的来问", asks);
    assert_eq!(first["params"]["agent"], json!(helper), "{first}");
    desk.next("打回那一轮做完", done_in(&id));
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("打回的再来问", asks);
    assert_eq!(again["params"], first["params"]);
    desk.decide(&again, "deny");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(work.join("旧的.txt").exists() && wrote("又做.txt") == 1);
    let saw = helper_saw(&requests(&home));
    assert!(saw.contains("上级验收没通过") && saw.contains("echo 好了") && saw.contains("用户没批准"), "{saw}");
    assert_eq!(calls(&desk.agent(&id, "清理的")).len(), 5);

    // 停下了的不再问
    desk.ask("sense", say(&id, &format!("按活派活 {tasks}"))).unwrap();
    desk.next("又来问", asks);
    desk.next("派完", done_in(&id));
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let asked = desk.next("再来问", asks);
    desk.ask("agents.stop", json!({ "id": asked["params"]["agent"] })).unwrap();
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(work.join("旧的.txt").exists());
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let row = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    assert!(row["working"].is_null() && !desk.events.iter().any(asks), "{row}");
}

/// 助手那段（藏着的，owner 是「#…」）派出去的停着，一样接着等；它自己断了的那一轮、排着的归它的主人管，大脑不接着做。
/// 交回时说得出是哪一轮派的
#[test]
fn what_the_assistant_sent_out_outlives_the_brain() {
    let (work, home) = scratch("outlive-assistant");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let mut desk = desk_that_asks(&home, model.port, &work);
    desk.ask("modes.default", json!({ "autoContinue": true })).unwrap();
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e81";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work, "instructions": "你是测试助手。", "owner": "#assistant" })).unwrap();
    let say = |text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto", "urgency": "queue" });
    let started = |message: &Value| message["params"]["type"] == "turn.started" && message["params"]["session"] == id;
    let sent = |desk: &mut Desk, task: String, name: &str| {
        let tasks = json!([{ "task": task, "name": name }]);
        desk.ask("sense", say(&format!("按活派活 {tasks}"))).unwrap()["turn"].clone()
    };
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let turn = sent(&mut desk, chore("子任务", &[&remove("旧的.txt"), "echo 好了"]), "清理的");
    let first = desk.next("子智能体来问", asks);
    desk.next("派完", done_in(id));
    // 它自己又在回一句，后面还排着一句：说得紧挨着，正好赶上那一轮刚开始记
    desk.events.clear();
    desk.ask("sense", say("慢很久")).unwrap();
    desk.next("又开始一轮", started);
    desk.ask("sense", say("只聊天：排着的")).unwrap();
    kill_brains(&home);

    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("再来问", asks);
    assert_eq!(again["params"], first["params"]);
    let rows = desk.ask("sessions.list", json!({})).unwrap();
    let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
    assert_eq!((&row["working"], &row["team"], &row["queue"]), (&json!(false), &json!(1), &Value::Null), "{row}");
    assert_eq!(row["asking"][0]["data"]["call"], first["params"]["call"], "{row}");
    let talk = desk.talk(id);
    assert!(["慢很久", "只聊天：排着的"].iter().all(|said| talk.iter().any(|text| text.contains(said))), "{talk:?}");
    desk.decide(&again, "allow");
    let back = desk.next("验收", started);
    let origin = &back["params"]["data"]["origin"];
    assert_eq!((&origin["kind"], &origin["turns"]), (&json!("agent"), &json!([turn])), "{back}");
    desk.next("验收完", done_in(id));
    assert!(!work.join("旧的.txt").exists());

    // 做到一半断了的：不接，记进历史，补给它的话（看过的、还没看的）也写上
    sent(&mut desk, chore("子任务", &["sleep 3"]), "半路的");
    desk.next("派完", done_in(id));
    for (step, said) in [(1, chore("先看看甲", &["sleep 30"])), (2, "再看看乙".into())] {
        assert!(wait_until(30, || desk.agent(id, "半路的")["steps"] == step));
        let half = desk.agent(id, "半路的");
        assert_eq!(half["inbox"], json!([]), "前一句还没看：{half}");
        desk.ask("agents.send", json!({ "id": half["id"], "text": said })).unwrap();
    }
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let rows = desk.ask("sessions.list", json!({})).unwrap();
    let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
    assert_eq!((&row["working"], &row["team"]), (&json!(false), &Value::Null), "{row}");
    let last = desk.talk(id).pop().unwrap();
    assert!(last.starts_with("[EDITH 中途退出过，派出去的没做完]") && last.contains("「半路的」没做完"), "{last}");
    assert!(last.contains("中途补给它的话：「先看看甲") && last.contains("」「再看看乙」\n"), "{last}");
    assert!(!desk.events.iter().any(started));
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 一起派的、工作流里的：有停着的就整批接回来，做完了的、断在半路的先记着，等它做完一起交；没轮到的步骤照样往下做
#[test]
fn a_whole_team_outlives_the_brain() {
    let (work, home) = scratch("outlive-team");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let states = |desk: &mut Desk, id: &str| -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap().to_string();
        let mut all: Vec<_> = desk.agents(id).iter().map(|agent| (text(&agent["name"]), text(&agent["state"]))).collect();
        all.sort();
        all
    };
    // 做完的做完、在等的在等、在做的在做：正是要杀的时候
    let settle = |desk: &mut Desk, id: &str, wanted: &[(&str, &str)]| {
        let since = Instant::now();
        while states(desk, id) != wanted.iter().map(|(name, state)| (name.to_string(), state.to_string())).collect::<Vec<_>>() {
            assert!(since.elapsed() < SLOW, "{:?}", states(desk, id));
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let slow = if cfg!(windows) { "Start-Sleep 300" } else { "sleep 300" };
    let mut desk = desk_that_asks(&home, model.port, &work);

    // 并联派的三个
    let id = make(&mut desk);
    std::fs::write(work.join("a.txt"), "x").unwrap();
    let tasks = json!([
        { "task": "子任务：写一份", "name": "甲" },
        { "task": chore("子任务", &[&remove("a.txt")]), "name": "乙" },
        { "task": chore("子任务", &[slow]), "name": "丙" },
    ]);
    desk.ask("sense", say(&id, &format!("按活派活 {tasks}"))).unwrap();
    let first = desk.next("乙来问", asks);
    desk.next("派完", done_in(&id));
    settle(&mut desk, &id, &[("丙", "running"), ("乙", "running"), ("甲", "done")]);
    kill_brains(&home);
    // 刚起来、它还没接着问，别处就替用户答了：收着
    configure_cap(&home, json!([]), "done");
    let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_LATE"] = json!("2");
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    desk = desk_that_asks(&home, model.port, &work);
    assert_eq!(states(&mut desk, &id), [("丙".into(), "failed".into()), ("乙".into(), "running".into()), ("甲".into(), "done".into())]);
    let answer = json!({ "session": id, "call": first["params"]["call"], "agent": first["params"]["agent"], "decision": "allow" });
    assert_eq!(desk.ask("approvals.resolve", answer).unwrap()["resolved"], true);
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(!work.join("a.txt").exists() && !desk.events.iter().any(asks));
    std::fs::remove_file(home.join("capabilities.json")).unwrap();
    let told = |desk: &mut Desk, id: &str, what: &str| -> Vec<String> {
        let all = desk.history(id);
        all.iter()
            .filter_map(|one| one["content"].as_str().filter(|text| one["role"] == "user" && text.contains(what)))
            .map(str::to_string)
            .collect()
    };
    let all = told(&mut desk, &id, "交回结果");
    assert!(all.len() == 1 && all[0].contains("「甲」") && all[0].contains("「乙」") && all[0].contains("「丙」"), "{all:?}");
    assert!(all[0].matches("交回结果").count() == 2 && all[0].contains("中途退出了"), "{all:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 工作流：看完了、清理在等、等清理的还没开始；旁边一步断在半路，等它的不做了
    let id = make(&mut desk);
    std::fs::write(work.join("b.txt"), "x").unwrap();
    let steps = json!([
        { "id": "look", "task": "第一步：看一遍", "check": "写清看到了什么" },
        { "id": "clear", "task": chore("清理", &[&remove("b.txt")]), "check": "没了", "after": ["look"] },
        { "id": "tell", "task": "第二步：说一声", "check": "说了", "after": ["clear"] },
        { "id": "side", "task": chore("旁边的", &[slow]), "check": "好了" },
        { "id": "after-side", "task": "第二步：接着旁边的", "check": "好了", "after": ["side"] },
    ]);
    desk.ask("sense", say(&id, &format!("按步做 {steps}"))).unwrap();
    let first = desk.next("清理的来问", asks);
    desk.next("派完", done_in(&id));
    settle(&mut desk, &id, &[("after-side", "waiting"), ("clear", "running"), ("look", "done"), ("side", "running"), ("tell", "waiting")]);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("清理的再来问", asks);
    assert_eq!(again["params"], first["params"]);
    settle(&mut desk, &id, &[("after-side", "stopped"), ("clear", "running"), ("look", "done"), ("side", "failed"), ("tell", "waiting")]);
    desk.decide(&again, "allow");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(!work.join("b.txt").exists());
    settle(&mut desk, &id, &[("after-side", "stopped"), ("clear", "done"), ("look", "done"), ("side", "failed"), ("tell", "done")]);
    let all = told(&mut desk, &id, "等你验收");
    assert!(all.len() == 1 && all[0].contains("中途退出了") && all[0].contains("第一步做完"), "{all:?}");
    let sent = requests(&home);
    let last =
        sent.iter().rfind(|request| request["messages"][0]["content"].as_str().is_some_and(|text| text.contains("临时子 Agent「tell」")));
    let last = last.unwrap()["messages"].to_string();
    assert!(last.contains("前面步骤交来的结果") && last.contains("按步做"), "前面的结果、用户的原话都还在：{last}");
    // 上一个大脑里做完的也能打回：带着它的任务、它交的
    let look = desk.agent(&id, "look")["id"].as_str().unwrap()[..8].to_string();
    let back = json!({ "id": look, "feedback": "再改改" });
    desk.ask("sense", say(&id, &format!("调用工具 rework_agent 参数 {back}"))).unwrap();
    desk.next("打回那一轮做完", done_in(&id));
    desk.all_back(&id);
    let sent = requests(&home);
    let last =
        sent.iter().rfind(|request| request["messages"][0]["content"].as_str().is_some_and(|text| text.contains("临时子 Agent「look」")));
    let last = last.unwrap()["messages"].to_string();
    assert!(last.contains("第一步：看一遍") && last.contains("第一步做完") && last.contains("再改改"), "{last}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 没有停着的：和以前一样，告诉它没做完
    let id = make(&mut desk);
    desk.ask("sense", say(&id, &format!("按活派活 {}", json!([{ "task": chore("子任务", &[slow]), "name": "慢的" }])))).unwrap();
    desk.next("派完", done_in(&id));
    settle(&mut desk, &id, &[("慢的", "running")]);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let all = told(&mut desk, &id, "没做完");
    assert!(all.len() == 1 && all[0].contains("「慢的」"), "{all:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 子智能体自己又派出去的停在那儿等批准时大脑没了：上面那个连同下面的一起接回来，同一件接着问，等到了一层层做完、交回；
/// 不重新派，做完了的不重做，断在半路的告诉上面那个。下面一个停着的都没有，上面那个也算断了
#[test]
fn helpers_of_a_helper_outlive_the_brain() {
    let (work, home) = scratch("outlive-below");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let slow = if cfg!(windows) { "Start-Sleep 300" } else { "sleep 300" };
    let states = |desk: &mut Desk, id: &str| -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap().to_string();
        let mut all: Vec<_> = desk.agents(id).iter().map(|agent| (text(&agent["name"]), text(&agent["state"]))).collect();
        all.sort();
        all
    };
    let settle = |desk: &mut Desk, id: &str, wanted: &[(&str, &str)]| {
        let since = Instant::now();
        while states(desk, id) != wanted.iter().map(|(name, state)| (name.to_string(), state.to_string())).collect::<Vec<_>>() {
            assert!(since.elapsed() < SLOW, "{:?}", states(desk, id));
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let wrote = |file: &str| std::fs::read(work.join(file)).unwrap_or_default().iter().filter(|byte| **byte == b'1').count();
    let row = |desk: &mut Desk, id: &str| {
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone()
    };
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    // 带头的：先做一件，派三个（一个做完、一个等批准、一个还在做），回来再做一件
    let run = |command: &str| json!({ "name": "run_shell", "arguments": { "command": command } });
    let below = json!([
        { "task": chore("孙任务", &["echo 1 >> 甲.txt"]), "name": "孙甲" },
        { "task": chore("孙任务", &["echo 1 >> 乙.txt", &remove("旧的.txt"), "echo 好了"]), "name": "孙乙" },
        { "task": chore("孙任务", &[slow]), "name": "孙丙" },
    ]);
    let steps = json!([run("echo 1 >> 先.txt"), { "name": "delegate_task", "arguments": { "tasks": below } }, run("echo 1 >> 后.txt")]);
    let tasks = json!([{ "task": format!("带头：一起做 {steps}"), "name": "带头的" }]);
    desk.ask("sense", say(&id, &format!("按活派活 {tasks}"))).unwrap();
    let first = desk.next("孙乙来问", asks);
    desk.next("派完", done_in(&id));
    settle(&mut desk, &id, &[("孙丙", "running"), ("孙乙", "running"), ("孙甲", "done"), ("带头的", "running")]);
    let before = [desk.agent(&id, "带头的"), desk.agent(&id, "孙乙")];
    assert_eq!((&first["params"]["agent"], &before[1]["parent"]), (&before[1]["id"], &before[0]["id"]), "{first}");
    desk.ask("agents.send", json!({ "id": before[0]["id"], "text": "顺便看看丁" })).unwrap();
    // 没人答又没了一回，也还在
    for round in 0..2 {
        kill_brains(&home);
        desk = desk_that_asks(&home, model.port, &work);
        let again = desk.next("孙乙再来问", asks);
        assert_eq!(again["params"], first["params"]);
        settle(&mut desk, &id, &[("孙丙", "failed"), ("孙乙", "running"), ("孙甲", "done"), ("带头的", "running")]);
        for was in &before {
            let now = desk.agent(&id, was["name"].as_str().unwrap());
            for key in ["id", "task", "parent", "depth", "call", "slot", "started", "steps", "activity", "transcript"] {
                assert_eq!(now[key], was[key], "{key}");
            }
        }
        let row = row(&mut desk, &id);
        assert_eq!((&row["team"], &row["asking"][0]["data"]["agent"]), (&json!(1), &before[1]["id"]), "{row}");
        if round == 1 {
            desk.decide(&again, "allow");
        }
    }
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    settle(&mut desk, &id, &[("孙丙", "failed"), ("孙乙", "done"), ("孙甲", "done"), ("带头的", "done")]);
    assert!(!work.join("旧的.txt").exists());
    assert_eq!(["先.txt", "甲.txt", "乙.txt", "后.txt"].map(wrote), [1; 4], "做过的又做了一遍");
    let sent = requests(&home);
    let saw = |name: &str| {
        let of = |request: &&Value| {
            request["messages"][0]["content"].as_str().is_some_and(|text| text.contains(&format!("临时子 Agent「{name}」")))
        };
        sent.iter().rfind(of).unwrap()["messages"].to_string()
    };
    let lead = saw("带头的");
    assert!(["孙甲", "孙乙"].iter().all(|name| lead.contains(&format!("子 Agent「{name}」交回结果"))), "{lead}");
    assert!(lead.contains("「孙丙」没做成") && lead.contains("中途退出了") && lead.contains("顺便看看丁"), "{lead}");
    assert!(desk.talk(&id).iter().any(|text| text.contains("「带头的」") && text.contains("交回结果")), "{:?}", desk.talk(&id));
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 下面没有停着的：带头的也算断了，告诉主智能体
    let tasks = json!([{ "task": dispatch("带头", json!([{ "task": chore("孙任务", &[slow]), "name": "孙丁" }])), "name": "又带头的" }]);
    desk.ask("sense", say(&id, &format!("按活派活 {tasks}"))).unwrap();
    desk.next("派完", done_in(&id));
    let since = Instant::now();
    while !desk.agents(&id).iter().any(|agent| agent["name"] == "孙丁" && agent["state"] == "running") {
        assert!(since.elapsed() < SLOW, "{:?}", states(&mut desk, &id));
        std::thread::sleep(Duration::from_millis(50));
    }
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let told = |text: &String| text.contains("派出去的没做完") && text.contains("「又带头的」没做完");
    assert!(desk.talk(&id).iter().any(told), "{:?}", desk.talk(&id));
    assert_eq!(["又带头的", "孙丁"].map(|name| desk.agent(&id, name)["state"].clone()), ["failed", "failed"]);
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 要了整份、还没收到时正好有一个做完、做了一步：照收到的先后记着，最后和真的一样（以前「做完了」先到、旧的那份后到，界面就一直写着在跑）
#[test]
fn the_whole_list_never_lags_behind_what_was_told() {
    let (work, home) = scratch("steady-list");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let tasks: Vec<Value> =
        (0..8).map(|n| json!({ "task": chore("子任务", &["echo 1", "echo 2", "echo 3"]), "name": format!("第{n}个") })).collect();
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {}", json!(tasks)), "kind": "user", "mode": "auto" })).unwrap();
    let over = |desk: &Desk| {
        let states = |state: &'static str| {
            let over = move |message: &&Value| message["params"]["type"] == "agent" && message["params"]["data"]["state"] == state;
            desk.events
                .iter()
                .filter(over)
                .map(|message| message["params"]["data"]["id"].to_string())
                .collect::<std::collections::HashSet<_>>()
        };
        states("done").len() == 8
    };
    const WHOLE: i64 = 1_000_000;
    let since = Instant::now();
    for n in WHOLE.. {
        desk.write(request(n, "agents.list", json!({ "session": id })));
        std::thread::sleep(Duration::from_micros(300));
        desk.events.extend(desk.messages.try_iter());
        if over(&desk) {
            break;
        }
        assert!(since.elapsed() < SLOW, "没做完");
    }
    let calls = |agent: &Value| agent["transcript"].as_array().unwrap().iter().filter(|piece| piece["type"] == "tool").count();
    let whole = |all: &Value| -> std::collections::BTreeMap<String, (String, usize)> {
        let one = |agent: &Value| (agent["id"].to_string(), (agent["state"].to_string(), calls(agent)));
        all.as_array().unwrap().iter().map(one).collect()
    };
    let truth = whole(&desk.ask("agents.list", json!({ "session": id })).unwrap());
    let mut kept = std::collections::BTreeMap::<String, (String, usize)>::new();
    for message in &desk.events {
        let data = &message["params"]["data"];
        match message["params"]["type"].as_str() {
            _ if message["id"].as_i64().is_some_and(|id| id >= WHOLE) => {
                let all = whole(&message["result"]);
                // 先改再说的：整份可以早一点知道，不能比说过的还旧
                let older = |(id, had): &(&String, &(String, usize))| {
                    all.get(*id).is_none_or(|now| now.1 < had.1 || had.0 == "\"done\"" && now.0 != had.0)
                };
                assert_eq!(kept.iter().find(older), None, "{all:?}");
                kept = all;
            }
            Some("agent") => kept.entry(data["id"].to_string()).or_insert((String::new(), 0)).0 = data["state"].to_string(),
            Some("agent.event") if data["type"] == "tool" => kept.get_mut(&data["agent"].to_string()).unwrap().1 += 1,
            _ => {}
        }
    }
    assert_eq!(kept, truth);
    assert!(truth.values().all(|one| *one == ("\"done\"".into(), 3)), "{truth:?}");
}

/// 会话列表也是：抄好了还没发出去，正好一轮做完、派出去的都了结了，后到的那份不能把已经说过的盖掉
#[test]
fn the_list_of_sessions_never_lags_behind_what_was_told() {
    let (work, home) = scratch("steady-sessions");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    // 段数多，抄一份要一会儿
    let ids: Vec<String> =
        (0..200).map(|_| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string()).collect();
    let id = ids[0].clone();
    let slow: Vec<Value> = (0..4).map(|n| json!({ "task": "子任务：慢慢做完", "name": format!("第{n}个") })).collect();
    // 派出去的停掉：不会再开一轮，只说一声到此为止
    let rounds: Vec<String> = (0..40).map(|n| if n % 10 == 9 { format!("按活派活 {}", json!(slow)) } else { "只聊天".into() }).collect();
    let mut n = 1_000_000;
    let (mut ended, mut late, mut lists) = (std::collections::HashSet::new(), Vec::new(), 0);
    desk.write(request(n, "sessions.list", json!({})));
    for text in &rounds {
        desk.next += 1;
        desk.write(request(desk.next, "sense", json!({ "session": id, "text": text, "kind": "user", "mode": "auto" })));
        // 这一轮说过开始了、说过到此为止了；列表里没有它
        let (mut begun, mut over, mut missing, since) = (false, false, false, Instant::now());
        // 说完了的再看一份：还没发出去的那份在后面
        let mut last = n;
        while !over || n < last + 2 {
            assert!(since.elapsed() < SLOW, "没做完：{text}");
            let Ok(message) = desk.messages.recv_timeout(Duration::from_secs(30)) else { continue };
            if message["id"] == n {
                lists += 1;
                let row = message["result"].as_array().unwrap().iter().find(|row| row["id"] == id.as_str()).unwrap().clone();
                let turn = row["turn"]["id"].as_str().unwrap_or("").to_string();
                if ended.contains(&turn) {
                    late.push(format!("{turn} 说过做完了，还写着在干"));
                }
                if over && (row["more"] == true || row["team"].is_number()) {
                    late.push(format!("说过到此为止了，还写着 {} 个在外面", row["team"]));
                }
                missing = turn.is_empty();
                n += 1;
                desk.write(request(n, "sessions.list", json!({})));
                continue;
            }
            let (params, data) = (&message["params"], &message["params"]["data"]);
            let turn = params["turn"].as_str().unwrap_or("").to_string();
            match params["type"].as_str() {
                Some("turn.started") => (begun, missing) = (true, false),
                // 说过开始了，列表里没有，后面它又还在写
                Some("text" | "tool" | "result") if begun && missing => late.push(format!("{turn} 在干，写着没有")),
                Some("done") => {
                    ended.insert(turn);
                    over = data["more"] != true;
                    if !over {
                        desk.next += 1;
                        desk.write(request(desk.next, "sessions.stop", json!({ "id": id })));
                    }
                }
                Some("rest") => over = true,
                _ => {}
            }
            if !over {
                last = n;
            }
        }
    }
    assert!(lists > 80, "只要到 {lists} 份");
    assert!(late.is_empty(), "{lists} 份里有 {} 份旧的：{:?}", late.len(), &late[..late.len().min(5)]);
}

/// 客人（权限收窄了的能力）的会话也一样：它自己停着等批的那一轮、排着的、派出去的，大脑没了再起来都接着；
/// 权限照现在配置的，收窄了就用收窄的，去掉了就不接
#[test]
fn what_a_guest_asked_for_outlives_the_brain() {
    let (work, home) = scratch("outlive-guest");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let hand = |script: Value, tools: Value| {
        configure_cap(&home, script, "done");
        let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
        config["capabilities"][0]["permissions"] = json!({ "sessions": "read", "tools": tools });
        std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    };
    let wide = json!(["delegate_task", "run_shell"]);
    let answers = || -> Vec<String> {
        let messages = received(&home);
        events(&messages, "done").iter().map(|done| done["data"]["answer"].as_str().unwrap_or("").to_string()).collect()
    };
    let shell = |command: String| format!("一起做 {}", json!([{ "name": "run_shell", "arguments": { "command": command } }]));
    let there = |file: &str| work.join(file).exists();
    // 它是大脑一起来就说的，窗口连上之前就可能派完了：看列表，不等那一声
    let row = |desk: &mut Desk, id: &str| -> Value {
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        rows.as_array().unwrap().iter().find(|row| row["id"] == id).cloned().unwrap_or_default()
    };
    let paused = |asked: &Value| {
        let (session, agent) = (&asked["params"]["session"], &asked["params"]["agent"]);
        until_paused(&home, &agent.as_str().map_or_else(|| format!("{}.going", session.as_str().unwrap()), str::to_string));
    };
    // 客人的只能在问的那张卡片上批，别处替不了（助手按设置自己批的也不行）
    let elsewhere = |desk: &mut Desk, asked: &Value| {
        let mut params = asked["params"].clone();
        params["decision"] = json!("allow");
        desk.ask("approvals.resolve", params).unwrap()["resolved"].clone()
    };
    for file in ["甲.txt", "乙.txt", "丙.txt", "丁.txt"] {
        std::fs::write(work.join(file), "x").unwrap();
    }

    // 它自己的一轮停着等批，后面排着一句
    hand(json!([{ "send": sense(&shell(remove("甲.txt")), "queue") }, { "send": sense("原样回答：第二句", "queue") }]), wide.clone());
    let mut desk = desk_that_asks(&home, model.port, &work);
    let first = desk.next("客人的来问", asks);
    let id = first["params"]["session"].as_str().unwrap().to_string();
    assert!(wait_until(20, || row(&mut desk, &id)["queue"][0]["text"] == "原样回答：第二句"));
    paused(&first);
    kill_brains(&home);
    hand(json!([]), wide.clone());
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("客人的再来问", asks);
    assert_eq!(again["params"], first["params"]);
    assert_eq!(elsewhere(&mut desk, &again), false);
    // 会话上选的权限不管客人的
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(there("甲.txt"));
    desk.decide(&again, "allow");
    assert!(wait_until(30, || answers().iter().any(|answer| answer.starts_with("第二句"))), "{:?}", answers());
    assert!(!there("甲.txt"));

    // 派出去的停着等批
    let task = json!([{ "task": chore("客人派的", &[&remove("乙.txt")]), "name": "客人派的", "deadline_seconds": 2 }]);
    kill_brains(&home);
    hand(json!([{ "send": sense(&format!("按活派活 {task}"), "queue") }]), wide.clone());
    desk = desk_that_asks(&home, model.port, &work);
    let first = desk.next("派出去的来问", asks);
    assert_eq!(first["params"]["session"], id);
    assert!(wait_until(20, || row(&mut desk, &id)["working"] == false));
    paused(&first);
    kill_brains(&home);
    hand(json!([]), wide.clone());
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("派出去的再来问", asks);
    assert_eq!(again["params"], first["params"]);
    assert_eq!(elsewhere(&mut desk, &again), false);
    // 等人批的时候时限不走
    std::thread::sleep(Duration::from_secs(3));
    desk.decide(&again, "allow");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(!there("乙.txt"));
    assert_eq!(desk.agent(&id, "客人派的")["state"], "done");
    assert!(!std::fs::read_to_string(home.join("requests.jsonl")).unwrap().contains("时间到了：先停下手上的"));

    // 重启之前配置收窄了：接着做，但是用不了了。它自己的、派出去的都是
    let task = json!([{ "task": chore("又派的", &[&remove("丙.txt")]), "name": "又派的" }]);
    for text in [shell(remove("丙.txt")), format!("按活派活 {task}")] {
        kill_brains(&home);
        hand(json!([{ "send": sense(&text, "queue") }]), wide.clone());
        desk = desk_that_asks(&home, model.port, &work);
        let asked = desk.next("客人的来问", asks);
        if !asked["params"]["agent"].is_null() {
            assert!(wait_until(20, || row(&mut desk, &id)["working"] == false));
        }
        paused(&asked);
        kill_brains(&home);
        hand(json!([]), json!("read"));
        desk = desk_that_asks(&home, model.port, &work);
        // 不用等人，窗口连上之前就可能做完了
        let said = |desk: &mut Desk| match asked["params"]["agent"].is_null() {
            true => json!(desk.history(&id)).to_string(),
            false => desk.agent(&id, "又派的").to_string(),
        };
        assert!(wait_until(20, || said(&mut desk).contains("没有权限用 run_shell")), "{}", said(&mut desk));
        desk.all_back(&id);
    }

    // 这个能力去掉了：不接，留在历史里
    kill_brains(&home);
    hand(json!([{ "send": sense(&shell(remove("丁.txt")), "queue") }]), wide);
    desk = desk_that_asks(&home, model.port, &work);
    desk.next("客人的来问", asks);
    kill_brains(&home);
    std::fs::write(home.join("capabilities.json"), "{}").unwrap();
    desk = desk_that_asks(&home, model.port, &work);
    std::thread::sleep(Duration::from_secs(1));
    let rows = desk.ask("sessions.list", json!({})).unwrap();
    assert!(rows.as_array().unwrap().iter().all(|row| row["working"] != true), "{rows}");
    assert!(json!(desk.history(&id)).to_string().contains("丁.txt"));
    assert!(there("丙.txt") && there("丁.txt") && !desk.events.iter().any(asks));
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 三层都接得回来；往下派的打回了、正在改的也是；上面那个停了，下面的跟着停、不再问
#[test]
fn every_level_below_outlives_the_brain() {
    let (work, home) = scratch("outlive-deep");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let wrote = |file: &str| std::fs::read(work.join(file)).unwrap_or_default().iter().filter(|byte| **byte == b'1').count();
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let names = |desk: &mut Desk| {
        let mut all: Vec<String> = desk.agents(&id).iter().map(|agent| agent["name"].as_str().unwrap().to_string()).collect();
        all.sort();
        all
    };
    let calls = |agent: &Value| -> Vec<Value> {
        let pieces = agent["transcript"].as_array().unwrap().iter().filter(|piece| piece["type"] == "tool");
        pieces.map(|piece| json!([piece["name"], piece["status"]])).collect()
    };

    std::fs::write(work.join("一.txt"), "x").unwrap();
    std::fs::write(work.join("二.txt"), "x").unwrap();
    let last = json!([{ "task": chore("最下面的", &["echo 1 >> 做过.txt", &remove("一.txt")]), "name": "三层" }]);
    let middle = json!([{ "task": dispatch("中间", last), "name": "二层" }]);
    let back = format!("{} 回来就打回：{}", dispatch("上面", middle), chore("还有", &["echo 1 >> 又做.txt", &remove("二.txt")]));
    desk.ask("sense", say(&id, &format!("按活派活 {}", json!([{ "task": back, "name": "一层" }])))).unwrap();
    let first = desk.next("三层来问", asks);
    desk.next("派完", done_in(&id));
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("三层再来问", asks);
    assert_eq!(again["params"], first["params"]);
    let deep = |desk: &mut Desk| {
        ["一层", "二层", "三层"].map(|name| (desk.agent(&id, name)["state"].clone(), desk.agent(&id, name)["depth"].clone()))
    };
    assert_eq!(deep(&mut desk), [1, 2, 3].map(|depth| (json!("running"), json!(depth))));
    desk.decide(&again, "allow");
    // 二层交回了，一层打回它：它改到一半来问
    let first = desk.next("打回的来问", asks);
    assert_eq!(first["params"]["agent"], desk.agent(&id, "二层")["id"], "{first}");
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let again = desk.next("打回的再来问", asks);
    assert_eq!(again["params"], first["params"]);
    desk.decide(&again, "allow");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert!(!work.join("一.txt").exists() && !work.join("二.txt").exists());
    assert_eq!((names(&mut desk), wrote("做过.txt"), wrote("又做.txt")), (vec!["一层".into(), "三层".into(), "二层".into()], 1, 1));
    assert_eq!(calls(&desk.agent(&id, "一层")), [json!(["delegate_task", "succeeded"]), json!(["rework_agent", "succeeded"])]);
    assert_eq!(calls(&desk.agent(&id, "二层")).len(), 3);
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 停掉上面那个：接着做起来了的、还没来得及接着做的，下面的都跟着停
    for late in [false, true] {
        std::fs::write(work.join("三.txt"), "x").unwrap();
        let below = dispatch("带头", json!([{ "task": chore("孙任务", &[&remove("三.txt")]), "name": "下面的" }]));
        desk.ask("sense", say(&id, &format!("按活派活 {}", json!([{ "task": below, "name": "上面的" }])))).unwrap();
        desk.next("下面的来问", asks);
        desk.next("派完", done_in(&id));
        let running =
            |desk: &mut Desk| -> Vec<Value> { desk.agents(&id).into_iter().filter(|agent| agent["state"] == "running").collect() };
        let both = running(&mut desk);
        assert_eq!(both.len(), 2, "{both:?}");
        kill_brains(&home);
        if late {
            configure_cap(&home, json!([]), "done");
            let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
            config["capabilities"][0]["env"]["CAP_LATE"] = json!("2");
            std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
        }
        desk = desk_that_asks(&home, model.port, &work);
        let (top, under) = if both[0]["parent"].is_null() { (&both[0], &both[1]) } else { (&both[1], &both[0]) };
        if late {
            // 还没接着做，就说得出下面那个在问
            let rows = desk.ask("sessions.list", json!({})).unwrap();
            let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id.as_str()).unwrap();
            assert_eq!(row["asking"][0]["data"]["agent"], under["id"], "{row}");
        } else {
            desk.next("下面的再来问", asks);
        }
        desk.ask("agents.stop", json!({ "id": top["id"] })).unwrap();
        desk.next("验收", done_in(&id));
        desk.all_back(&id);
        assert!(work.join("三.txt").exists() && running(&mut desk).is_empty(), "{:?}", desk.agents(&id));
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
        assert!(row["asking"].as_array().is_none_or(Vec::is_empty) && row["more"] != true, "{row}");
        assert!(!late || !desk.events.iter().any(asks), "停了还来问");
        assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
    }
}

/// 主智能体自己、它派的两个都停在那儿等，旁边还有一个断在半路的：各等各的，各批各的；断了的告诉它
#[test]
fn everyone_who_waits_outlives_the_brain() {
    let (work, home) = scratch("outlive-both");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let slow = if cfg!(windows) { "Start-Sleep 300" } else { "sleep 300" };
    for (name, command) in [("甲", remove("甲.txt")), ("乙", remove("乙.txt")), ("丙", slow.to_string())] {
        std::fs::write(work.join(format!("{name}.txt")), "x").unwrap();
        desk.ask("sense", say(&format!("按活派活 {}", json!([{ "task": chore("子任务", &[&command]), "name": name }])))).unwrap();
        if name != "丙" {
            desk.next("来问", asks);
        }
        desk.next("派完", done_in(&id));
    }
    std::fs::write(work.join("自己的.txt"), "x").unwrap();
    let mine = json!({ "command": remove("自己的.txt") });
    desk.ask("sense", say(&format!("调用工具 run_shell 参数 {mine}"))).unwrap();
    desk.next("它自己来问", asks);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let mut all: Vec<Value> = (0..3).map(|_| desk.next("再来问", asks)).collect();
    // 「甲」不许，别的都批
    let about = |asked: &Value, what: &str| asked["params"]["summary"].as_str().unwrap().contains(what);
    let own = all.iter().find(|asked| about(asked, "自己的.txt")).unwrap();
    assert!(own["params"]["agent"].is_null(), "{own}");
    assert_eq!(all.iter().filter(|asked| asked["params"]["agent"].is_string()).count(), 2, "{all:?}");
    assert_eq!(desk.agent(&id, "丙")["state"], "failed");
    all.sort_by_key(|asked| about(asked, "自己的.txt"));
    for asked in &all {
        desk.decide(asked, if about(asked, "甲.txt") { "deny" } else { "allow" });
    }
    desk.next("它自己那一轮做完", done_in(&id));
    desk.all_back(&id);
    let left: Vec<&str> = ["甲.txt", "乙.txt", "自己的.txt"].into_iter().filter(|file| work.join(file).exists()).collect();
    assert_eq!(left, ["甲.txt"]);
    let history = desk.history(&id);
    let told: Vec<&str> = history.iter().filter(|one| one["role"] == "user").filter_map(|one| one["content"].as_str()).collect();
    let once = |what: &str| assert_eq!(told.iter().filter(|text| text.contains(what)).count(), 1, "{what}：{told:?}");
    ["「甲」交回结果", "「乙」交回结果", "派出去的没做完"].into_iter().for_each(once);
    assert!(told.iter().any(|text| text.contains("没做完") && text.contains("「丙」")), "{told:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 断在半路、自己接着做的那几轮（用户的话里认）
fn went_on(history: &[Value]) -> usize {
    let own = |one: &&Value| one["role"] == "user" && one["content"].as_str().is_some_and(|text| text.contains("接着做完上一轮"));
    history.iter().filter(own).count()
}

/// 做到一半大脑没了：开着「自动继续」的，再起来自己接着做完，模型知道是断了、先看看做到哪；连着断了两回的不再接，用户又说了话的重新数。
/// 没开的、在计划模式的、断了一天多的，等用户点
#[test]
fn a_broken_turn_goes_on_by_itself() {
    let (work, home) = scratch("goes-on");
    let model = fake_model(&home.join("requests.jsonl"));
    let slow = if cfg!(windows) { "Start-Sleep 300" } else { "sleep 300" };
    let half = chore("只聊天", &["echo 1 > first.txt", slow]);
    let open = || Desk::attach_saying(&home, model.port, &work, |_| {}, json!({ "offers": true }));
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let row = |desk: &mut Desk, id: &str| {
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone()
    };
    // 做完第一件、正做着第二件
    let begin = |desk: &mut Desk, id: &str, text: &str| {
        desk.events.clear();
        desk.ask("sense", json!({ "session": id, "text": text, "kind": "user" })).unwrap();
        desk.next("做完第一件", |message| message["params"]["type"] == "result" && message["params"]["session"] == id);
    };
    let ends = |history: &[Value]| {
        let last = history.iter().rposition(|one| one["role"] == "user").unwrap();
        history[last..].iter().any(|one| one["x_edith_steps"].to_string().contains("中途退出"))
    };

    // 没开的
    let mut desk = open();
    let id = make(&mut desk);
    begin(&mut desk, &id, &half);
    kill_brains(&home);
    desk = open();
    assert!(ends(&desk.history(&id)) && row(&mut desk, &id)["working"] == false);

    // 开着的：接着做到又断了，再接，再断；第三回停下
    desk.ask("modes.default", json!({ "autoContinue": true })).unwrap();
    std::fs::write(home.join("requests.jsonl.again"), "慢很久").unwrap();
    begin(&mut desk, &id, &half);
    for round in 1..=2 {
        let sent = requests(&home).len();
        kill_brains(&home);
        desk = open();
        let turn = row(&mut desk, &id)["turn"].clone();
        assert_eq!((&turn["kind"], &turn["text"]), (&json!("next"), &json!("接着做完上一轮")), "{round}：{turn}");
        assert!(turn["request"].as_str().unwrap().starts_with("只聊天"), "用户当初要的还在：{turn}");
        assert!(wait_until(30, || requests(&home).len() > sent), "没接着做");
        let last = requests(&home).last().unwrap()["messages"].as_array().unwrap().clone();
        let told = last.last().unwrap()["content"].as_str().unwrap();
        assert!(told.starts_with("（这句不是用户新打的：上一轮做到一半 EDITH 意外退出了，用户开着「自动继续」。"), "{told}");
        assert!(last.iter().any(|one| one["role"] == "tool"), "做过的带着：{last:?}");
    }
    kill_brains(&home);
    desk = open();
    let history = desk.history(&id);
    assert!(went_on(&history) == 2 && ends(&history) && row(&mut desk, &id)["working"] == false, "{history:?}");

    // 用户又说了话：重新数。这回接上做完了
    std::fs::remove_file(home.join("requests.jsonl.again")).unwrap();
    begin(&mut desk, &id, &half);
    kill_brains(&home);
    desk = open();
    desk.rest(&id);
    let history = desk.history(&id);
    let last = history.last().unwrap();
    assert!(went_on(&history) == 3 && last["role"] == "assistant" && !ends(&history), "{history:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));

    // 计划模式里的（停在一半的是计划）、断了一天多的：等用户点
    let (plan, old) = (make(&mut desk), make(&mut desk));
    let asked = json!({ "session": plan, "text": "慢很久", "kind": "user", "mode": "plan" });
    desk.ask("sense", asked).unwrap();
    desk.next("说着", |message| message["params"]["type"] == "text" && message["params"]["session"] == plan);
    begin(&mut desk, &old, &half);
    kill_brains(&home);
    let file = unfinished(&home).into_iter().find(|path| path.ends_with(format!("{old}.going"))).unwrap();
    let day = Duration::from_secs(25 * 3600);
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::SystemTime::now() - day).unwrap();
    desk = open();
    for id in [&plan, &old] {
        let history = desk.history(id);
        assert!(went_on(&history) == 0 && ends(&history) && row(&mut desk, id)["working"] == false, "{history:?}");
    }
}

/// 收下的那一刻就记着：能力还没起来、那一轮还没开始，大脑就没了，再起来照样做，不用谁点；补的一句、交回的结果也在
#[test]
fn what_was_just_taken_is_not_lost() {
    let (work, home) = scratch("just-taken");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(&home, json!([]), "");
    let file = home.join("capabilities.json");
    let config = std::fs::read_to_string(&file).unwrap().replace("\"CAP_RECEIVES\"", "\"CAP_LATE\":\"3\",\"CAP_RECEIVES\"");
    std::fs::write(&file, &config).unwrap();
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |id: &str, text: &str, urgency: &str| json!({ "session": id, "text": text, "kind": "user", "urgency": urgency });
    let texts = |history: &[Value]| -> Vec<String> {
        history.iter().map(|one| one["content"].as_str().unwrap().lines().next().unwrap().to_string()).collect()
    };
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = make(&mut desk);
    assert_eq!(desk.ask("sense", say(&id, "原样回答：第一句", "queue")).unwrap()["disposition"], "started");
    assert_eq!(desk.ask("sense", say(&id, "原样回答：第二句", "queue")).unwrap()["disposition"], "queued");
    kill_brains(&home);
    assert!(!std::fs::read_to_string(home.join("requests.jsonl")).unwrap_or_default().contains("第一句"), "已经开始了");
    desk = Desk::attach(&home, model.port, &work);
    let both = |history: &[Value]| history.len() == 4;
    assert!(wait_until(60, || both(&desk.history(&id))), "{:?}", desk.history(&id));
    desk.rest(&id);
    assert_eq!(texts(&desk.history(&id)), ["原样回答：第一句", "第一句", "原样回答：第二句", "第二句"]);

    // 交回来的那一轮：头一回断在主智能体做着的时候，第二回断在它还没开始的时候。开着「自动继续」的接着验收
    desk.ask("modes.default", json!({ "autoContinue": true })).unwrap();
    let id = make(&mut desk);
    let quick = chore("子任务", &[if cfg!(windows) { "Start-Sleep 2" } else { "sleep 2" }]);
    desk.say(&id, &format!("按活派活 {}", json!([{ "task": quick, "name": "快的" }])));
    desk.events.clear();
    desk.ask("sense", say(&id, "慢很久", "queue")).unwrap();
    desk.next("说着", |message| message["params"]["type"] == "text" && message["params"]["session"] == id.as_str());
    assert!(wait_until(30, || desk.agent(&id, "快的")["state"] == "done"));
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..2 {
        kill_brains(&home);
        desk = Desk::attach(&home, model.port, &work);
        assert!(
            desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().iter().any(|row| row["id"] == id && row["working"] == true)
        );
    }
    desk.all_back(&id);
    let history = desk.history(&id);
    let back: Vec<&Value> = history.iter().filter(|one| one["role"] == "user" && one["content"].to_string().contains("交回结果")).collect();
    assert_eq!(back.len(), 1, "{history:?}");
    assert!(history.last().unwrap()["content"].as_str().unwrap().contains("验收通过"), "{history:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 断的是别的会话交来的那句：自己接着做完，回话照样送回去；交它的那段不用另外接
#[test]
fn a_broken_answer_is_still_owed() {
    let (work, home) = scratch("goes-on-owed");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.ask("modes.default", json!({ "autoContinue": true })).unwrap();
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let (from, to) = (make(&mut desk), make(&mut desk));
    // 先起个名字：拿第一句当名字的话，里面带着「调用工具」「只聊天」的，假模型会当真
    desk.ask("sessions.rename", json!({ "id": from, "title": "问的" })).unwrap();
    let ask = json!({ "id": to[..8], "message": "慢很久" });
    desk.events.clear();
    desk.say(&from, &format!("调用工具 send_to_session 参数 {ask}"));
    desk.next("说着", |message| message["params"]["type"] == "text" && message["params"]["session"] == to.as_str());
    std::fs::write(home.join("requests.jsonl.again"), "原样回答：一共七个").unwrap();
    kill_brains(&home);
    desk = Desk::attach(&home, model.port, &work);
    desk.all_back(&from);
    let (asked, answered) = (desk.history(&from), desk.history(&to));
    let back = |one: &Value| one["role"] == "user" && one["content"].as_str().is_some_and(|text| text.contains("一共七个"));
    assert_eq!((went_on(&answered), went_on(&asked), asked.iter().filter(|one| back(one)).count()), (1, 0, 1), "{asked:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 断的是派出去的：主智能体知道哪几个没做完，重新派、验收；还停着等批准的照样等它自己的。排着的交回结果也不用用户点
#[test]
fn broken_helpers_go_on_by_themselves() {
    let (work, home) = scratch("goes-on-team");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let slow = if cfg!(windows) { "Start-Sleep 300" } else { "sleep 300" };
    let mut desk = desk_that_asks(&home, model.port, &work);
    desk.ask("modes.default", json!({ "autoContinue": true })).unwrap();
    let make = |desk: &mut Desk| desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |id: &str, text: &str| json!({ "session": id, "text": text, "kind": "user", "mode": "auto" });
    let hand_out = |desk: &mut Desk, id: &str, name: &str, command: &str| {
        let tasks = json!([{ "task": chore("子任务", &[command]), "name": name }]);
        desk.ask("sense", say(id, &format!("按活派活 {tasks}"))).unwrap();
        desk.next("派完", done_in(id));
    };
    let told = |history: &[Value], what: &str| -> Vec<String> {
        let said = history.iter().filter(|one| one["role"] == "user").filter_map(|one| one["content"].as_str());
        said.filter(|text| text.contains(what)).map(str::to_string).collect()
    };

    // 主智能体说完了，派出去的在做
    let id = make(&mut desk);
    hand_out(&mut desk, &id, "慢的", slow);
    let again = json!([{ "task": "子任务：再做一遍", "name": "再来" }]);
    std::fs::write(home.join("requests.jsonl.again"), format!("按活派活 {again}")).unwrap();
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    assert!(wait_until(30, || desk.agents(&id).iter().any(|agent| agent["name"] == "再来")), "没接着派");
    desk.all_back(&id);
    let history = desk.history(&id);
    assert_eq!((went_on(&history), told(&history, "派出去的没做完").len()), (1, 1), "{history:?}");
    assert!(history.last().unwrap()["content"].as_str().unwrap().contains("验收通过"), "{history:?}");
    std::fs::remove_file(home.join("requests.jsonl.again")).unwrap();

    // 派出去的停在那儿等批准、主智能体自己断在半路：它自己接着做完，派出去的接着问
    let id = make(&mut desk);
    std::fs::write(work.join("a.txt"), "x").unwrap();
    hand_out(&mut desk, &id, "清理的", &remove("a.txt"));
    desk.next("来问", asks);
    desk.events.clear();
    desk.ask("sense", say(&id, "慢很久")).unwrap();
    desk.next("说着", |message| message["params"]["type"] == "text" && message["params"]["session"] == id);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let asked = desk.next("又来问", asks);
    desk.rest(&id);
    let history = desk.history(&id);
    assert_eq!(went_on(&history), 1, "{history:#?}");
    desk.decide(&asked, "allow");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    let history = desk.history(&id);
    assert!(went_on(&history) == 1 && told(&history, "交回结果").len() == 1 && !work.join("a.txt").exists(), "{history:?}");

    // 只是派出去的在等：主智能体没有要接着做的
    let id = make(&mut desk);
    std::fs::write(work.join("b.txt"), "x").unwrap();
    hand_out(&mut desk, &id, "清理的", &remove("b.txt"));
    desk.next("来问", asks);
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    let asked = desk.next("又来问", asks);
    desk.decide(&asked, "allow");
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    assert_eq!(went_on(&desk.history(&id)), 0);

    // 断了一个、另一个还在等批准：不等它，这就接着派；断了几回的不再接，等的那个一直等着
    let id = make(&mut desk);
    std::fs::write(work.join("c.txt"), "x").unwrap();
    hand_out(&mut desk, &id, "清理的", &remove("c.txt"));
    desk.next("来问", asks);
    hand_out(&mut desk, &id, "慢的", slow);
    let again = json!([{ "task": chore("子任务", &[slow]), "name": "再来" }]);
    std::fs::write(home.join("requests.jsonl.again"), format!("按活派活 {again}")).unwrap();
    for round in 1..=3 {
        kill_brains(&home);
        desk = desk_that_asks(&home, model.port, &work);
        let sent = |desk: &mut Desk| desk.agents(&id).iter().filter(|agent| agent["name"].as_str().unwrap().starts_with("再来")).count();
        if round < 3 {
            assert!(wait_until(30, || sent(&mut desk) == round), "第 {round} 回没接着派：{:?}", desk.agents(&id));
            desk.rest(&id);
        }
        let asked = desk.next("一直在问", asks);
        assert_eq!((asked["params"]["agent"].is_string(), went_on(&desk.history(&id))), (true, round.min(2)));
        if round == 3 {
            desk.decide(&asked, "allow");
        }
    }
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    let history = desk.history(&id);
    let lost = told(&history, "派出去的没做完");
    assert!(lost.len() == 3 && lost.iter().all(|note| note.contains("别重新派") && !note.contains("「清理的」")), "{lost:?}");
    assert!(told(&history, "交回结果").len() == 1 && !work.join("c.txt").exists(), "{history:?}");
    std::fs::remove_file(home.join("requests.jsonl.again")).unwrap();

    // 交回的排在断了的那一轮后面：接着轮到它，说一声前面那件没做完
    let id = make(&mut desk);
    hand_out(&mut desk, &id, "快的", if cfg!(windows) { "Start-Sleep 2" } else { "sleep 2" });
    desk.events.clear();
    desk.ask("sense", say(&id, "慢很久")).unwrap();
    desk.next("说着", |message| message["params"]["type"] == "text" && message["params"]["session"] == id);
    assert!(wait_until(30, || desk.agent(&id, "快的")["state"] == "done"));
    std::thread::sleep(Duration::from_millis(300));
    kill_brains(&home);
    desk = desk_that_asks(&home, model.port, &work);
    desk.all_back(&id);
    let history = desk.history(&id);
    let back = told(&history, "交回结果");
    assert!(went_on(&history) == 0 && back.len() == 1 && back[0].contains("把它接着做完，再做这一句"), "{history:?}");
    assert!(history.last().unwrap()["content"].as_str().unwrap().contains("验收通过"), "{history:?}");
    assert!(wait_until(10, || unfinished(&home).is_empty()), "{:?}", unfinished(&home));
}

/// 派出去的在等额度时大脑没了：再起来接着等，恢复了自己做完、交回
#[test]
fn a_helper_that_waits_for_quota_outlives_the_brain() {
    waits_for_quota("outlive-helper-quota", false);
}

/// 它又往下派的在等也一样
#[test]
fn a_helper_of_a_helper_that_waits_for_quota_outlives_the_brain() {
    waits_for_quota("outlive-below-quota", true);
}

fn waits_for_quota(name: &str, below: bool) {
    let (work, home) = scratch(name);
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = json!({ "id": "main", "title": "m", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "used-up", "apiKeySecret": "none" });
    std::fs::write(home.join("config.json"), json!({ "defaultEngine": "main", "engines": [engine] }).to_string()).unwrap();
    let charged = format!("{}.charged", log.display());
    std::fs::write(&charged, "").unwrap();
    let attach = || {
        Desk::attach_with(&home, model.port, &work, |command| {
            command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
        })
    };
    let mut desk = attach();
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    // 它做着一步的时候额度用完了
    let go = work.join("go");
    let wait =
        if cfg!(windows) { "while (!(Test-Path go)) { Start-Sleep -Milliseconds 100 }" } else { "until [ -e go ]; do sleep 0.1; done" };
    let mut tasks = json!([{ "task": chore("子任务", &[wait]), "name": "等的" }]);
    if below {
        tasks = json!([{ "task": dispatch("带头", tasks), "name": "带头的" }]);
    }
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {tasks}"), "kind": "user" })).unwrap();
    desk.next("派完", done_in(&id));
    let of =
        move |data: &Value, kind: &str| data["type"] == kind && (data["data"]["id"] == "both_0") && data["data"]["name"] == "run_shell";
    let step =
        |kind: &'static str| move |message: &Value| message["params"]["type"] == "agent.event" && of(&message["params"]["data"], kind);
    desk.next("它动手了", step("tool"));
    std::fs::remove_file(&charged).unwrap();
    std::fs::write(&go, "").unwrap();
    let helper = desk.agent(&id, "等的")["id"].as_str().unwrap().to_string();
    // Windows 上看不到它停下没有，只能数秒：从这一步做完数起（PowerShell 起得慢的时候，光它就要好几秒）
    desk.next("那一步做完", step("result"));
    // 界面上看得出它在等额度、等到几点；后连上来的也看得出
    let resting = |message: &Value| message["params"]["type"] == "agent" && message["params"]["data"]["activity"]["kind"] == "quota";
    let told = desk.next("说它在等额度", resting)["params"]["data"].clone();
    let at = told["activity"]["resumeAt"].as_str().unwrap().to_string();
    assert!(chrono::DateTime::parse_from_rfc3339(&at).is_ok() && told["state"] == "running" && told["activity"]["of"] == "usage", "{told}");
    let row = |desk: &mut Desk| {
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        rows.as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["resting"].clone()
    };
    assert_eq!(row(&mut desk), json!([{ "agent": helper, "kind": "usage", "resumeAt": at }]));
    until_paused(&home, &helper);
    kill_brains(&home);
    desk = attach();
    let since = Instant::now();
    while row(&mut desk) == json!([]) {
        assert!(since.elapsed() < SLOW, "起来了没接着等：{:?}", desk.agents(&id));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!((row(&mut desk)[0]["agent"].clone(), desk.agent(&id, "等的")["activity"]["kind"].clone()), (json!(helper), json!("quota")));
    // 叫现在再试：还没有，接着等
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    desk.next("去试了", |message| message["params"]["type"] == "agent" && message["params"]["data"]["activity"]["kind"] == "generating");
    desk.next("还是没有", resting);
    until_paused(&home, &helper);
    kill_brains(&home);
    std::fs::write(&charged, "").unwrap();
    desk = attach();
    desk.all_back(&id);
    assert_eq!(row(&mut desk), Value::Null);
    let talk = desk.talk(&id);
    let back = if below { "「带头的」" } else { "「等的」" };
    assert!(talk.iter().any(|text| text.contains(back) && text.contains("交回结果")) && talk.last().unwrap() == "验收通过", "{talk:?}");
    assert_eq!(desk.agents(&id).len(), if below { 2 } else { 1 });
}

/// 几个都在等额度：点名叫一个再试，只有它去试，别的不动；额度真回来了，叫了一个，别的自己也接着做
#[test]
fn one_waiting_helper_is_told_to_try_again() {
    let (work, home) = scratch("retry-one");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = |id: &str, name: &str| json!({ "id": id, "title": id, "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": name, "apiKeySecret": "none" });
    // 派出去的用另一家：不然这一家用完了，主智能体也收不了结果
    let mut poor = engine("poor", "used-up");
    poor["baseURL"] = json!(format!("http://localhost:{}/v1", model.port));
    let config =
        json!({ "defaultEngine": "main", "engines": [engine("main", "fake"), poor], "subAgentEngineID": "poor", "quotaFallback": "wait" });
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
    });
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let tasks = json!([{ "task": "只聊天甲", "name": "甲" }, { "task": "只聊天乙", "name": "乙" }]);
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {tasks}"), "kind": "user" })).unwrap();
    // 各去问了几回
    let tried = || {
        let all = requests(&home);
        // 任务后面附着用户的原话，两个的名字都在里面：自己的那个多一遍
        let said = |one: &Value, task: &str| one["messages"].to_string().matches(task).count();
        let of = |mine: &str, other: &str| all.iter().filter(|one| one["model"] == "used-up" && said(one, mine) > said(one, other)).count();
        (of("只聊天甲", "只聊天乙"), of("只聊天乙", "只聊天甲"))
    };
    let resting = |desk: &mut Desk, name: &str| desk.agent(&id, name)["activity"]["kind"] == "quota";
    desk.next("派完", done_in(&id));
    assert!(wait_until(30, || resting(&mut desk, "甲") && resting(&mut desk, "乙")), "{:?}", desk.agents(&id));
    let (one, other) = (desk.agent(&id, "甲")["id"].clone(), desk.agent(&id, "乙"));
    let before = tried();
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id, "agent": one })).unwrap()["retrying"], true);
    assert!(wait_until(30, || tried().0 == before.0 + 1 && resting(&mut desk, "甲")), "{:?}", tried());
    // 乙没去问，等到几点也没变
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((tried(), desk.agent(&id, "乙")["activity"].clone()), ((before.0 + 1, before.1), other["activity"].clone()));
    for wrong in [json!({ "id": id, "agent": "没有的" }), json!({ "id": "没有的", "agent": one })] {
        assert_eq!(desk.ask("sessions.retry", wrong).unwrap()["retrying"], false);
    }
    // 一起叫的：两个都去
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    assert!(wait_until(30, || tried() == (before.0 + 2, before.1 + 1)), "{:?}", tried());
    assert!(wait_until(30, || resting(&mut desk, "甲") && resting(&mut desk, "乙")), "{:?}", desk.agents(&id));
    // 充了值，只叫了甲
    std::fs::write(format!("{}.charged", log.display()), "").unwrap();
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id, "agent": one })).unwrap()["retrying"], true);
    desk.all_back(&id);
    assert_eq!((desk.agent(&id, "甲")["state"].clone(), desk.agent(&id, "乙")["state"].clone()), (json!("done"), json!("done")));
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id, "agent": one })).unwrap()["retrying"], false, "做完了");
}

/// 写着最后那段时（在等额度）补给它的话：写完才看到，接着重写一遍；交回的只有后写的，运行记录里各是一段；看完就要交了的不再收
#[test]
fn a_word_that_comes_while_it_writes_up_is_still_heard() {
    let (work, home) = scratch("tell-late");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = |id: &str, name: &str, host: &str| json!({ "id": id, "title": id, "baseURL": format!("http://{host}:{}/v1", model.port), "model": name, "apiKeySecret": "none" });
    let engines = [engine("main", "fake", "127.0.0.1"), engine("poor", "used-up", "localhost")];
    let config = json!({ "defaultEngine": "main", "engines": engines, "subAgentEngineID": "poor", "quotaFallback": "wait" });
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
    });
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    desk.ask("sense", json!({ "session": id, "text": "派活测试", "kind": "user" })).unwrap();
    desk.next("派完", done_in(&id));
    assert!(wait_until(30, || desk.agent(&id, "小助手")["activity"]["kind"] == "quota"), "{:?}", desk.agents(&id));
    // 说在等的时候已经记着停在哪了：这时大脑没了也接得着
    let going = unfinished(&home).into_iter().find(|path| path.parent().is_some_and(|dir| dir.ends_with("going"))).unwrap();
    let last = std::fs::read_to_string(going).unwrap_or_default().lines().last().unwrap_or_default().to_string();
    assert!(cfg!(windows) || last.starts_with(r#"{"paused":{"#) && last.contains(r#""quota""#), "{last}");
    let agent = desk.agent(&id, "小助手")["id"].clone();
    // 好几句一起来、一起撤：最后报的那份是全的，不停在旧的上
    let together = |desk: &mut Desk, method: &str, all: Vec<Value>| -> (Vec<Value>, Value) {
        let from = desk.next + 1;
        for params in all {
            desk.next += 1;
            let ask = request(desk.next, method, params);
            desk.write(ask);
        }
        let answers =
            (from..=desk.next).map(|id| desk.next("回话", |message| message["id"] == id && message.get("method").is_none())).collect();
        let last = desk.events.iter().rev().find(|event| event["params"]["type"] == "agent").unwrap();
        (answers, last["params"]["data"]["inbox"].clone())
    };
    for _ in 0..5 {
        let words = (0..20).map(|i| json!({ "id": agent, "text": format!("第 {i} 句") })).collect();
        let (answers, last) = together(&mut desk, "agents.send", words);
        assert_eq!((last.as_array().unwrap().len(), &last), (20, &desk.agent(&id, "小助手")["inbox"]));
        let taken = answers.iter().map(|answer| json!({ "id": agent, "item": answer["result"]["item"] })).collect();
        assert_eq!(together(&mut desk, "agents.dequeue", taken).1, json!([]));
    }
    for said in ["顺便看看乙", "别忘了丙"] {
        assert_eq!(desk.ask("agents.send", json!({ "id": agent, "text": said })).unwrap()["name"], "小助手");
    }
    desk.events.clear();
    std::fs::write(format!("{}.charged", log.display()), "").unwrap();
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    desk.next("验收", done_in(&id));
    desk.all_back(&id);
    let done = desk.agent(&id, "小助手");
    let texts: Vec<&Value> = done["transcript"].as_array().unwrap().iter().filter(|piece| piece["type"] == "text").collect();
    let said = |piece: &Value| piece["text"].as_str().unwrap().lines().next().unwrap().to_string();
    assert_eq!((done["state"].as_str(), done["inbox"].clone()), (Some("done"), json!([])));
    assert_eq!(texts.iter().map(|piece| said(piece)).collect::<Vec<_>>(), ["结论：子任务做完了", "结论：看到补的话了"]);
    assert_eq!((done["reply"].clone(), texts[1]["apart"].clone()), (texts[1]["text"].clone(), json!(true)));
    let asked = requests(&home);
    let late = asked.iter().find(|one| one["messages"].to_string().contains("你写上面这段时")).expect("没给它看");
    assert!(late["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().contains("顺便看看乙\n别忘了丙"), "{late}");
    // 推给界面的也隔开
    let live: Vec<&Value> =
        desk.events.iter().filter(|event| event["params"]["type"] == "agent.event" && event["params"]["data"]["type"] == "text").collect();
    let apart: Vec<&str> = live
        .iter()
        .filter(|event| event["params"]["data"]["data"]["apart"] == true)
        .filter_map(|event| event["params"]["data"]["data"]["text"].as_str())
        .collect();
    assert!(apart.len() == 1 && apart[0].starts_with("\n\n"), "{live:?}");
    assert!(desk.ask("agents.send", json!({ "id": agent, "text": "再看看" })).is_err());
}

/// 做到一半断了的不自己接；排着的话马上轮到，告诉模型先把断了的做完。隔了一天的只记下
#[test]
fn waiting_words_outlive_the_brain() {
    let (work, home) = scratch("words-outlive");
    let model = fake_model(&home.join("requests.jsonl"));
    let slow = |mark: &str| format!("调用工具 run_shell 参数 {}", json!({ "command": format!("sleep 30 # {mark}") }));
    let mut desk = Desk::attach(&home, model.port, &work);
    let mut ids = Vec::new();
    for mark in ["甲", "乙", "丙"] {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        let say = |text: &str, urgency: &str| json!({ "session": id, "text": text, "kind": "user", "urgency": urgency, "mode": "full" });
        desk.ask("sense", say(&slow(mark), "queue")).unwrap();
        desk.next("开始做", |message| message["params"]["type"] == "tool" && message["params"]["session"] == id);
        if mark != "丙" {
            desk.ask("sense", say(&format!("只聊天 {mark}排着"), "queue")).unwrap();
            desk.ask("sense", say(&format!("只聊天 {mark}后来"), "queue")).unwrap();
            desk.ask("sense", say(&format!("只聊天 {mark}补充"), "interject")).unwrap();
        }
        ids.push(id);
    }
    kill_brains(&home);
    // 乙的是前天说的
    let file = walk(&home).into_iter().find(|path| path.ends_with(format!("{}.ledger", ids[1]))).unwrap();
    let old = two_days_ago(&std::fs::read_to_string(&file).unwrap());
    std::fs::write(&file, old).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.rest(&ids[0]);
    let talk = desk.talk(&ids[0]);
    let said: Vec<&str> = talk.iter().map(String::as_str).filter(|text| text.contains("只聊天 ")).collect();
    assert!(said[0].contains("甲补充") && said[1].contains("甲排着") && said[2].contains("甲后来") && said.len() == 3, "{talk:?}");
    let history = desk.history(&ids[0]);
    let told: Vec<bool> = history
        .iter()
        .filter(|one| one["role"] == "user" && one["content"].as_str().unwrap().contains("只聊天 "))
        .map(|one| one["content"].as_str().unwrap().contains("把它接着做完，再做这一句"))
        .collect();
    assert_eq!(told, [true, false, false], "{history:?}");
    let ends = |history: &[Value]| history.iter().any(|one| one["x_edith_steps"].to_string().contains("中途退出"));
    assert!(ends(&history), "断了的那一轮留着：{history:?}");
    for (id, said) in [(&ids[1], 3), (&ids[2], 0)] {
        let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
        let history = got["history"].as_array().unwrap();
        let words = history.iter().filter(|one| one["role"] == "user" && one["content"].as_str().unwrap().contains("只聊天 ")).count();
        assert!(got["working"].is_null() && ends(history) && words == said, "{got}");
        assert!(!history.iter().any(|one| one["content"].as_str().is_some_and(|text| text.contains("我是 EDITH"))), "没叫它做：{got}");
    }
}

/// 说这些话的时刻都改成前天
fn two_days_ago(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"x_edith_at\":") {
        let (before, after) = rest.split_at(at + 13);
        let end = after.find(|c: char| !c.is_ascii_digit()).unwrap();
        let old: i64 = after[..end].parse::<i64>().unwrap() - 2 * 24 * 3600 * 1000;
        out.push_str(&format!("{before}{old}"));
        rest = &after[end..];
    }
    out + rest
}

/// 钩子拦下的什么也没留下：不算说过，又来一遍照样去问钩子。大脑刚起来、管钩子的能力还没连进来时说的头一句也漏不过去
#[test]
fn blocked_words_can_come_again() {
    let (work, home) = scratch("once-blocked");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_openings(&home, model.port, "change", "");
    let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_LATE"] = json!("1");
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    for _ in 0..2 {
        let words = json!({ "session": id, "text": "不许说这句", "kind": "user", "once": "one" });
        assert_eq!(desk.ask("sense", words).unwrap()["disposition"], "started");
        let done = desk.until("被拦下", |message| message["params"]["type"] == "done");
        assert!(done["params"]["data"]["error"].as_str().is_some_and(|error| error.contains("拦下了")), "{done}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().len(), 0);
}

/// 问模型没成：那一轮带着问的是谁、服务回了什么，存档里也有；这之后照常
#[test]
fn a_failed_request_tells_what_came_back() {
    let (work, home) = scratch("fault");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = uuid::Uuid::new_v4().to_string();
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let done = desk.say(&id, "出错测试");
    let fault = &done["fault"];
    assert_eq!((&fault["model"], &fault["status"]), (&json!("fake"), &json!(400)), "{done}");
    assert_eq!(fault["url"], format!("http://127.0.0.1:{}/v1", model.port));
    assert!(fault["body"].as_str().unwrap().contains("\"message\": \"假模型：这次故意出错\""), "{fault}");
    let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    let steps = got["history"].as_array().unwrap().last().unwrap()["x_edith_steps"].as_array().unwrap().clone();
    assert_eq!(&steps.last().unwrap()["fault"], fault);
    assert!(desk.say(&id, "只聊天").get("fault").is_none());
}

/// 读到的、写出来的、能力给的图片、声音、视频跟着那一步的结果报出去，存档里也有：界面接在那一步下面放出来
#[test]
fn a_step_tells_what_can_be_seen_and_heard() {
    let (work, home) = scratch("media");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(&home, json!([]), "");
    let (spoken, page) = (work.join("合成的.wav"), work.join("没有的.mp4"));
    let mut config: Value = serde_json::from_slice(&std::fs::read(home.join("capabilities.json")).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_MEDIA"] =
        json!(json!([{ "path": spoken, "mime": "audio/wav" }, { "path": page }, { "path": spoken }]).to_string());
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    for name in ["合成的.wav", "说话.mp3"] {
        std::fs::write(work.join(name), [0, 159, 146, 150]).unwrap();
    }
    std::fs::write(work.join("图.png"), common::PNG).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    let copy = if cfg!(windows) { "Copy-Item 说话.mp3 片子.mp4" } else { "cp 说话.mp3 片子.mp4" };
    let mut told = Vec::new();
    for (tool, arguments) in [
        ("read_file", json!({ "path": "图.png" })),
        ("read_file", json!({ "path": "说话.mp3" })),
        ("run_shell", json!({ "command": copy })),
        ("remember", json!({ "text": "说一句" })),
        // 网页的截图是它自己看的
        ("browser_look", json!({})),
        ("list_directory", json!({ "path": "." })),
    ] {
        desk.ask("sense", json!({ "text": format!("调用工具 {tool} 参数 {arguments}"), "kind": "user", "session": id })).unwrap();
        let result = desk.until("结果", |message| message["params"]["type"] == "result");
        told.push(result["params"]["data"]["media"].clone());
        desk.until("做完", |message| message["params"]["type"] == "done");
    }
    let names = |media: &Value| -> Vec<String> {
        let all = media.as_array().into_iter().flatten().filter_map(Value::as_str);
        all.map(|path| path.rsplit(['/', '\\']).next().unwrap().to_string()).collect()
    };
    assert_eq!(
        told.iter().map(names).collect::<Vec<_>>(),
        [vec!["图.png"], vec!["说话.mp3"], vec!["片子.mp4"], vec!["合成的.wav"], vec![], vec![]]
    );
    assert!(told[0][0].as_str().is_some_and(|path| Path::new(path).is_absolute()) && told[5].is_null(), "{told:?}");
    let history = desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].clone();
    let steps = history.as_array().unwrap().iter().flat_map(|one| one["x_edith_steps"].as_array().cloned().unwrap_or_default());
    assert_eq!(steps.filter(|step| step["type"] == "tool").map(|step| step["media"].clone()).collect::<Vec<_>>(), told);
    // 派出去的读的也报，记录里也有
    let task = format!("看图：一起做 {}", json!([{ "name": "read_file", "arguments": { "path": "图.png" } }]));
    let tasks = json!([{ "task": task, "name": "看图的" }]);
    desk.ask("sense", json!({ "text": format!("按活派活 {tasks}"), "kind": "user", "session": id })).unwrap();
    let read = |message: &Value| {
        let data = &message["params"]["data"];
        message["params"]["type"] == "agent.event" && data["type"] == "result" && data["data"]["name"] == "read_file"
    };
    assert_eq!(desk.next("它读了", read)["params"]["data"]["data"]["media"], told[0]);
    desk.all_back(&id);
    let pieces = desk.agent(&id, "看图的")["transcript"].as_array().unwrap().clone();
    assert_eq!(pieces.iter().find(|piece| piece["name"] == "read_file").unwrap()["media"], told[0]);
}

/// 命令改了另外加的目录里没提交的文件：算改动、看得到原文、能还原，命令里没写到它也一样
#[test]
fn a_command_changes_the_added_directory() {
    let (work, home) = scratch("dirs-shell");
    let model = fake_model(&home.join("requests.jsonl"));
    let other = work.with_file_name("另一个 项目");
    std::fs::create_dir_all(&other).unwrap();
    let git =
        |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&other).args(args).output().unwrap().status.success());
    git(&["init", "-q"]);
    std::fs::write(other.join("说明.txt"), "没提交的\n").unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    desk.ask("sessions.prefs", json!({ "id": id, "dirs": [other], "mode": "full" })).unwrap();
    // 路径藏在变量里
    let (script, run) = match cfg!(windows) {
        true => ("改.ps1", "powershell -NoProfile -ExecutionPolicy Bypass -File 改.ps1"),
        false => ("改.sh", "sh 改.sh"),
    };
    let at = other.join("说明.txt");
    let body = if cfg!(windows) {
        format!("\u{feff}Set-Content -LiteralPath '{}' -Value changed", at.display())
    } else {
        format!("echo changed > '{}'", at.display())
    };
    std::fs::write(work.join(script), body).unwrap();
    desk.say(&id, &format!("调用工具 run_shell 参数 {}", json!({ "command": run })));
    let list = desk.ask("changes.list", json!({ "session": id })).unwrap();
    let path = list.to_string();
    assert!(path.contains("说明.txt"), "{list}");
    let at = at.to_string_lossy().replace('\\', "/");
    let diff = desk.ask("changes.diff", json!({ "session": id, "path": at })).unwrap().to_string();
    assert!(diff.contains("没提交的") && diff.contains("changed"), "{diff}");
    desk.ask("changes.revert", json!({ "session": id, "path": at })).unwrap();
    assert_eq!(std::fs::read_to_string(other.join("说明.txt")).unwrap(), "没提交的\n");
}

/// 工作目录在哪个分支；换了告诉界面
#[test]
fn tells_when_the_branch_changes() {
    let (work, home) = scratch("branch");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    assert_eq!(desk.ask("workspace.branch", json!({})).unwrap()["branch"], Value::Null);
    std::fs::create_dir_all(work.join(".git")).unwrap();
    for name in ["main", "功能/登录"] {
        std::fs::write(work.join(".git/HEAD"), format!("ref: refs/heads/{name}\n")).unwrap();
        desk.until("说换了分支", |message| message["params"]["type"] == "changed" && message["params"]["data"]["branch"] == name);
        assert_eq!(desk.ask("workspace.branch", json!({})).unwrap()["branch"], name);
    }
}

/// 一轮做到一半改选权限模式：下一步就照新的（同 Friday），不等下一轮
#[test]
fn changing_the_mode_counts_at_once() {
    let (work, home) = scratch("mode-now");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| _ = command.env_remove("EDITH_PERMISSION_MODE"));
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let asks = |message: &Value| message["method"] == "approve";
    let done = |message: &Value| message["params"]["type"] == "done";
    // 问别的时候可能已经到了
    let until = |desk: &mut Desk, what: &str, wanted: &dyn Fn(&Value) -> bool| match desk.events.iter().position(wanted) {
        Some(at) => desk.events.remove(at),
        None => desk.until(what, wanted),
    };
    // 「完全」开始：第一步在跑时改成「计划」，第二步就要问
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    desk.ask("sense", json!({ "text": "两步测试", "kind": "user", "session": id, "mode": "full" })).unwrap();
    until(&mut desk, "第一步在跑", &|message| message["params"]["type"] == "tool");
    // 说了要跑，还要一会儿才过权限那关：那之前改的，这一步也算
    std::thread::sleep(Duration::from_millis(400));
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "plan" })).unwrap();
    let asked = until(&mut desk, "要批准或者做完", &|message| asks(message) || done(message));
    assert!(asks(&asked) && asked.to_string().contains("touch two"), "{asked}");
    // 还没点头又改回「完全」：点了这一个，后面的不再问
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    desk.write(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "decision": "allow" } }));
    until(&mut desk, "做完", &done);
    // 「计划」交来的：等点头时改成「完全」，第二步不问了
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "plan" })).unwrap();
    desk.ask("sense", json!({ "text": "再来 两步测试", "kind": "user", "session": id, "mode": "plan" })).unwrap();
    let asked = until(&mut desk, "第一步要批准", &asks);
    desk.ask("sessions.prefs", json!({ "id": id, "mode": "full" })).unwrap();
    desk.write(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "decision": "allow" } }));
    let next = until(&mut desk, "做完或者又问", &|message| asks(message) || done(message));
    assert!(done(&next), "{next}");
}

/// 没轮到的话：看得到、撤得回；轮到时照会话上现在选着的模型；停下了还给叫停的那边
#[test]
fn waiting_words_follow_the_choice_and_come_back() {
    let (work, home) = scratch("waiting-words");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = json!({
        "id": "second", "title": "第二个", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "second-model",
        "apiKey": "k", "thinking": "effort",
    });
    std::fs::write(home.join("config.json"), json!({ "engines": [engine] }).to_string()).unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let say = |desk: &mut Desk, text: &str, urgency: &str| {
        desk.ask("sense", json!({ "text": text, "kind": "user", "session": id, "urgency": urgency, "thinking": "low" })).unwrap()
    };
    let texts = |row: &Value, key: &str| -> Vec<String> {
        row[key].as_array().into_iter().flatten().map(|word| word["text"].as_str().unwrap().to_string()).collect()
    };
    let busy = |seconds: &str| format!(r#"调用工具 run_shell 参数 {{"command":"sleep {seconds}"}}"#);
    say(&mut desk, &busy("1.5"), "queue");
    assert_eq!(say(&mut desk, "补错了", "interject")["disposition"], "interjected");
    assert_eq!(say(&mut desk, "只聊天排着", "queue")["disposition"], "queued");
    let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    assert_eq!((texts(&row, "adding"), texts(&row, "queue")), (vec!["补错了".to_string()], vec!["只聊天排着".to_string()]), "{row}");
    assert_eq!(desk.ask("sessions.dequeue", json!({ "id": id, "turn": row["adding"][0]["turn"] })).unwrap()["removed"], true);
    // 只改了模型：思考还是交来时给的
    desk.ask("sessions.prefs", json!({ "id": id, "engine": "second" })).unwrap();
    // 上一句刚完、排着的还没开始的那一下不算闲
    let idle = |desk: &mut Desk| {
        wait_until(SLOW.as_secs(), || {
            let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
            row["working"] != true && texts(&row, "queue").is_empty()
        })
    };
    assert!(idle(&mut desk));
    let sent = std::fs::read_to_string(&log).unwrap();
    assert!(!sent.contains("补错了"), "撤回了还是给了模型");
    let last: Value = serde_json::from_str(sent.lines().last().unwrap()).unwrap();
    assert!(last.to_string().contains("只聊天排着"), "{last}");
    assert_eq!((last["model"].as_str(), last["reasoning_effort"].as_str()), (Some("second-model"), Some("low")), "{last}");
    // 停下
    say(&mut desk, &busy("20"), "queue");
    say(&mut desk, "补充的", "interject");
    say(&mut desk, "后面的", "queue");
    let reply = desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    assert_eq!(reply, json!({ "stopping": true, "unsaid": { &id: ["补充的", "后面的"] } }));
    assert!(idle(&mut desk));
    let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    assert!(row.get("adding").is_none() && row.get("queue").is_none(), "{row}");
    let kept = desk.ask("sessions.get", json!({ "id": id })).unwrap().to_string();
    assert!(!kept.contains("补充的") && !kept.contains("后面的"), "{kept}");
    // 没排着的：回话和以前一样
    say(&mut desk, &busy("20"), "queue");
    assert_eq!(desk.ask("sessions.stop", json!({ "id": id })).unwrap(), json!({ "stopping": true }));
}

/// 子智能体用哪个模型：和对话一样、固定某个、按活挑；想多深按派活时说的定。收它们结果的那一轮还是对话自己选的
#[test]
fn helpers_get_the_model_that_fits_the_work() {
    let (work, home) = scratch("staff");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let engine = |id: &str, host: &str, tier: &str| json!({ "id": id, "title": id, "baseURL": format!("http://{host}:{}/v1", model.port), "model": format!("{id}-1"), "apiKeySecret": "none", "tier": tier, "thinking": "effort" });
    let engines = [engine("big", "127.0.0.1", "strong"), engine("small", "localhost", "fast")];
    std::fs::write(home.join("config.json"), json!({ "defaultEngine": "big", "engines": engines }).to_string()).unwrap();
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
    });
    let sent = || -> Vec<Value> {
        let all = std::fs::read_to_string(&log).unwrap_or_default();
        all.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    };
    // 派几样活，等结果都收回来；回：每样活用的哪个、想多深，再加主智能体用过的
    let run = |desk: &mut Desk, tasks: Value| -> (Vec<String>, Vec<String>, Vec<Value>) {
        let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
        let from = sent().len();
        let words = format!("按活派活 {tasks}");
        let ask = json!({ "text": words, "kind": "user", "session": id, "engine": "big", "thinking": "high" });
        desk.ask("sense", ask).unwrap();
        let answer = |message: &Value, text: &str| {
            message["params"]["session"] == id.as_str()
                && message["params"]["type"] == "done"
                && message["params"]["data"]["answer"].as_str().is_some_and(|answer| answer.contains(text))
        };
        // 派完停下的那一轮说后面还有，收回来的那一轮不说：事情到这才完。机器慢时这一轮还没停就都交回来了，当场验收
        let more = |message: &Value| message["params"]["data"]["more"].clone();
        let mut over = desk.until("派完", |message| answer(message, "已在后台派出") || answer(message, "验收通过"));
        if answer(&over, "已在后台派出") {
            assert_eq!(more(&over), true);
            over = desk.until("收回来验收", |message| answer(message, "验收通过"));
        }
        assert!(more(&over).is_null());
        desk.events.clear();
        let how =
            |request: &Value| format!("{} {}", request["model"].as_str().unwrap(), request["reasoning_effort"].as_str().unwrap_or("-"));
        let all: Vec<Value> = sent().split_off(from);
        let is_child = |request: &&Value| request["messages"][0]["content"].as_str().is_some_and(|text| text.contains("临时子 Agent「"));
        let children = tasks.as_array().unwrap().iter().map(|task| {
            let task = task["task"].as_str().unwrap();
            how(all
                .iter()
                .filter(is_child)
                .find(|request| request["messages"][1]["content"].as_str().is_some_and(|text| text.trim_start().starts_with(task)))
                .unwrap_or_else(|| panic!("没派：{task}")))
        });
        let mine: Vec<String> = all.iter().filter(|request| !is_child(request)).map(how).collect();
        (children.collect(), mine, all)
    };
    let three = json!([{ "task": "子任务一", "work": "look" }, { "task": "子任务二", "work": "hard" }, { "task": "子任务三" }]);
    let (children, mine, _) = run(&mut desk, three.clone());
    assert_eq!(children, ["big-1 low", "big-1 high", "big-1 medium"]);
    assert!(mine.len() >= 2 && mine.iter().all(|how| how == "big-1 high"), "{mine:?}");
    let listed = desk.ask("models.list", json!({ "details": true })).unwrap();
    assert_eq!(listed["agents"], "", "{listed}");
    // 固定一个：主智能体收结果时不跟着换
    desk.ask("models.agents", json!({ "id": "small" })).unwrap();
    let (children, mine, all) = run(&mut desk, three.clone());
    assert_eq!(children, ["small-1 low", "small-1 high", "small-1 medium"]);
    assert!(mine.iter().all(|how| how == "big-1 high"), "{mine:?}");
    assert!(!all[0]["tools"].to_string().contains("可用的大脑"));
    // 按活挑：没说的跟对话，也能点名
    desk.ask("models.agents", json!({ "id": "auto" })).unwrap();
    let named = json!([{ "task": "子任务一", "work": "look" }, { "task": "子任务二", "work": "hard" }, { "task": "子任务三" }, { "task": "子任务四", "work": "hard", "engine": "small" }]);
    let (children, mine, all) = run(&mut desk, named);
    assert_eq!(children, ["small-1 low", "big-1 high", "big-1 medium", "small-1 high"]);
    assert!(mine.iter().all(|how| how == "big-1 high"), "{mine:?}");
    let tools = all[0]["tools"].to_string();
    assert!(["可用的大脑", "small（", "engine?, "].iter().all(|part| tools.contains(part)), "{tools}");
    assert_eq!(desk.ask("models.list", json!({ "details": true })).unwrap()["agents"], "auto");
    assert!(desk.ask("models.agents", json!({ "id": "没有的" })).is_err());
}

/// 额度用完：换一个能用的接着做，做过的不重做；设成等的就等，充了值、叫现在再试、改选了模型都不用等到点
#[test]
fn a_used_up_model_steps_aside() {
    let (work, home) = scratch("used-up");
    let log = home.join("requests.jsonl");
    let mut model = fake_model(&log);
    let engine = |id: &str, host: &str, name: &str| json!({ "id": id, "title": id, "baseURL": format!("http://{host}:{}/v1", model.port), "model": name, "apiKeySecret": "none" });
    let engines = [engine("main", "127.0.0.1", "used-up"), engine("other", "localhost", "spare")];
    std::fs::write(home.join("config.json"), json!({ "defaultEngine": "main", "engines": engines }).to_string()).unwrap();
    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL");
    });
    let id = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let charged = std::path::PathBuf::from(format!("{}.charged", log.display()));
    let models = || -> Vec<String> {
        let sent = std::fs::read_to_string(&log).unwrap_or_default();
        sent.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()?["model"].as_str().map(str::to_string)).collect()
    };
    let notices = |desk: &mut Desk| -> String {
        let all =
            desk.events.iter().filter(|message| message["params"]["type"] == "notice").map(|message| message["params"]["data"].to_string());
        let all = all.collect::<Vec<_>>().join("\n");
        desk.events.clear();
        all
    };
    // 做到一半用完了：换一个接着做，前面那步不重做
    std::fs::write(&charged, "").unwrap();
    let step = format!(r#"调用工具 run_shell 参数 {{"command":"rm '{}'"}}"#, charged.display().to_string().replace('\\', "/"));
    let done = desk.say(&id, &step);
    assert!(done["error"].is_null() && !charged.exists(), "{done}");
    assert_eq!(models(), ["used-up", "used-up", "spare"]);
    let said = notices(&mut desk);
    assert!(said.contains("used-up 额度用完（约 ") && said.contains("换成 spare 接着做"), "{said}");
    let history = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    assert_eq!(history["history"].as_array().unwrap().iter().filter(|message| message["role"] == "tool").count(), 1, "{history}");
    assert!(history.to_string().contains(r#""model":"spare""#), "这一轮算在换上的那个头上：{history}");
    let listed = desk.ask("models.list", json!({ "details": true })).unwrap();
    assert_eq!((&listed["models"][0]["standin"]["id"], &listed["models"][1]["standin"]), (&json!("other"), &Value::Null), "{listed}");
    // 还没恢复：下一轮一上来就用换上的，恢复了用回来
    desk.say(&id, "只聊天");
    assert_eq!(models()[3..], ["spare"]);
    assert!(notices(&mut desk).contains("这一轮先用 spare"));
    // 换上的也用不了：再换一个；都用不了才等
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(home.join("config.json")).unwrap()).unwrap();
    let locked = json!({ "id": "locked", "title": "l", "baseURL": format!("http://127.0.0.1:{}/v1/", model.port), "model": "locked", "billing": "plan", "apiKeySecret": "LOCKED" });
    config["engines"].as_array_mut().unwrap().push(locked);
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    std::fs::write(home.join("secrets.json"), r#"{"LOCKED": "k"}"#).unwrap();
    desk.say(&id, "只聊天");
    assert_eq!(models()[4..], ["locked", "spare"]);
    let said = notices(&mut desk);
    assert!(said.contains("这一轮先用 locked") && said.contains("locked 用不了（") && said.contains("换成 spare 接着做"), "{said}");
    desk.say(&id, "只聊天");
    assert_eq!(models()[6..], ["spare"], "刚试过用不了的先不换到它");
    desk.ask("models.remove", json!({ "id": "locked" })).unwrap();
    // 设成等：不换了
    desk.ask("models.fallback", json!({ "mode": "wait" })).unwrap();
    assert_eq!(desk.ask("models.list", json!({ "details": true })).unwrap()["fallback"], "wait");
    let waits = |message: &Value| message["params"]["data"]["quota"].is_object();
    let start = |desk: &mut Desk| {
        desk.ask("sense", json!({ "text": "只聊天", "kind": "user", "session": id })).unwrap();
        if !desk.events.iter().any(waits) {
            desk.until("说在等额度", waits);
        }
        desk.events.clear();
    };
    let ends = |message: &Value| message["params"]["type"] == "done";
    start(&mut desk);
    // 充了值，叫现在再试
    std::fs::write(&charged, "").unwrap();
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], true);
    if !desk.events.iter().any(ends) {
        desk.until("做完", ends);
    }
    assert_eq!(models()[7..], ["used-up", "used-up"]);
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id })).unwrap()["retrying"], false, "没有在等的");
    // 等着时改选了别的
    std::fs::remove_file(&charged).unwrap();
    start(&mut desk);
    desk.ask("sessions.prefs", json!({ "id": id, "engine": "other" })).unwrap();
    if !desk.events.iter().any(ends) {
        desk.until("做完", ends);
    }
    assert_eq!(models()[9..], ["used-up", "spare"]);
    assert!(notices(&mut desk).contains("改用 spare 接着做"));
    // 顶上去的也用完了、没有别的能换：等的是原来那个
    desk.ask("sessions.prefs", json!({ "id": id, "engine": "main" })).unwrap();
    desk.ask("models.fallback", json!({ "mode": "switch" })).unwrap();
    desk.ask(
        "models.save",
        json!({ "id": "other", "title": "other", "baseURL": format!("http://localhost:{}/v1", model.port), "model": "used-up-too" }),
    )
    .unwrap();
    start(&mut desk);
    assert_eq!(models()[11..], ["used-up-too", "used-up"], "上一轮就知道 used-up 用完了，直接用顶上的");
    std::fs::write(&charged, "").unwrap();
    desk.ask("sessions.retry", json!({ "id": id })).unwrap();
    if !desk.events.iter().any(ends) {
        desk.until("做完", ends);
    }
    assert_eq!(models()[13..], ["used-up"]);
    std::fs::remove_file(&charged).unwrap();
    std::fs::remove_file(home.join("service-usage.json")).unwrap();
    desk.ask(
        "models.save",
        json!({ "id": "other", "title": "other", "baseURL": format!("http://localhost:{}/v1", model.port), "model": "spare" }),
    )
    .unwrap();
    // 不许自动换上的不换；又许了，等着的马上换
    desk.ask("sessions.prefs", json!({ "id": id, "engine": "main" })).unwrap();
    desk.ask("models.fallback", json!({ "mode": "switch", "id": "other", "auto": false })).unwrap();
    let listed = desk.ask("models.list", json!({ "details": true })).unwrap();
    assert_eq!(
        (&listed["fallback"], &listed["models"][0]["auto"], &listed["models"][1]["auto"]),
        (&json!("switch"), &json!(true), &json!(false))
    );
    start(&mut desk);
    desk.ask("models.fallback", json!({ "id": "other", "auto": true })).unwrap();
    if !desk.events.iter().any(ends) {
        desk.until("做完", ends);
    }
    assert_eq!(models()[14..], ["used-up", "spare"]);
    // 顶上来的断网了：不算它用不了，通了接着用它
    model.cut();
    desk.events.clear();
    desk.ask("sense", json!({ "session": id, "text": "只聊天", "kind": "user" })).unwrap();
    desk.next("说没网", |message| message["params"]["data"]["quota"]["kind"] == "network");
    model.back(&log);
    desk.next("做完", ends);
    assert_eq!(models()[16..], ["spare"]);
    assert!(desk.ask("models.fallback", json!({ "mode": "别的" })).is_err());
    // 改选的和用完的是同一家（同一个地址、密钥）：也马上试，有的服务每个模型各算各的
    let sister = json!({ "title": "sister", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "sister" });
    let sister = desk.ask("models.save", sister).unwrap()["id"].clone();
    desk.ask("models.fallback", json!({ "mode": "wait" })).unwrap();
    std::fs::remove_file(home.join("service-usage.json")).unwrap();
    start(&mut desk);
    desk.ask("sessions.prefs", json!({ "id": id, "engine": sister })).unwrap();
    desk.next("同一家的接着做完", ends);
    assert_eq!(models()[17..], ["used-up", "sister"]);
    // 用哪个不记在会话上的（助手）：直接叫它换成哪个；说的就是在等的这个，接着等
    desk.ask("sessions.prefs", json!({ "id": id, "engine": "main" })).unwrap();
    start(&mut desk);
    assert_eq!(desk.ask("sessions.retry", json!({ "id": id, "engine": "main" })).unwrap()["retrying"], true);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(models()[19..], ["used-up"]);
    desk.ask("sessions.retry", json!({ "id": id, "engine": "other" })).unwrap();
    desk.next("换成它做完", ends);
    assert_eq!(models()[20..], ["spare"]);
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": id })).unwrap()["engine"], "main", "没改会话上选的");
}

#[test]
fn tools_and_memories_are_managed_from_the_desktop() {
    let (work, home) = scratch("settings");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let mut desk = Desk::attach(&home, model.port, &work);
    let servers = |desk: &mut Desk| desk.ask("tools.list", json!({})).unwrap()["mcp"]["servers"].clone();
    let limb = fake("limb.py");
    let command = format!("TOKEN=a=b {} \"{}\"", python(), limb.display());
    // 三种写法；名字没给就照包名、网址起
    assert_eq!(desk.ask("mcp.add", json!({ "name": "fake", "what": command })).unwrap()["names"], json!(["fake"]));
    assert_eq!(desk.ask("mcp.add", json!({ "what": "https://mcp.example.com/mcp" })).unwrap()["names"], json!(["example"]));
    assert_eq!(
        desk.ask("mcp.add", json!({ "what": "npx -y @modelcontextprotocol/server-files@latest /tmp" })).unwrap()["names"],
        json!(["files"])
    );
    let pasted = r#"{ "mcpServers": { "one": { "command": "a" }, "two": { "url": "http://127.0.0.1:1/" } } }"#;
    assert_eq!(desk.ask("mcp.add", json!({ "what": pasted })).unwrap()["names"], json!(["one", "two"]));
    assert_eq!(desk.ask("mcp.add", json!({ "what": r#""three": { "command": "c" }, "# })).unwrap()["names"], json!(["three"]));
    for bad in ["{}", "{", r#"{"a": 1}"#, "K=v"] {
        assert!(desk.ask("mcp.add", json!({ "name": "x", "what": bad })).is_err(), "{bad}");
    }
    assert!(desk.ask("mcp.add", json!({ "name": "fake", "what": "b" })).is_err(), "同名的不能悄悄盖掉");
    let have = servers(&mut desk);
    assert_eq!(
        (&have["fake"]["env"]["TOKEN"], &have["files"]["args"][1]),
        (&json!("a=b"), &json!("@modelcontextprotocol/server-files@latest"))
    );
    assert!(desk.ask("mcp.check", json!({ "name": "fake" })).unwrap()["tools"].as_u64().unwrap() > 0);
    assert!(desk.ask("mcp.check", json!({ "name": "two" })).is_err());
    // 它的工具：标着只读的认得出来；信任了不用重连，还是知道有哪些
    desk.ask("mcp.trust", json!({ "name": "fake", "on": true })).unwrap();
    let all = desk.ask("tools.list", json!({})).unwrap();
    let echo = all["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "fake__echo").unwrap();
    assert_eq!((&echo["group"], &echo["readOnly"]), (&json!("mcp:fake"), &json!(true)));
    assert_eq!((&all["mcp"]["servers"]["fake"]["autoApprove"], &all["mcp"]["trusts"]), (&json!(true), &json!(true)));
    desk.ask("mcp.trust", json!({ "name": "fake", "on": false })).unwrap();
    assert!(servers(&mut desk)["fake"]["autoApprove"].is_null());
    desk.ask("mcp.switch", json!({ "name": "fake", "on": false })).unwrap();
    assert_eq!(servers(&mut desk)["fake"]["disabled"], true);
    assert!(desk.ask("mcp.check", json!({ "name": "fake" })).is_err());
    desk.ask("mcp.switch", json!({ "name": "fake", "on": true })).unwrap();
    assert!(servers(&mut desk)["fake"]["disabled"].is_null());
    // 改：整段换掉、开关照旧、能改名；写错了什么都不动
    desk.ask("mcp.switch", json!({ "name": "three", "on": false })).unwrap();
    let edited =
        desk.ask("mcp.edit", json!({ "old": "three", "name": "four", "what": r#"{ "command": "d", "autoApprove": true }"# })).unwrap();
    let have = servers(&mut desk);
    assert_eq!((&edited["names"], have["three"].is_null()), (&json!(["four"]), true));
    assert_eq!(
        (&have["four"]["command"], &have["four"]["autoApprove"], &have["four"]["disabled"]),
        (&json!("d"), &json!(true), &json!(true))
    );
    for (name, what) in [("four", "{"), ("four", "{}"), ("four", pasted), ("fake", r#"{ "command": "e" }"#)] {
        assert!(desk.ask("mcp.edit", json!({ "old": "four", "name": name, "what": what })).is_err(), "{name} {what}");
    }
    assert_eq!(servers(&mut desk), have);
    assert!(desk.ask("mcp.edit", json!({ "old": "没有", "what": "a" })).is_err());
    desk.ask("mcp.remove", json!({ "name": "two" })).unwrap();
    assert!(servers(&mut desk)["two"].is_null() && desk.ask("mcp.remove", json!({ "name": "two" })).is_err());

    // 关掉的工具下一轮不给模型
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e91";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let given = |log: &Path| {
        let last = std::fs::read_to_string(log).unwrap().lines().last().unwrap().to_string();
        last.contains(r#""name": "write_file""#) || last.contains(r#""name":"write_file""#)
    };
    desk.say(id, "只聊天");
    assert!(given(&log));
    desk.ask("tools.switch", json!({ "name": "write_file", "on": false })).unwrap();
    desk.say(id, "只聊天");
    assert!(!given(&log));
    desk.ask("tools.switch", json!({ "names": ["write_file", "edit_file"], "on": false })).unwrap();
    assert_eq!(desk.ask("tools.list", json!({})).unwrap()["disabled"], json!(["write_file", "edit_file"]));
    desk.ask("tools.switch", json!({ "names": ["write_file", "edit_file"], "on": true })).unwrap();
    assert_eq!(desk.ask("tools.list", json!({})).unwrap()["disabled"], json!([]));

    let kept = desk.ask("memory.add", json!({ "text": "提交不加署名" })).unwrap();
    desk.ask("memory.set", json!({ "id": kept["id"], "pinned": true })).unwrap();
    let list = desk.ask("memory.list", json!({ "query": "署名" })).unwrap();
    assert_eq!((list["total"].as_u64(), &list["items"][0]["pinned"], &list["items"][0]["source"]), (Some(1), &json!(true), &json!("user")));
    assert!(list["items"][0]["rule"].is_null());
    desk.ask("memory.set", json!({ "id": kept["id"], "text": "提交不要加署名" })).unwrap();
    assert_eq!(desk.ask("memory.list", json!({})).unwrap()["items"][0]["rule"], true);
    desk.ask("memory.remove", json!({ "id": kept["id"] })).unwrap();
    // 子智能体、命令：存好了打「/」就有
    desk.ask("defs.save", json!({ "kind": "command", "name": "看看", "body": "看 $1" })).unwrap();
    let typed = desk.ask("commands.list", json!({})).unwrap();
    assert!(typed.as_array().unwrap().iter().any(|c| c["name"] == "看看" && c["kind"] == "command"));
    assert_eq!(desk.ask("defs.list", json!({})).unwrap()["commands"][0]["source"], "我的");
    desk.ask("defs.remove", json!({ "kind": "command", "name": "看看" })).unwrap();
    assert!(desk.ask("defs.get", json!({ "kind": "command", "name": "看看" })).is_err());
    assert_eq!(desk.ask("memory.list", json!({})).unwrap()["total"], 0);
}

#[test]
fn other_tools_can_be_imported() {
    let (work, home) = scratch("import");
    let model = fake_model(&home.join("requests.jsonl"));
    let theirs = home.join("theirs");
    let put = |path: &str, text: &str| {
        let path = theirs.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    put(".claude/CLAUDE.md", "# 提交\n- 用中文\n- 不加署名\n");
    put(
        ".claude.json",
        r#"{"projects": {"/w/a.b": {"mcpServers": {"db": {"command": "npx", "args": ["db"], "env": {"DB_KEY": "k-9"}}}}}}"#,
    );
    put(".claude/projects/-w-a-b/memory/MEMORY.md", "- 目录");
    put(".claude/projects/-w-a-b/memory/x.md", &format!("---\ndescription: 端口是 8080\ntype: project\n---\n{}", "长".repeat(300)));
    put(".claude/projects/-elsewhere/memory/y.md", "---\ntype: project\n---\n不知道是哪个项目的");
    put(".codex/config.toml", "[mcp_servers.docs]\nurl = \"https://d.com/mcp?key=s3\"\n");
    put(".codex/skills/release/SKILL.md", "---\nname: release\ndescription: 发版\n---\n照着做");
    put(".codex/skills/release/scripts/a.sh", "echo a");
    put(".hermes/memories/USER.md", "叫 Jack\n§\n用 Mac");

    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        for name in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "HERMES_HOME"] {
            command.env_remove(name);
        }
        command.env("HOME", &theirs).env("USERPROFILE", &theirs).env("LOCALAPPDATA", theirs.join("none"));
        #[cfg(windows)]
        command.env("HERMES_HOME", theirs.join(".hermes"));
    });
    let found = desk.ask("import.list", json!({})).unwrap()["items"].clone();
    // 自己找的那次：链到桌面的不碰（Mac），人点的照列
    #[cfg(target_os = "macos")]
    {
        put("Desktop/站/z.md", "---\ntype: user\n---\n桌面上的");
        std::fs::create_dir_all(theirs.join(".claude/projects/-desk")).unwrap();
        std::os::unix::fs::symlink(theirs.join("Desktop/站"), theirs.join(".claude/projects/-desk/memory")).unwrap();
        let count =
            |desk: &mut Desk, quiet: bool| desk.ask("import.list", json!({ "quiet": quiet })).unwrap()["items"].as_array().unwrap().len();
        assert_eq!((count(&mut desk, true), count(&mut desk, false)), (8, 9));
        std::fs::remove_file(theirs.join(".claude/projects/-desk/memory")).unwrap();
    }
    let found = found.as_array().unwrap();
    let of = |from: &str, kind: &str| found.iter().filter(|item| item["from"] == from && item["kind"] == kind).count();
    assert_eq!((of("Claude Code", "memory"), of("Claude Code", "mcp")), (3, 1), "{found:#?}");
    assert_eq!((of("Codex", "mcp"), of("Codex", "skill"), of("Hermes", "memory"), found.len()), (1, 1, 2, 8));
    // 密钥不给出来
    let all = json!(found).to_string();
    assert!(!all.contains("k-9") && !all.contains("s3"), "{all}");

    let ids: Vec<&Value> = found.iter().filter(|item| item["text"] != "用 Mac").map(|item| &item["id"]).collect();
    let done = desk.ask("import.take", json!({ "ids": ids })).unwrap();
    assert_eq!(done, json!({ "memory": 4, "mcp": 2, "skill": 1, "failed": [] }));
    let left = desk.ask("import.list", json!({})).unwrap()["items"].clone();
    assert_eq!((left.as_array().unwrap().len(), &left[0]["text"]), (1, &json!("用 Mac")));
    let memories = desk.ask("memory.list", json!({ "query": "8080" })).unwrap();
    let one = &memories["items"][0];
    assert_eq!((&one["project"], &one["kind"], &one["source"]), (&json!("/w/a.b"), &json!("fact"), &json!("import:Claude Code")));
    assert!(one["text"].as_str().unwrap().starts_with("端口是 8080（全文："));
    assert!(home.join("skills/release/scripts/a.sh").is_file());
    let servers: Value = serde_json::from_str(&std::fs::read_to_string(home.join("mcp.json")).unwrap()).unwrap();
    assert_eq!(servers["mcpServers"]["db"]["env"]["DB_KEY"], "k-9");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(home.join("mcp.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

/// 从 Friday 搬：对话、模型、在线服务、记忆、MCP 服务、插件；搬完再搬没有新的，在 Friday 里接着聊的接得上
#[test]
fn friday_can_be_moved_in() {
    let (work, home) = scratch("from-friday");
    let model = fake_model(&home.join("requests.jsonl"));
    let friday = home.join("friday-data");
    let put = |path: &str, text: &str| {
        let path = friday.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/friday");
    std::fs::create_dir_all(&friday).unwrap();
    for name in ["memory.db", "memory.db-wal"] {
        std::fs::copy(here.join(name), friday.join(name)).unwrap();
    }
    let url = format!("http://127.0.0.1:{}/v1", model.port);
    put(
        "engines.json",
        &json!([
            { "id": "E1", "title": "深度", "baseURL": url, "model": "d-pro", "apiKeySecret": "D_KEY", "supportsVision": false, "visionChecked": format!("{url}|d-pro") },
            { "id": "E2", "title": "本机的", "baseURL": "http://127.0.0.1:9/v1", "model": "q", "apiKeySecret": "none" },
            { "id": "E3", "title": "本地模型", "baseURL": "power://llm", "model": "x", "apiKeySecret": "none" },
            { "id": "E4", "title": "关着的", "baseURL": "https://api.e.example/v1", "model": "e", "apiKeySecret": "D_KEY", "disabled": true },
        ])
        .to_string(),
    );
    put(
        "settings.ini",
        "[General]\ndefaultEngineID=E1\ndefaultPermissionMode=full\nuserStopsOff=money, handsOn, 没有的\nconfirmPaidCalls=true\nquotaFallback=switch\n\
         disabledTools=run_shell\ndisallowedSubAgentEngines=E1, E3, E4\nsubAgentEngineID=E2\ncolorTheme=sage\nworkingDirectory=/w\n\n[voiceMode]\npatience=2\n",
    );
    put("secrets.json", r#"{ "D_KEY": "k-d-1", "ARK_API_KEY": "k-ark-2", "DB_KEY": "k-db-3" }"#);
    put(
        "capabilities.json",
        &json!({ "entries": [{ "id": "ark", "type": "volcengineArk", "title": "方舟", "enabled": true, "options": {} }] }).to_string(),
    );
    put(
        "mcp.json",
        r#"{ "mcpServers": { "docs": { "command": "npx", "args": ["docs"], "env": { "K": "${secret:DB_KEY}" } }, "它的": { "command": "x", "fridayPlugin": "p" } } }"#,
    );
    put("Plugins/plugins.json", r#"{ "plugins": [{ "name": "p", "version": "1", "enabled": true }] }"#);
    put("Plugins/p/.claude-plugin/plugin.json", r#"{ "name": "p", "description": "试的插件" }"#);
    put("Media/M1/图 一.png", "图");
    put("Media/M2/画的.png", "画");
    put("Media/M3/说的.mp3", "声");
    let block = |kind: &str, value: Value| json!({ "id": "B", "kind": { kind: { "_0": value } } });
    let tool = |id: &str, name: &str, more: Value| {
        let mut one = json!({ "id": id, "name": name, "arguments": "{\"path\":\"a.txt\"}", "status": "succeeded", "result": "好了" });
        one.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        block("tool", one)
    };
    let one = |id: &str, role: &str, parent: Value, blocks: Value| {
        let mut one = json!({ "id": id, "role": role, "blocks": blocks, "createdAt": "2026-10-01T02:00:00Z" });
        if !parent.is_null() {
            one["parentID"] = parent;
        }
        one
    };
    let mut answer = one(
        "N2",
        "assistant",
        json!("N1"),
        json!([
            block("thinking", json!("先看看")),
            block("text", json!("我来改")),
            tool(
                "T1",
                "edit_file",
                json!({ "linesAdded": 3, "linesRemoved": 1, "modelResult": "改好了，给模型看的",
                    "media": [{ "kind": "audio", "relativePath": "M3/说的.mp3", "fileName": "说的.mp3" }] })
            ),
            tool("T2", "run_shell", json!({ "status": "denied", "result": "不许删" })),
            tool(
                "T3",
                "generate_image",
                json!({ "arguments": "", "media": [{ "kind": "image", "relativePath": "M2/画的.png", "fileName": "画的.png" }] })
            ),
            block("text", json!("都好了")),
        ]),
    );
    answer["stats"] =
        json!({ "tokensPerSecond": 50.0, "tokenCount": 100, "promptTokenCount": 2000, "firstTokenSeconds": 0.5, "engineName": "d-pro" });
    let mut typed = one("N3", "user", json!("N2"), json!([block("text", json!("/看看 甲"))]));
    typed["commandPrompt"] = json!("把甲看一遍");
    let mut broken = one("N4", "assistant", json!("N3"), json!([]));
    broken["error"] = json!("接口没回");
    let elsewhere = one(
        "N5",
        "assistant",
        json!("N4"),
        json!([
            block("text", json!("开头")),
            tool("X1", "Bash", json!({ "external": true, "result": "ls 的结果" })),
            block("text", json!("结尾"))
        ]),
    );
    let image = json!({ "kind": "image", "relativePath": "M1/图 一.png", "fileName": "图 一.png" });
    let outside = json!({ "kind": "file", "relativePath": "../secrets.json", "fileName": "x" });
    let ids = [
        "0B66E59B-3C70-44B7-84DA-6B3664E1ABF5",
        "4E05F9E2-DD96-488F-BB95-F50FE960C854",
        "6BF903CD-0660-449E-B2A9-2CAD04154DA2",
        "7C1F5B0A-52D6-4F0B-9C8C-6A1A3B7C9D10",
    ];
    let mut talks = json!([
        { "id": ids[0], "title": "改配置", "createdAt": "2026-10-01T02:00:00Z", "updatedAt": "2026-10-01T02:15:00Z", "workingDirectory": work, "pinned": true,
          "engineID": "E1", "permissionMode": "full", "thinking": "high", "selectedChildren": { "00000000-0000-0000-0000-000000000000": "N1" },
          "nodes": [one("N1", "user", Value::Null, json!([block("media", image), block("media", outside), block("text", json!("改一下配置"))])),
                    answer, typed, broken, elsewhere, one("N9", "user", Value::Null, json!([block("text", json!("另一支"))]))] },
        // 以前的写法：一条接一条，日期是秒数，没选过目录，没起名
        { "id": ids[1], "title": "新对话", "updatedAt": 800_000_000.0, "messages": [one("O1", "user", Value::Null, json!([block("text", json!("在家里问的"))]))] },
        { "id": ids[3], "title": "目录没了的", "updatedAt": 700_000_000.0, "workingDirectory": "/早就/没了", "messages": [one("G1", "user", Value::Null, json!([block("text", json!("以前问的"))]))] },
        { "id": ids[2], "title": "只有草稿", "updatedAt": "2026-10-03T00:00:00Z", "nodes": [], "draft": "没发" },
    ]);
    put("conversations.json", &talks.to_string());
    let before: Vec<_> =
        ["conversations.json", "secrets.json", "engines.json"].map(|name| std::fs::read(friday.join(name)).unwrap()).to_vec();

    let mut desk = Desk::attach_with(&home, model.port, &work, |command| {
        command.env("FRIDAY_DATA_DIR", &friday).env("CLAUDE_CONFIG_DIR", home.join("none")).env("CODEX_HOME", home.join("none"));
        command.env("HERMES_HOME", home.join("none")).env("HOME", &home).env("USERPROFILE", &home);
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL").env_remove("EDITH_API_KEY");
    });
    let list = |desk: &mut Desk| {
        let all = desk.ask("import.list", json!({ "quiet": true })).unwrap()["items"].clone();
        let all: Vec<Value> = all.as_array().unwrap().iter().filter(|item| item["from"] == "Friday").cloned().collect();
        all
    };
    // 归 edith-friday 搬的（定时任务、助手……）在哪：助手的在旁边单独一处，没有就在数据目录里
    let mut places = || desk.ask("import.list", json!({ "quiet": true })).unwrap()["friday"].clone();
    assert_eq!(
        places(),
        json!({ "data": friday, "assistant": friday.join("Assistant"), "prefs": { "colorTheme": "sage", "voiceMode.patience": 2 } })
    );
    let beside = home.join("Friday-Assistant").join("Assistant");
    std::fs::create_dir_all(&beside).unwrap();
    assert_eq!(places()["assistant"], json!(beside));
    let found = list(&mut desk);
    let of = |kind: &str| found.iter().filter(|item| item["kind"] == kind).map(|item| item["name"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!((of("session"), of("model")), (vec!["改配置", "新对话", "目录没了的"], vec!["深度", "本机的"]));
    assert_eq!((of("service"), of("mcp"), of("plugin"), of("memory").len()), (vec!["方舟"], vec!["docs"], vec!["p"], 82));
    assert_eq!(of("secret"), ["DB_KEY"]);
    let set = |all: &[Value]| -> Vec<(String, String)> {
        let text = |one: &Value, key: &str| one[key].as_str().unwrap().to_string();
        all.iter().filter(|one| one["kind"] == "setting").map(|one| (text(one, "name"), text(one, "text"))).collect()
    };
    let want = [
        ("哪些事停下来交给你", "不停：花钱（付费、充值）、只有你亲手才能验证的"),
        ("用按量计费的生图、生视频前先问", "开"),
        ("关掉的工具", "run_shell"),
        ("子智能体不用哪些模型", "2 个"),
        ("子智能体用哪个模型", "本机的"),
    ];
    assert_eq!(set(&found), want.map(|(name, text)| (name.to_string(), text.to_string())));
    // 模型还没搬：说到模型的两样搬不成，说清楚
    let engines: Vec<Value> =
        found.iter().filter(|one| one["name"].as_str().unwrap().starts_with("子智能体")).map(|one| one["id"].clone()).collect();
    let done = desk.ask("import.take", json!({ "ids": engines })).unwrap();
    assert_eq!((&done["setting"], done["failed"].as_array().unwrap().len()), (&json!(0), 2), "{done}");
    assert!(found.iter().any(|item| item["project"] == "/w/站点" && item["text"] == "端口用 8080"));
    assert!(!json!(found).to_string().contains("k-") && found[0]["text"].as_str().unwrap().starts_with("2026-"), "{:?}", found[0]);

    // 挑着搬：第 5 条记忆不要
    let ids_of = |all: &[Value]| all.iter().filter(|item| item["text"] != "第 5 条").map(|item| item["id"].clone()).collect::<Vec<_>>();
    let done = desk.ask("import.take", json!({ "ids": ids_of(&found) })).unwrap();
    assert_eq!(done["failed"], json!([]));
    for (kind, count) in
        [("session", 3), ("model", 2), ("service", 1), ("mcp", 1), ("plugin", 1), ("memory", 81), ("secret", 1), ("key", 0), ("setting", 5)]
    {
        assert_eq!(done[kind], count, "{kind} {done}");
    }
    let left = list(&mut desk);
    assert_eq!((left.len(), &left[0]["text"]), (1, &json!("第 5 条")));

    // 模型和默认的
    let models = desk.ask("models.list", json!({})).unwrap();
    let first = models["models"].as_array().unwrap().iter().find(|one| one["title"] == "深度").unwrap().clone();
    assert_eq!(models["default"], first["id"]);
    let config: Value = serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    assert!(config["engines"].as_array().unwrap().iter().any(|one| one["id"] == first["id"] && one["supportsVision"] == false));
    // 设置：说的模型换成这边的编号；「都不问」不带
    let at = |title: &str| models["models"].as_array().unwrap().iter().find(|one| one["title"] == title).unwrap()["id"].clone();
    assert_eq!(
        json!([
            config["userStopsOff"],
            config["confirmPaidCalls"],
            config["disabledTools"],
            config["disallowedSubAgentEngines"],
            config["subAgentEngineID"]
        ]),
        json!([["money", "handsOn"], true, ["run_shell"], [at("深度")], at("本机的")])
    );
    assert!(config["defaultPermissionMode"].is_null() && config["quotaFallback"].is_null(), "{config}");
    // 对话
    let id = ids[0].to_lowercase();
    let whole = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    let history = whole["history"].as_array().unwrap();
    let roles: Vec<&str> = history.iter().map(|one| one["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "tool", "tool", "assistant", "user", "assistant"], "{history:#?}");
    let asked = history[0]["content"].as_str().unwrap();
    let path = asked.strip_prefix("改一下配置\n\n（附件，在这台机器上：").and_then(|rest| rest.strip_suffix('）')).unwrap();
    assert!(path.starts_with(home.join("uploads").to_str().unwrap()) && std::fs::read_to_string(path).unwrap() == "图", "{path}");
    assert_eq!(
        (&history[1]["reasoning_content"], &history[1]["content"], history[1]["tool_calls"].as_array().unwrap().len()),
        (&json!("先看看"), &json!("我来改"), 3)
    );
    assert_eq!((&history[2]["content"], &history[3]["content"]), (&json!("改好了，给模型看的"), &json!("用户没批准。不许删")));
    assert_eq!(history[1]["tool_calls"][2]["function"]["arguments"], "{}");
    let drawn = history[5]["content"].as_str().unwrap();
    assert!(drawn.starts_with("![画的.png](") && drawn.ends_with("都好了"), "{drawn}");
    assert_eq!(
        (&history[5]["x_edith_steps"][0]["lines"], &history[5]["x_edith_steps"][1]["ok"]),
        (&json!({ "added": 3, "removed": 1 }), &json!(false))
    );
    let heard = history[5]["x_edith_steps"][0]["media"][0].as_str().unwrap();
    assert!(heard.ends_with("说的.mp3") && std::fs::read_to_string(heard).unwrap() == "声", "{heard}");
    assert!(history[5]["x_edith_steps"][2]["media"].is_null());
    assert_eq!(history[5]["x_edith_stats"]["turn"]["generateTime"], 2.0);
    // 出了错、一个字没回的记在问的那句上；Claude Code 跑的只显示
    assert_eq!((&history[6]["content"], &history[6]["x_edith_typed"]), (&json!("把甲看一遍"), &json!("/看看 甲")));
    assert_eq!(history[6]["x_edith_steps"][0]["error"], "接口没回");
    assert_eq!((&history[7]["content"], &history[7]["x_edith_tools"][0]["offset"]), (&json!("开头\n\n结尾"), &json!(2)));
    // 在哪个目录、置顶、时间、用哪个模型都照旧；「都不问」不带
    let all = desk.ask("sessions.list", json!({})).unwrap();
    let mine =
        all.as_array().unwrap_or_else(|| all["sessions"].as_array().unwrap()).iter().find(|one| one["id"] == id.as_str()).unwrap().clone();
    let updated = chrono::DateTime::parse_from_rfc3339(mine["updated"].as_str().unwrap()).unwrap().timestamp();
    assert_eq!((&mine["title"], updated), (&json!("改配置"), 1_790_820_900), "{mine}");
    let prefs = desk.ask("sessions.prefs", json!({ "id": id })).unwrap();
    assert_eq!((&prefs["engine"], &prefs["thinking"]), (&first["id"], &json!("high")), "{prefs}");
    assert_ne!(prefs["mode"], "full");

    // 在 Friday 里又聊了一句：接上；两边都聊过的不动
    talks[0]["nodes"].as_array_mut().unwrap().insert(5, one("N6", "user", json!("N5"), json!([block("text", json!("再来"))])));
    talks[0]["updatedAt"] = json!("2030-01-01T00:00:00Z");
    put("conversations.json", &talks.to_string());
    let again = list(&mut desk);
    assert_eq!((again.len(), &again[0]["kind"]), (2, &json!("session")));
    assert_eq!(desk.ask("import.take", json!({ "ids": [again[0]["id"]] })).unwrap()["session"], 1);
    let whole = desk.ask("sessions.get", json!({ "id": id })).unwrap();
    assert_eq!((whole["history"].as_array().unwrap().len(), &whole["history"][8]["content"]), (9, &json!("再来")));
    talks[0]["nodes"][5]["blocks"] = json!([block("text", json!("说的不是这句"))]);
    talks[0]["updatedAt"] = json!("2031-01-01T00:00:00Z");
    put("conversations.json", &talks.to_string());
    assert_eq!(list(&mut desk).len(), 1);
    // 这边改过的设置又不一样了：自己找的那次不列，自己来看的标出来、先不勾
    desk.ask("tools.switch", json!({ "name": "read_file", "on": false })).unwrap();
    assert!(set(&list(&mut desk)).is_empty());
    let all = desk.ask("import.list", json!({})).unwrap()["items"].as_array().unwrap().clone();
    let off = all.iter().find(|one| one["name"] == "关掉的工具").unwrap();
    assert_eq!((&off["careful"], &off["text"]), (&json!(true), &json!("run_shell")));
    desk.ask("tools.switch", json!({ "names": ["read_file"], "on": true })).unwrap();
    // Friday 的一个字没动
    let after: Vec<_> = ["secrets.json", "engines.json"].map(|name| std::fs::read(friday.join(name)).unwrap()).to_vec();
    assert_eq!(after, before[1..]);

    // 接着聊得下去：历史、密钥都用上了
    desk.say(&id, "只聊天");
    let sent = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert!(sent.lines().last().unwrap().contains("再来"), "{sent}");
    // 没选过目录的、目录早没了的在家目录
    for (id, title, said) in [(ids[1], "在家里问的", "在家里问的"), (ids[3], "目录没了的", "以前问的")] {
        let name = format!("{}.jsonl", id.to_lowercase());
        let files = std::fs::read_dir(home.join("projects")).unwrap().flatten().map(|project| project.path().join("sessions").join(&name));
        let text = std::fs::read_to_string(files.into_iter().find(|file| file.exists()).unwrap()).unwrap();
        let meta: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(std::fs::canonicalize(meta["cwd"].as_str().unwrap()).unwrap(), std::fs::canonicalize(&home).unwrap());
        assert!(text.contains(said) && text.contains(&format!(r#""title":"{title}""#)), "{text}");
    }
}

#[test]
fn a_running_sub_agent_can_be_told_more() {
    let (work, home) = scratch("tell");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e92";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.ask("sense", json!({ "text": "派活测试，慢一点", "session": id })).unwrap();
    // Windows arm64 的打包机上 PowerShell 头一次启动就要十几秒：和 until 一样给足
    let deadline = Instant::now() + Duration::from_secs(90);
    let agents = |desk: &mut Desk| desk.ask("agents.list", json!({ "session": id })).unwrap();
    let agent = loop {
        let now = agents(&mut desk);
        if now[0]["state"] == "running" {
            break now[0]["id"].clone();
        }
        assert!(Instant::now() < deadline, "没派出去：{now}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(desk.ask("agents.send", json!({ "id": agent, "text": "顺便看看乙" })).unwrap()["name"], "小助手");
    loop {
        let now = agents(&mut desk);
        if now[0]["reply"].as_str().unwrap_or_default().contains("看到补的话了") {
            // 用的哪个模型、到现在用了多少也报：至少两段请求（没补话的那段、看到补的话的那段）
            let usage = &now[0]["usage"];
            assert!(usage["model"].is_string() && usage["requests"].as_i64() >= Some(2), "{usage}");
            break;
        }
        assert!(Instant::now() < deadline, "没看到补的话：{}", now[0]["reply"]);
        std::thread::sleep(Duration::from_millis(50));
    }
    // 交回了的补不了
    assert!(desk.ask("agents.send", json!({ "id": agent, "text": "再看看" })).is_err());
}

/// 开一个网址，回 (跳去哪, 正文)
fn open(url: &str) -> (String, String) {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mut stream = std::net::TcpStream::connect(host).unwrap();
    write!(stream, "GET /{path} HTTP/1.0\r\nHost: {host}\r\n\r\n").unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    let to = head.lines().find_map(|line| line.strip_prefix("Location: ")).unwrap_or("").to_string();
    (to, body.to_string())
}

/// MCP 服务自己退出了：说清楚原因，下次用到重新起；卡死了：点停马上停，下次用到换一个新的
#[test]
fn a_broken_mcp_server_does_not_hold_the_session() {
    let (work, home) = scratch("mcp-broken");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.ask("mcp.add", json!({ "name": "s", "what": format!("{} \"{}\"", python(), fake("limb.py").display()) })).unwrap();
    desk.ask("mcp.check", json!({ "name": "s" })).unwrap();
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e93";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let mut echo = |text: &str, stop: bool| {
        let said = format!(r#"调用工具 s__echo 参数 {{"text":"{text}"}}"#);
        desk.ask("sense", json!({ "text": said, "kind": "user", "session": id, "mode": "full" })).unwrap();
        if stop {
            desk.until("调用开始", |m| m["params"]["type"] == "tool");
            std::thread::sleep(Duration::from_millis(300));
            desk.ask("sessions.stop", json!({ "id": id })).unwrap();
        }
        let result = desk.until("工具结果", |m| m["params"]["type"] == "result")["params"]["data"]["text"].as_str().unwrap().to_string();
        desk.until("这一轮完", |m| m["params"]["type"] == "done");
        result
    };
    let gone = echo("退出", false);
    assert!(gone.contains("已退出") && gone.contains("少了 API_KEY"), "{gone}");
    assert_eq!(echo("又好了", false), "四肢回声：又好了");
    let begun = Instant::now();
    assert!(echo("卡死", true).contains("停下了"));
    assert!(begun.elapsed() < Duration::from_secs(20));
    assert_eq!(echo("还能用", false), "四肢回声：还能用");
}

#[test]
fn signs_in_to_an_mcp_server() {
    let (work, home) = scratch("signin");
    let model = fake_model(&home.join("requests.jsonl"));
    let server = fake_server("signin.py", &[]);
    let at = |path: &str| format!("http://127.0.0.1:{}{path}", server.port);
    let mut desk = Desk::attach(&home, model.port, &work);
    desk.ask("mcp.add", json!({ "name": "s", "what": at("/mcp") })).unwrap();
    assert_eq!(desk.ask("mcp.check", json!({ "name": "s" })).unwrap_err()["message"], "要登录");
    let login = |desk: &mut Desk, redirect: &str| desk.ask("mcp.login", json!({ "name": "s", "redirect": redirect }));
    assert!(login(&mut desk, "https://evil.example/").is_err(), "只许跳回本机");
    let page = login(&mut desk, "http://127.0.0.1:4567/back").unwrap()["url"].as_str().unwrap().to_string();
    let (back, _) = open(&page);
    assert!(back.starts_with("http://127.0.0.1:4567/back?"), "{back}");
    let value = |key: &str| back.split(['?', '&']).find_map(|part| part.strip_prefix(key)).unwrap().to_string();
    let (code, state) = (value("code="), value("state="));
    assert!(desk.ask("mcp.login.finish", json!({ "state": "别人的", "code": code })).is_err());
    assert_eq!(desk.ask("mcp.login.finish", json!({ "state": state, "code": code })).unwrap()["names"], json!(["s"]));
    assert!(desk.ask("mcp.login.finish", json!({ "state": state, "code": code })).is_err(), "一次登录只用一回");
    assert_eq!(desk.ask("mcp.check", json!({ "name": "s" })).unwrap()["tools"], 1);
    // 令牌只有自己能读，不进配置、不回给界面
    let kept = std::fs::read_to_string(home.join("mcp-auth.json")).unwrap();
    let kept: Value = serde_json::from_str(&kept).unwrap();
    let token = kept[at("/mcp")]["access"].as_str().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(home.join("mcp-auth.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(!std::fs::read_to_string(home.join("mcp.json")).unwrap().contains(token));
    assert!(!desk.ask("tools.list", json!({})).unwrap().to_string().contains(token));
    // 令牌被作废：续一次接着用
    open(&at("/revoke"));
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e93";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == id;
    let said = r#"调用工具 load_tools 参数 {"names":["s"]}"#;
    for said in [said, "调用工具 s__whoami"] {
        desk.ask("sense", json!({ "text": said, "kind": "user", "session": id, "mode": "full" })).unwrap();
        desk.until("做完", done);
    }
    let stored = desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].to_string();
    assert!(stored.contains("登录的人"), "续了令牌没用上");
    assert_eq!(open(&at("/count")).1, "2", "登录一次、续一次");
    desk.ask("mcp.remove", json!({ "name": "s" })).unwrap();
    assert_eq!(std::fs::read_to_string(home.join("mcp-auth.json")).unwrap().trim(), "{}", "删掉服务，令牌也不留");
}

#[test]
fn a_quiet_connection_stays() {
    // 报令牌时的读超时是 10 秒：握完手要取消掉，不说话的界面不能被断开
    let (work, home) = scratch("quiet");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    std::thread::sleep(Duration::from_secs(12));
    assert!(desk.ask("models.list", json!({})).is_ok());
}

/// 主智能体派完活停下了、子智能体还在干：列表里写着还有几件没交回，界面据此标着；都交回了就没有
#[test]
fn the_list_tells_who_is_still_out() {
    let (work, home) = scratch("still-out");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e71";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "派活测试，慢一点");
    let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
    assert!(row["working"] == false && row["team"] == 1, "{row}");
    let last = desk.until("验收完", |message| message["params"]["type"] == "done" && message["params"]["session"] == id);
    assert!(last["params"]["data"]["answer"].as_str().unwrap().contains("验收通过"), "{last}");
    assert!(desk.ask("sessions.list", json!({})).unwrap()[0]["team"].is_null());

    // 这时候点停：它们停下，不因为「被停掉了」又把主智能体叫醒接着干；下一句说话时它看得到停在哪了
    desk.events.clear();
    desk.say(id, "派活测试，慢一点");
    desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    let since = std::time::Instant::now();
    while !desk.ask("sessions.list", json!({})).unwrap()[0]["team"].is_null() {
        assert!(since.elapsed() < Duration::from_secs(10), "没停下");
        std::thread::sleep(Duration::from_millis(50));
    }
    // 会叫醒的话，交回的那一下就开始了
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(desk.ask("sessions.list", json!({})).unwrap()[0]["working"], false);
    assert!(
        !desk
            .events
            .iter()
            .any(|message| message["params"]["type"] == "turn.started" && message["params"]["data"]["origin"]["kind"] == "agent"),
        "又自己干起来了"
    );
    desk.say(id, "只聊天");
    assert!(requests(&home).iter().any(|request| request.to_string().contains("被停掉了")));
}

/// 会话里开子会话、给别的会话发话：做完自动送回来；停下了的只记一笔，不又自己干起来；上级删了下面的还在
#[test]
fn a_session_opens_others_and_talks_to_them() {
    let (work, home) = scratch("between");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e72";
    // 标题只取前 40 字：别让标题里带上「调用工具」，假模型会当成对它说的
    let call = |tool: &str, arguments: Value| format!("{}调用工具 {tool} 参数 {arguments}", "，".repeat(40));
    let rows = |desk: &mut Desk| desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().clone();
    // 回话送到、看完了（可能塞进它正在做的那一轮，也可能另开一轮）
    let back = |desk: &mut Desk, said: &str| {
        let since = std::time::Instant::now();
        loop {
            let got = desk.ask("sessions.get", json!({ "id": id })).unwrap();
            let told = got["history"].as_array().unwrap().iter().rev().any(|message| {
                let text = message["content"].as_str().unwrap_or("");
                message["role"] == "user" && text.starts_with("[会话「小的」（") && text.contains(said)
            });
            if told && got["working"].is_null() {
                return desk.events.clear();
            }
            assert!(since.elapsed() < SLOW, "没送到：{got}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.ask("sessions.prefs", json!({ "id": id, "thinking": "low" })).unwrap();
    let opened = desk.ask("sense", json!({ "text": call("create_session", json!({ "message": "原样回答：七个", "title": "小的" })), "kind": "user", "session": id, "thinking": "low" }));
    opened.unwrap();
    back(&mut desk, "回话了]\n七个");
    let child = rows(&mut desk).into_iter().find(|row| row["parent"] == id).unwrap();
    let small = child["id"].as_str().unwrap().to_string();
    assert_eq!(
        (child["title"].as_str(), child["cwd"] == rows(&mut desk).iter().find(|row| row["id"] == id).unwrap()["cwd"]),
        (Some("小的"), true)
    );
    // 模式、档位跟着开它的那段，界面上看得到
    assert_eq!(desk.ask("sessions.prefs", json!({ "id": small })).unwrap()["thinking"], "low");
    let first = desk.ask("sessions.get", json!({ "id": small })).unwrap()["history"][0]["content"].as_str().unwrap().to_string();
    assert!(
        first.starts_with("（下面这段由会话「") && first.lines().next().unwrap().ends_with('）') && first.contains("）\n原样回答：七个"),
        "{first}"
    );

    desk.say(id, &call("send_to_session", json!({ "id": small[..8], "message": "原样回答：最大的是甲" })));
    back(&mut desk, "最大的是甲");
    let read = desk.say(id, &call("read_session", json!({ "id": small[..8] })))["answer"].as_str().unwrap().to_string();
    assert!(read.contains("共 2 轮") && read.contains("【回答】七个") && read.contains("【交来】（会话「"), "{read}");
    let listed = desk.say(id, &call("list_sessions", json!({})))["answer"].as_str().unwrap().to_string();
    assert!(listed.contains("（就是这段）") && listed.contains(&format!("\n  - {}「小的」 · 闲着", &small[..8])), "{listed}");

    // 话里 @ 了一段会话：头一次请求就带着发话、看会话的工具；标题里不写编号。别的会话发来的那行里也有编号，不算
    let own = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e74";
    desk.ask("sessions.create", json!({ "id": own, "cwd": work })).unwrap();
    desk.say(own, &format!("只聊天，问问会话「小的」（{}）", &small[..8]));
    assert_eq!(rows(&mut desk).iter().find(|row| row["id"] == own).unwrap()["title"], "只聊天，问问会话「小的」");
    let given = |mark: &str| {
        let request = requests(&home).into_iter().find(|request| request["messages"].to_string().contains(mark)).unwrap();
        let mut names: Vec<String> =
            request["tools"].as_array().unwrap().iter().map(|tool| tool["function"]["name"].as_str().unwrap().to_string()).collect();
        names.retain(|name| name.ends_with("_session") || name == "list_sessions");
        names
    };
    assert_eq!(
        (given("只聊天，问问"), given("传来，不是用户打的").len()),
        (vec!["send_to_session".to_string(), "read_session".to_string()], 0)
    );

    // 用户停下了下面那段：开它的只记一笔，不自己接着干。它停下来时说过后面还有（more），这时说一声到此为止（rest）
    let row = |desk: &mut Desk| rows(desk).into_iter().find(|row| row["id"] == id).unwrap();
    let sent = desk.say(id, &call("send_to_session", json!({ "id": small[..8], "message": "慢" })));
    assert_eq!((&sent["more"], &row(&mut desk)["more"]), (&json!(true), &json!(true)), "{sent}");
    desk.events.clear();
    desk.ask("sessions.stop", json!({ "id": small })).unwrap();
    desk.until("到此为止", |message| message["params"]["type"] == "rest" && message["params"]["session"] == id);
    assert!(desk.events.iter().any(|message| message["params"]["type"] == "changed" && message["params"]["data"]["what"] == "history"));
    assert!(row(&mut desk)["more"].is_null());
    std::thread::sleep(Duration::from_millis(300));
    assert!(rows(&mut desk).iter().all(|row| row["working"] == false));
    let history = desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().clone();
    assert!(history.last().unwrap()["content"].as_str().unwrap().contains("被停下了"), "{history:?}");
    // 停下的是在等的这段：下面那段接着做，它当场就到此为止，不挂到下面做完
    assert_eq!(desk.say(id, &call("send_to_session", json!({ "id": small[..8], "message": "慢很久" })))["more"], true);
    desk.events.clear();
    desk.ask("sessions.stop", json!({ "id": id })).unwrap();
    let rest = |message: &Value| message["params"]["type"] == "rest" && message["params"]["session"] == id;
    if !desk.events.iter().any(rest) {
        desk.until("当场到此为止", rest);
    }
    assert!(row(&mut desk)["more"].is_null() && rows(&mut desk).iter().any(|row| row["id"] == small.as_str() && row["working"] == true));
    desk.ask("sessions.stop", json!({ "id": small })).unwrap();

    // 不是主人的、藏起来的会话没有这几样
    let hidden = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e73";
    desk.ask("sessions.create", json!({ "id": hidden, "cwd": work, "owner": "#x" })).unwrap();
    assert!(desk.say(hidden, "调用工具 list_sessions")["answer"].as_str().unwrap().contains("用不了"));

    // 用户自己也能在一段下面开
    let own = desk.ask("sessions.create", json!({ "cwd": work, "parent": id })).unwrap();
    assert_eq!(own["parent"], id);
    assert!(desk.ask("sessions.create", json!({ "cwd": work, "parent": "7f0c2f4e-2b0a-4c7e-9d5e-000000000000" })).is_err());
    desk.ask("sessions.remove", json!({ "id": id })).unwrap();
    assert!(rows(&mut desk).iter().any(|row| row["id"] == small.as_str()));
}

/// 删掉一段还有子智能体在外面干的（助手清空说过的话也走这里）：它们停下，什么都不留——运行记录不又写回来，等批准的不再等
#[test]
fn a_removed_session_leaves_nothing_of_its_helpers() {
    let (work, home) = scratch("removed-helpers");
    let model = fake_model(&home.join("requests.jsonl"));
    let asks = |message: &Value| message["method"] == "approve";
    let mut desk = desk_that_asks(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e84";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work, "owner": "#assistant" })).unwrap();
    std::fs::write(work.join("旧的.txt"), "x").unwrap();
    let slow = json!({ "task": chore("子任务", &["sleep 30", "echo 不该跑 > 又干了.txt"]), "name": "慢的" });
    let nod = json!({ "task": chore("子任务", &[&remove("旧的.txt")]), "name": "清理的" });
    let tasks = json!([slow, nod]);
    desk.ask("sense", json!({ "session": id, "text": format!("按活派活 {tasks}"), "kind": "user", "mode": "auto" })).unwrap();
    desk.next("清理的来问", asks);
    desk.next("派完", done_in(id));
    assert!(wait_until(10, || desk.agent(id, "慢的")["steps"] == 1));
    let since = std::time::Instant::now();
    assert_eq!(desk.ask("sessions.remove", json!({ "id": id })).unwrap()["removed"], true);
    assert!(since.elapsed() < Duration::from_secs(8), "等命令自己跑完了：{:?}", since.elapsed());
    let left = |home: &Path| walk(home).into_iter().filter(|path| path.to_string_lossy().contains(id)).collect::<Vec<_>>();
    assert_eq!(left(&home), Vec::<std::path::PathBuf>::new());
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(left(&home), Vec::<std::path::PathBuf>::new(), "停下以后又写回来了");
    assert!(desk.agents(id).is_empty() && work.join("旧的.txt").exists() && !work.join("又干了.txt").exists());
    // 大脑再起来也没有它们
    kill_brains(&home);
    let mut desk = desk_that_asks(&home, model.port, &work);
    std::thread::sleep(Duration::from_millis(500));
    assert!(desk.agents(id).is_empty() && !desk.events.iter().any(asks) && left(&home).is_empty());
}

/// 收到「做完了」马上来问，不再说它在干（还要给开它的会话送回话，得过一会才真闲下来）
#[test]
fn a_finished_turn_is_not_listed_as_working() {
    let (work, home) = scratch("over");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let top = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    let call = format!("调用工具 create_session 参数 {}", json!({ "message": "只聊天", "title": "小的" }));
    let mut wrong = 0;
    for _ in 0..12 {
        desk.events.clear();
        desk.ask("sense", json!({ "session": top, "text": call, "kind": "user" })).unwrap();
        let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] != top.as_str();
        let kid = match desk.events.iter().find(|message| done(message)) {
            Some(message) => message.clone(),
            None => desk.until("下面那段做完", done),
        }["params"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        let rows = desk.ask("sessions.list", json!({})).unwrap();
        wrong += rows.as_array().unwrap().iter().any(|row| row["id"] == kid.as_str() && row["working"] == true) as usize;
        wrong += !desk.ask("sessions.get", json!({ "id": kid })).unwrap()["working"].is_null() as usize;
        let since = std::time::Instant::now();
        while desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().iter().any(|row| row["working"] == true) {
            assert!(since.elapsed() < SLOW);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert_eq!(wrong, 0);
}

/// 主会话连下面的几段一起停、一起删：停下了的主会话不又自己干起来，别的会话不动
#[test]
fn a_family_stops_and_goes_together() {
    let (work, home) = scratch("family");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let rows = |desk: &mut Desk| desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().clone();
    let start = |desk: &mut Desk, parent: Option<&str>| {
        let made = desk.ask("sessions.create", json!({ "cwd": work, "parent": parent })).unwrap()["id"].as_str().unwrap().to_string();
        desk.ask("sense", json!({ "session": made, "text": "慢很久", "kind": "user" })).unwrap();
        made
    };
    let top = desk.ask("sessions.create", json!({ "cwd": work })).unwrap()["id"].as_str().unwrap().to_string();
    desk.say(&top, &format!("{}调用工具 create_session 参数 {}", "，".repeat(40), json!({ "message": "慢很久", "title": "久的" })));
    let kid = rows(&mut desk).iter().find(|row| row["parent"] == top.as_str()).unwrap()["id"].as_str().unwrap().to_string();
    let (deep, other) = (start(&mut desk, Some(&kid)), start(&mut desk, None));
    let busy = |desk: &mut Desk| {
        let mut busy: Vec<String> =
            rows(desk).iter().filter(|row| row["working"] == true).map(|row| row["id"].as_str().unwrap().into()).collect();
        busy.sort();
        busy
    };
    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    assert_eq!(busy(&mut desk), sorted(vec![kid.clone(), deep.clone(), other.clone()]));
    assert_eq!(desk.ask("sessions.stop", json!({ "id": top, "kids": true })).unwrap()["stopping"], true);
    let since = std::time::Instant::now();
    while busy(&mut desk) != [other.clone()] {
        assert!(since.elapsed() < Duration::from_secs(15), "没都停下：{:?}", busy(&mut desk));
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(busy(&mut desk), [other.clone()], "又自己干起来了");
    let history = desk.ask("sessions.get", json!({ "id": top })).unwrap()["history"].as_array().unwrap().clone();
    assert!(history.last().unwrap()["content"].as_str().unwrap().contains("被停下了"), "{history:?}");

    // 中间那段干完了、在等下面的：停下时它说过的带回来
    let inner = format!("调用工具 create_session 参数 {}", json!({ "message": "慢很久", "title": "底下的" }));
    desk.say(&top, &format!("{}调用工具 send_to_session 参数 {}", "，".repeat(40), json!({ "id": kid[..8], "message": inner })));
    let since = std::time::Instant::now();
    while busy(&mut desk).contains(&kid) || busy(&mut desk).len() < 2 {
        assert!(since.elapsed() < Duration::from_secs(15), "底下的没开起来：{:?}", busy(&mut desk));
        std::thread::sleep(Duration::from_millis(50));
    }
    desk.ask("sessions.stop", json!({ "id": top, "kids": true })).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let history = desk.ask("sessions.get", json!({ "id": top })).unwrap()["history"].as_array().unwrap().clone();
    let last = history.last().unwrap()["content"].as_str().unwrap();
    assert!(last.contains("没做完") && !last.contains("用户停下了它"), "{last}");
    let bottom = rows(&mut desk).iter().find(|row| row["title"] == "底下的").unwrap()["id"].as_str().unwrap().to_string();

    // 置顶了的一段（和它下面的）单独列着：不跟着删
    let kept = start(&mut desk, Some(&kid));
    let below_kept = start(&mut desk, Some(&kept));
    desk.ask("sessions.pin", json!({ "id": kept })).unwrap();
    desk.ask("sense", json!({ "session": deep, "text": "慢很久", "kind": "user" })).unwrap();
    let gone = desk.ask("sessions.remove", json!({ "id": top, "kids": true })).unwrap();
    assert_eq!(gone, json!({ "removed": true, "kids": [kid, deep, bottom] }));
    std::thread::sleep(Duration::from_millis(400));
    let left: Vec<String> = rows(&mut desk).into_iter().map(|row| row["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(sorted(left), sorted(vec![other, kept, below_kept]), "停下的那轮又存了回来，或者置顶的也删了");
}

/// 用得久的会话派过很多：只要最近几个的，在跑的都给，做完的从新往旧（以前的进程跑过的排在后面）
#[test]
fn only_the_latest_helpers_when_asked() {
    let (work, home) = scratch("last-helpers");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e96";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    desk.say(id, "派活测试");
    assert!(wait_until(60, || desk.agents(id)[0]["state"] == "done"));
    let first = desk.agents(id)[0].clone();
    let dir = walk(&home).into_iter().find(|path| path.ends_with(format!("{}.json", first["id"].as_str().unwrap()))).unwrap();
    for (name, age) in [("old", 60), ("older", 120)] {
        let mut record = first.clone();
        (record["id"], record["started"]) = (json!(name), json!(format!("2026-01-01T00:0{}:00Z", 3 - age / 60)));
        let file = dir.with_file_name(format!("{name}.json"));
        std::fs::write(&file, record.to_string()).unwrap();
        let at = std::time::SystemTime::now() - Duration::from_secs(age);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(at).unwrap();
    }
    let last = |desk: &mut Desk, last: Value| {
        let all = desk.ask("agents.list", json!({ "session": id, "last": last })).unwrap();
        all.as_array().unwrap().iter().map(|one| one["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let first = first["id"].as_str().unwrap();
    assert_eq!(last(&mut desk, Value::Null), ["older", "old", first]);
    assert_eq!(last(&mut desk, json!(2)), ["old", first]);
    assert!(last(&mut desk, json!(0)).is_empty());
    desk.say(id, "派活测试，慢一点");
    let running = |one: &Value| one["state"] == "running";
    assert!(wait_until(60, || desk.agents(id).iter().any(running)));
    let now = desk.agents(id).into_iter().find(running).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(last(&mut desk, json!(0)), [now.as_str()]);
    // 开始只记到秒：同一秒里派的分不出先后
    let two = last(&mut desk, json!(1));
    assert!(two.len() == 2 && two.contains(&now) && two.contains(&first.to_string()), "{two:?}");
}

/// 工作流半路停：没轮到的那步也告诉界面停了（不然一直「等着」）；单独停没轮到的那步，马上算数、到时候不跑
#[test]
fn workflow_steps_not_started_yet_can_be_stopped() {
    let (work, home) = scratch("flow-stop");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let mut run = |id: &str, whole: bool| {
        desk.events.clear();
        desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
        desk.say(id, "工作流测试，慢一点");
        let agents = desk.ask("agents.list", json!({ "session": id })).unwrap();
        let second = agents.as_array().unwrap().iter().find(|agent| agent["state"] == "waiting").expect("第二步在等")["id"].clone();
        let since = std::time::Instant::now();
        if whole {
            desk.ask("sessions.stop", json!({ "id": id })).unwrap();
        } else {
            desk.ask("agents.stop", json!({ "id": second })).unwrap();
        }
        let is_it = |message: &Value| {
            let data = &message["params"]["data"];
            message["params"]["type"] == "agent" && data["id"] == second && data["state"] == "stopped"
        };
        if !desk.events.iter().any(is_it) {
            desk.until("说第二步停了", is_it);
        }
        if whole {
            // 在跑的那步是停掉的，不是等它自己跑完
            assert!(desk.events.iter().any(|event| event.to_string().contains("被停掉了")), "{:#?}", desk.events);
        } else {
            assert!(since.elapsed() < Duration::from_millis(1500), "停得太慢：{:?}", since.elapsed());
            // 第一步照做，做完照样交回验收
            let last = desk.until("验收完", |message| message["params"]["type"] == "done" && message["params"]["session"] == id);
            assert!(last["params"]["data"]["answer"].as_str().unwrap().contains("验收通过"), "{last}");
        }
        std::thread::sleep(Duration::from_millis(500));
        let row = desk.ask("sessions.list", json!({})).unwrap()[0].clone();
        assert!(row["working"] == false && row["team"].is_null(), "{row}");
    };
    run("7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e72", false);
    run("7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e73", true);
    let saw = requests(&home).iter().any(|request| request["messages"].to_string().contains("前面步骤交来的结果"));
    assert!(!saw, "第二步还是跑了");
    desk.say("7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e73", "只聊天");
    assert!(requests(&home).iter().any(|request| request["messages"].to_string().contains("半路被用户停下了")));
}

#[test]
fn desktop_edits_a_message_and_switches_back() {
    let (work, home) = scratch("desk");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut desk = Desk::attach(&home, model.port, &work);
    let models = desk.ask("models.list", json!({})).unwrap();
    assert_eq!((models["default"].as_str(), models["models"][0]["id"].as_str()), (Some("edith"), Some("edith")), "{models}");

    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e6f";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    assert_eq!(desk.say(id, "第一句")["start"], 0);
    let second = desk.say(id, "第二句")["start"].as_u64().unwrap();
    assert!(second >= 2, "{second}");
    let history = |desk: &mut Desk| desk.ask("sessions.get", json!({ "id": id })).unwrap()["history"].as_array().unwrap().clone();
    assert!(history(&mut desk)[second as usize]["content"].as_str().unwrap().contains("第二句"));

    // 改第二句重发：分成两支，正在用的是新的
    let forks = desk.ask("sessions.branch", json!({ "id": id, "at": second })).unwrap();
    assert_eq!(history(&mut desk).len() as u64, second);
    // 新的那句还没发：发不出去时从这里能切回来
    assert_eq!((forks[0]["at"].as_u64(), forks[0]["index"].as_u64()), (Some(second), Some(1)), "{forks}");
    assert_eq!(desk.say(id, "第二句改过")["start"], second);
    let forks = desk.ask("sessions.branches", json!({ "id": id })).unwrap();
    assert_eq!((forks[0]["at"].as_u64(), forks[0]["index"].as_u64()), (Some(second), Some(1)), "{forks}");
    // 切回去，历史是原来的；列表里仍旧只有一段会话
    let forks = desk.ask("sessions.select", json!({ "id": id, "branch": forks[0]["choices"][0] })).unwrap();
    assert_eq!(forks[0]["index"], 0, "{forks}");
    let content = history(&mut desk)[second as usize]["content"].to_string();
    assert!(content.contains("第二句") && !content.contains("改过"), "{content}");
    assert_eq!(desk.ask("sessions.list", json!({})).unwrap().as_array().unwrap().len(), 1);
    assert!(desk.ask("sessions.select", json!({ "id": id, "branch": "没有的" })).is_err());

    // 会话上选的、传文件
    let prefs = desk.ask("sessions.prefs", json!({ "id": id, "mode": "plan" })).unwrap();
    assert_eq!((prefs["mode"].as_str(), prefs["team"].as_str()), (Some("plan"), Some("default")));
    let file = desk.ask("files.put", json!({ "id": "u1", "name": "记.txt", "data": "5L2g" })).unwrap();
    assert_eq!(std::fs::read_to_string(file["path"].as_str().unwrap()).unwrap(), "你");
    // 大脑脱离这个进程跑着：断开后闲 2 秒自己退
    drop(desk);
    let registered = |entry: &std::fs::DirEntry| entry.path().extension().is_some_and(|extension| extension == "json");
    let running = || std::fs::read_dir(home.join("instances")).unwrap().flatten().any(|entry| registered(&entry));
    assert!(wait_until(20, || !running()), "大脑没退");
}

#[test]
fn sense_brings_mode_thinking_engine_team_and_images() {
    let (work, home) = scratch("prefs");
    let model = fake_model(&home.join("requests.jsonl"));
    // 第二个模型（同一个假模型、另一个名字），密钥按名字在 secrets.json 里
    let engine = json!({
        "id": "second", "title": "第二个", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "second-model",
        "apiKeySecret": "SECOND_KEY", "supportsVision": true, "thinking": "effort",
    });
    std::fs::write(home.join("config.json"), json!({ "engines": [engine] }).to_string()).unwrap();
    std::fs::write(home.join("secrets.json"), json!({ "SECOND_KEY": "k" }).to_string()).unwrap();
    std::fs::write(work.join("shot.png"), common::PNG).unwrap();
    // 完全模式：写文件不问（这个能力不能批准，照 EDITH 的规则就没人能批、不做）
    let params = json!({
        "text": r#"调用工具 write_file 参数 {"path":"made.txt","content":"x\n"}"#, "kind": "user",
        "mode": "full", "thinking": "high", "engine": "second", "team": "ultra", "images": [work.join("shot.png")],
    });
    configure_cap(&home, json!([{ "delay": 0.3, "send": { "jsonrpc": "2.0", "method": "sense", "params": params } }]), "done");
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || work.join("made.txt").exists()), "完全模式下写文件没做：{:?}", received(&home));
    let requests: Vec<Value> =
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let first = &requests[0];
    assert_eq!((first["model"].as_str(), first["reasoning_effort"].as_str()), (Some("second-model"), Some("high")), "{first}");
    // 工作流（Friday 的 ultra）：run_workflow 直接给，系统提示接上那一段
    let tools: Vec<&str> = first["tools"].as_array().unwrap().iter().filter_map(|tool| tool["function"]["name"].as_str()).collect();
    assert!(tools.contains(&"run_workflow") && tools.contains(&"delegate_task"), "{tools:?}");
    assert!(first["messages"][0]["content"].as_str().unwrap().contains("## 工作方式：工作流"), "{first}");
    // 图片随这段话给模型（存档里只记路径，发的时候才读成 base64）
    let user = first["messages"].as_array().unwrap().iter().find(|message| message["role"] == "user").unwrap();
    assert!(user["content"].to_string().contains("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQ"), "{user}");
    // 一轮做完才存档：等存下来再看
    let stored =
        || common::read_sessions(&home, &work).first().map(|session| session["history"][0]["content"].to_string()).unwrap_or_default();
    assert!(wait_until(30, || stored().contains("file://")), "存档里没有图片路径：{}", stored());
    assert!(!stored().contains("base64"), "{}", stored());
}

#[test]
fn bare_action_names_reach_the_capability() {
    // 2026-11-26 提示词里写的是「调用 analyze_image」（同 Friday），给模型的是「<能力>__<动作>」：光名字只要有能力有这个动作就认成它
    let (work, home) = scratch("bare-action");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(&home, json!([]), "done");
    let output = edith(&home, model.port, &work, &["-C", work.to_str().unwrap(), r#"调用工具 remember 参数 {"text":"光名字"}"#]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("结果：记住了：光名字"), "{}", text(&output));
}

#[test]
fn dropped_images_are_described_before_the_turn_continues() {
    // 2026-11-26 同 Friday：用户发的图交给还没确认的模型、接口收了，后台核对出它其实看不了（接口悄悄丢了图）——
    // 这一轮做完时先用看图能力（能力的 analyze_image）把图描述成文字，按 vision.dropped 接着做、让它按描述核对
    let (work, home) = scratch("image-dropped-described");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join("shot.png"), common::PNG).unwrap();
    let params = json!({ "text": "丢图测试：看看这张图", "kind": "user", "images": [work.join("shot.png")] });
    configure_cap(&home, json!([{ "delay": 0.3, "send": { "jsonrpc": "2.0", "method": "sense", "params": params } }]), "done");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(home.join("capabilities.json")).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_VISION"] = json!("1");
    std::fs::write(home.join("capabilities.json"), config.to_string()).unwrap();
    let _edith = run(&home, model.port, &work);
    let done = || events(&received(&home), "done").first().map(|event| event["data"]["answer"].to_string()).unwrap_or_default();
    assert!(wait_until(60, || !done().is_empty()), "这一轮没做完：{:?}", received(&home));
    assert!(done().contains("按实际内容核对了：有描述、有路径、没带图"), "{}", done());
    // 看图能力看的是用户发的那张图
    let acted: Vec<Value> = received(&home).into_iter().filter(|message| message["method"] == "act").collect();
    assert_eq!(acted.len(), 1, "{acted:?}");
    assert_eq!(acted[0]["params"]["action"], "analyze_image");
    assert_eq!(acted[0]["params"]["arguments"]["image"], json!(work.join("shot.png")));
    let requests: Vec<Value> =
        std::fs::read_to_string(home.join("requests.jsonl")).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let last = requests.last().unwrap().to_string();
    assert!(last.contains("看图模型的描述：一只橘猫，图上写着 42") && !last.contains("image_url"), "{last}");
    // 存档里图还在（换成能看图的模型时还能看）
    let stored =
        || common::read_sessions(&home, &work).first().map(|session| session["history"][0]["content"].to_string()).unwrap_or_default();
    assert!(wait_until(30, || stored().contains("file://")), "存档里没有图片路径：{}", stored());
}

#[test]
fn delegated_results_keep_the_turns_prefs() {
    let (work, home) = scratch("prefs-agent");
    let model = fake_model(&home.join("requests.jsonl"));
    let engine = json!({
        "id": "second", "title": "第二个", "baseURL": format!("http://127.0.0.1:{}/v1", model.port), "model": "second-model",
        "apiKeySecret": "SECOND_KEY", "thinking": "effort",
    });
    std::fs::write(home.join("config.json"), json!({ "engines": [engine] }).to_string()).unwrap();
    std::fs::write(home.join("secrets.json"), json!({ "SECOND_KEY": "k" }).to_string()).unwrap();
    // 派到后台、这一轮先结束；子智能体交回后另开的验收那一轮也要照派它的那一轮的模型、思考档位、权限模式
    // （以前交回时来源不带这些：验收按默认模型、完全模式下跑命令也要批准）
    let params = json!({ "text": "派活测试", "kind": "user", "mode": "full", "thinking": "high", "engine": "second" });
    configure_cap(&home, json!([{ "delay": 0.3, "send": { "jsonrpc": "2.0", "method": "sense", "params": params } }]), "done");
    let _edith = run(&home, model.port, &work);
    let main_requests = || -> Vec<Value> {
        std::fs::read_to_string(home.join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.contains("你是 EDITH 派出的临时子 Agent"))
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    };
    let reviewing = |request: &Value| request["messages"].as_array().unwrap().last().unwrap()["content"].to_string().contains("交回结果");
    assert!(wait_until(30, || main_requests().iter().any(reviewing)), "没等到验收那一轮：{:?}", received(&home));
    for request in main_requests() {
        assert_eq!(
            (request["model"].as_str(), request["reasoning_effort"].as_str()),
            (Some("second-model"), Some("high")),
            "{}",
            request["messages"].as_array().unwrap().last().unwrap()
        );
    }
}

#[test]
fn requests_push_usage_to_capabilities() {
    let (work, home) = scratch("usage-event");
    let model = fake_model(&home.join("requests.jsonl"));
    // 订了「*」的能力也收到 usage（一段请求成功：edith-friday 转成 Friday 的 serviceUsage，客户端重查余额 / 用量）
    let params = json!({ "text": "只聊天", "kind": "user" });
    configure_cap(&home, json!([{ "delay": 0.3, "send": { "jsonrpc": "2.0", "method": "sense", "params": params } }]), "*");
    let _edith = run(&home, model.port, &work);
    let usage = || received(&home).into_iter().find(|message| message["method"] == "event" && message["params"]["type"] == "usage");
    assert!(wait_until(30, || usage().is_some()), "没收到 usage 事件：{:?}", received(&home));
    let data = &usage().unwrap()["params"]["data"];
    assert_eq!(data["observedKey"], format!("http://127.0.0.1:{}/v1|", model.port));
    assert_eq!(data["observed"], false, "平常的成功不算额度变化");
}

#[test]
fn tools_list_for_the_settings_page() {
    let (work, home) = scratch("tools-list");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::create_dir_all(home.join("skills/demo")).unwrap();
    std::fs::write(home.join("skills/demo/SKILL.md"), "---\nname: demo\ndescription: 演示\n---\n正文").unwrap();
    std::fs::write(home.join("config.json"), json!({ "disabledTools": ["web_search"] }).to_string()).unwrap();
    configure_cap(&home, json!([{ "delay": 0.3, "send": request(1, "tools.list", json!({})) }]), "done");
    let _edith = run(&home, model.port, &work);
    assert!(wait_until(30, || response(&received(&home), 1).is_some()), "{:?}", received(&home));
    let listing = response(&received(&home), 1).unwrap()["result"].clone();
    let names: Vec<&str> = listing["tools"].as_array().unwrap().iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert!(
        ["read_file", "run_shell", "save_memory", "search_memory", "delegate_task", "cap__remember"]
            .iter()
            .all(|name| names.contains(name)),
        "{names:?}"
    );
    assert_eq!(listing["disabled"], json!(["web_search"]));
    assert!(listing["skills"].as_array().unwrap().iter().any(|skill| skill["name"] == "demo"));
}

/// 两个目录各一个大脑，同时存密钥：都写 secrets.json，一个也不能少
#[test]
fn secrets_saved_at_once_are_all_kept() {
    let (work, home) = scratch("secrets-at-once");
    let model = fake_model(&home.join("requests.jsonl"));
    let desks = ["甲", "乙"].map(|name| {
        let work = work.join(name);
        std::fs::create_dir_all(work.join(".edith")).unwrap();
        Desk::attach(&home, model.port, &work)
    });
    std::thread::scope(|scope| {
        for (which, mut desk) in desks.into_iter().enumerate() {
            scope.spawn(move || {
                for n in 0..60 {
                    desk.ask("secrets.set", json!({ "name": format!("KEY_{which}_{n}"), "value": format!("value-{which}-{n}") })).unwrap();
                }
            });
        }
    });
    let all: Value = serde_json::from_slice(&std::fs::read(home.join("secrets.json")).unwrap()).unwrap();
    assert_eq!(all.as_object().unwrap().len(), 120);
}

/// 刚好赶上大脑闲够了在退出：接上去的那头不能跟着断，要等它走了起一个新的
#[test]
fn attaching_while_the_brain_leaves_gets_a_new_one() {
    let (work, home) = scratch("leaving");
    let model = fake_model(&home.join("requests.jsonl"));
    configure_cap(&home, json!([]), "");
    let file = home.join("capabilities.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    config["capabilities"][0]["env"]["CAP_LEAVE"] = json!("1.5");
    std::fs::write(&file, config.to_string()).unwrap();
    std::thread::scope(|scope| {
        for step in 0..12 {
            let (work, home, port) = (work.join(step.to_string()), &home, model.port);
            scope.spawn(move || {
                std::fs::create_dir_all(work.join(".edith")).unwrap();
                let linger = |command: &mut std::process::Command| {
                    command.args(["--linger", "1"]);
                };
                drop(Desk::attach_with(home, port, &work, linger));
                std::thread::sleep(Duration::from_millis(900 + step * 250));
                let mut desk = Desk::attach_with(home, port, &work, linger);
                std::thread::sleep(Duration::from_millis(2200));
                desk.ask("sessions.list", json!({})).unwrap();
            });
        }
    });
}

/// 最多装多长：头一回用这个模型时后台问一次服务商，下一轮起按它报的算；自己填的盖过它
#[test]
fn asks_once_how_long_a_model_can_hold() {
    let (work, home) = scratch("limits");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let beside = |end: &str| std::path::PathBuf::from(format!("{}{end}", log.display()));
    std::fs::write(beside(".models"), r#"{"data": [{"id": "别的", "context_length": 9}, {"id": "fake", "max_model_len": "300000"}]}"#)
        .unwrap();
    let mut desk = Desk::attach(&home, model.port, &work);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e90";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    let limit = |desk: &mut Desk| {
        assert!(desk.say(id, "只聊天")["error"].is_null());
        let saved = common::read_sessions(&home, &work).remove(0);
        saved["history"].as_array().unwrap().iter().rev().find_map(|m| m.get("x_edith_stats")).cloned().unwrap()
    };
    limit(&mut desk);
    for _ in 0..100 {
        if beside(".asked").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let stats = limit(&mut desk);
    assert_eq!(stats["contextLimit"], json!({ "tokens": 300_000, "guessed": false }));
    assert!(stats["contextCompactAt"].as_i64().is_some_and(|at| at < 300_000), "{stats}");
    let base = format!("http://127.0.0.1:{}/v1", model.port);
    desk.ask("models.save", json!({ "id": "edith", "baseURL": base, "model": "fake", "contextTokens": "64K" })).unwrap();
    assert_eq!(limit(&mut desk)["contextLimit"], json!({ "tokens": 64_000, "guessed": false }));
    let listed = desk.ask("models.list", json!({ "details": true })).unwrap();
    let tune = &listed["models"][0]["tune"];
    assert_eq!((&tune["contextTokens"], &tune["context"]), (&json!(64_000), &json!(300_000)));
    assert_eq!(std::fs::read_to_string(beside(".asked")).unwrap().lines().count(), 1, "一个接口只问一次");
}

/// 套餐出了新模型：没见过的接进来、标「新」，新对话默认的换成同系列的新版本；聊过的对话还用原来的；看过菜单就不标了
#[test]
fn a_plan_with_a_newer_model_moves_only_new_conversations() {
    let (work, home) = scratch("newer");
    let log = home.join("requests.jsonl");
    let model = fake_model(&log);
    let offer = |names: &[&str]| {
        let all: Vec<Value> = names.iter().map(|name| json!({ "id": name })).collect();
        std::fs::write(format!("{}.models", log.display()), json!({ "data": all }).to_string()).unwrap();
    };
    offer(&["qwen3.8-max", "text-embedding-v4"]);
    let base = format!("http://127.0.0.1:{}/v1", model.port);
    let engine = json!({ "id": "E1", "title": "套餐", "baseURL": base, "model": "qwen3.8-max", "apiKeySecret": "none", "billing": "plan", "extraBody": "{\"top_p\":0.9}" });
    std::fs::write(home.join("config.json"), json!({ "defaultEngine": "E1", "engines": [engine] }).to_string()).unwrap();
    let plain = |command: &mut std::process::Command| {
        command.env_remove("EDITH_MODEL").env_remove("EDITH_BASE_URL").env_remove("EDITH_API_KEY");
    };
    let mut desk = Desk::attach_with(&home, model.port, &work, plain);
    let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e91";
    desk.ask("sessions.create", json!({ "id": id, "cwd": work })).unwrap();
    assert!(desk.say(id, "只聊天")["error"].is_null());
    let seen = home.join("seen-models.json");
    for _ in 0..100 {
        if seen.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let list = |desk: &mut Desk, look: bool| desk.ask("models.list", json!({ "details": true, "look": look })).unwrap();
    assert_eq!(list(&mut desk, true)["models"].as_array().unwrap().len(), 1, "头一回问到的只记下");
    drop(desk);
    // 过了一阵出了新的（等这个大脑走了，重新起来的没问过，会再问）
    std::thread::sleep(std::time::Duration::from_secs(3));
    offer(&["qwen3.8-max", "qwen3.9-max", "qwen3.9-flash", "text-embedding-v5"]);
    let mut desk = Desk::attach_with(&home, model.port, &work, plain);
    list(&mut desk, true);
    desk.until("模型表变了", |message| message["params"]["type"] == "changed" && message["params"]["data"]["what"] == "models");
    let all = list(&mut desk, false);
    let new: Vec<_> = all["models"].as_array().unwrap().iter().filter(|m| m["new"] == true).map(|m| m["model"].as_str().unwrap()).collect();
    assert_eq!(new, ["qwen3.9-max", "qwen3.9-flash"], "向量模型不算");
    let default = all["models"].as_array().unwrap().iter().find(|m| m["id"] == all["default"]).unwrap();
    assert_eq!((&default["model"], &default["tune"]["extraBody"]), (&json!("qwen3.9-max"), &json!("{\"top_p\":0.9}")));
    // 聊过的还用原来的，新开的用新的
    let used = |home: &std::path::Path| requests(home).last().unwrap()["model"].clone();
    assert!(desk.say(id, "只聊天")["error"].is_null());
    assert_eq!(
        (used(&home), desk.ask("sessions.prefs", json!({ "id": id })).unwrap()["engine"].clone()),
        (json!("qwen3.8-max"), json!("E1"))
    );
    let other = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e92";
    desk.ask("sessions.create", json!({ "id": other, "cwd": work })).unwrap();
    assert!(desk.say(other, "只聊天")["error"].is_null());
    assert_eq!(used(&home), "qwen3.9-max");
    // 看过一眼就不标了
    let marks = |all: Value| all["models"].as_array().unwrap().iter().filter(|m| m["new"] == true).count();
    assert_eq!((marks(list(&mut desk, true)), marks(list(&mut desk, false))), (2, 0));
}
