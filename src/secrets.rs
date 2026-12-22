//! 密钥只以名字流转（同 Friday 的 SecretStore）：值只在 `~/.edith/secrets.json`，模型、存档里一律是 `${secret:名字}`。
//! - 智能体缺密钥时用 request_secret 向用户要：用户在界面里填，值直接进密钥库，模型只知道存好了；
//! - 跑工具前名字换成值（fill），结果里出现的值再换回名字（mask）；
//! - 界面能列出名字、存、删（secrets.*），值从不回出去。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use friday_core::secret_guard::{is_valid_name, reference, shared};
use serde_json::{Map, Value, json};

use crate::brain::Context;
use crate::home;
use crate::tools::Outcome;

pub const NAME: &str = "request_secret";

pub fn spec() -> Value {
    let text = json!({ "type": "string", "description": "" });
    let parameters = json!({ "type": "object", "properties": { "name": text, "reason": text }, "required": ["name", "reason"] });
    friday_core::tool_defs::make_spec(NAME, "", &parameters, &Default::default(), None)
}

/// 密钥库里的（空的不算）。顺手把值交给核心去认（变了才交）
fn all() -> HashMap<String, String> {
    static GIVEN: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
    let stored = home::read_json(&home::secrets_path()).unwrap_or_default();
    let values: HashMap<String, String> = stored
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str().filter(|value| !value.trim().is_empty())?.to_string())))
        .collect();
    let mut given = GIVEN.lock().unwrap();
    if *given != values {
        shared().update(&values, HashSet::new(), &HashMap::new());
        given.clone_from(&values);
    }
    values
}

pub fn has(name: &str) -> bool {
    all().contains_key(name)
}

/// 结果里出现的密钥换回名字（8 个字以上的才认，免得把正文里的短串换掉）
pub fn mask(text: &str) -> String {
    all();
    shared().mask(text)
}

/// 工具的参数里写的 `${secret:名字}` 换成值；库里没有的原样留着
pub fn fill(arguments: &Map<String, Value>) -> Map<String, Value> {
    if !Value::Object(arguments.clone()).to_string().contains("${secret:") {
        return arguments.clone();
    }
    let known = all();
    arguments.iter().map(|(key, value)| (key.clone(), filled(value, &known))).collect()
}

fn filled(value: &Value, known: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) if text.contains("${secret:") => {
            json!(known.iter().fold(text.clone(), |text, (name, value)| text.replace(&reference(name), value)))
        }
        Value::Array(items) => Value::Array(items.iter().map(|item| filled(item, known)).collect()),
        Value::Object(object) => Value::Object(object.iter().map(|(key, value)| (key.clone(), filled(value, known))).collect()),
        other => other.clone(),
    }
}

/// 智能体要一个密钥：有就直接说有；没有请用户填，填了存好
pub fn run(call: &str, arguments: &Map<String, Value>, context: &Context, cancel: &AtomicBool) -> Outcome {
    let done = |ok: bool, text: String| Outcome { ok, text };
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let name = text("name").to_uppercase();
    if !is_valid_name(&name) {
        return done(false, "name 要是大写字母、数字、下划线，如 DASHSCOPE_API_KEY。".into());
    }
    let how = format!("命令、写文件、MCP 配置里写 {}，执行时会换成真的值；你看不到明文，也不要让用户在对话里贴出来。", reference(&name));
    let had = || done(true, format!("密钥 {name} 已经有了，不用再要。{how}"));
    if has(&name) {
        return had();
    }
    if context.me.is_some() {
        return done(false, "子智能体不能向用户要密钥：要哪个、做什么用写进结果里，由派你的那个要。".into());
    }
    if !context.keys {
        return done(false, "用户现在用的界面填不了密钥。说明要哪个密钥、去哪里拿，请用户在设置里加上。".into());
    }
    let request = json!({ "session": context.session, "turn": context.turn, "call": call, "name": name, "reason": text("reason") });
    let deadline = Instant::now() + crate::question::WAIT;
    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        if crate::mind::has_more(&context.session) {
            return done(true, "用户没填密钥，另外说了话（就在后面）。按那句理解。".into());
        }
        if let Some(reply) = crate::capabilities::ask_secret(&request, cancel) {
            let value = reply["value"].as_str().unwrap_or("").trim();
            if value.is_empty() {
                return done(false, format!("用户没给密钥 {name}。换不需要它的做法；做不到就在回复里说清楚缺什么，不要再要一遍。"));
            }
            return match crate::desk::store_secret(&name, value) {
                Ok(()) => done(true, format!("密钥 {name} 已经存好。{how}")),
                Err(problem) => done(false, format!("密钥没存上：{problem}")),
            };
        }
        if has(&name) {
            return had();
        }
        // 能填的界面关了：等它再连上来
        std::thread::sleep(Duration::from_millis(300));
    }
    done(false, format!("没等到用户给密钥 {name}。在回复里说清楚缺什么。"))
}

/// 谁在用这个密钥：模型、能力提供方按名字引用的，MCP 服务配置里写着的
fn users(name: &str, config: &Value, servers: &Value, providers: &Value) -> Vec<String> {
    let title = |entry: &Value| {
        ["title", "model", "id"].iter().find_map(|key| entry[*key].as_str().filter(|text| !text.is_empty())).map(str::to_string)
    };
    let mut found: Vec<String> = Vec::new();
    let engines = config["engines"].as_array().into_iter().flatten().filter(|engine| engine["apiKeySecret"] == name);
    let entries = providers["entries"].as_array().into_iter().flatten();
    let entries = entries.filter(|entry| entry["options"].as_object().is_some_and(|options| options.values().any(|value| value == name)));
    found.extend(engines.chain(entries).filter_map(title));
    let marks = [reference(name), format!("${{{name}}}")];
    for (server, entry) in servers["mcpServers"].as_object().into_iter().flatten() {
        let text = entry.to_string();
        if marks.iter().any(|mark| text.contains(mark)) {
            found.push(server.clone());
        }
    }
    let mut seen = HashSet::new();
    found.retain(|one| seen.insert(one.clone()));
    found
}

/// 界面用的：secrets.list / set / remove
pub fn serve(method: &str, params: &Value) -> Result<Value, String> {
    let read = |file: &str| home::read_json(&home::dir().join(file)).unwrap_or_default();
    if method == "secrets.list" {
        let mut names: Vec<String> = all().into_keys().collect();
        names.sort();
        let (config, servers, providers) = (read("config.json"), read("mcp.json"), read("friday/capabilities.json"));
        let list: Vec<Value> =
            names.iter().map(|name| json!({ "name": name, "users": users(name, &config, &servers, &providers) })).collect();
        return Ok(json!({ "secrets": list }));
    }
    let name = params["name"].as_str().unwrap_or("").trim().to_string();
    if method == "secrets.remove" {
        crate::desk::drop_secret(&name)?;
        return Ok(json!({}));
    }
    let name = name.to_uppercase();
    if !is_valid_name(&name) {
        return Err("名字用大写字母、数字、下划线，如 GITHUB_TOKEN".into());
    }
    let value = params["value"].as_str().unwrap_or("").trim();
    if value.is_empty() {
        return Err("还没填密钥".into());
    }
    crate::desk::store_secret(&name, value)?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_out_and_values_come_back() {
        let known = HashMap::from([("GH".to_string(), "ghp_12345678".to_string())]);
        let before = json!({ "command": "curl -H 'Bearer ${secret:GH}' ${secret:NOPE}", "list": ["${secret:GH}", 1] });
        let after = filled(&before, &known);
        assert_eq!(after, json!({ "command": "curl -H 'Bearer ghp_12345678' ${secret:NOPE}", "list": ["ghp_12345678", 1] }));
    }

    #[test]
    fn who_uses_a_secret() {
        let config = json!({ "engines": [{ "title": "百炼", "apiKeySecret": "K" }, { "model": "m", "apiKeySecret": "OTHER" }] });
        let servers =
            json!({ "mcpServers": { "gh": { "env": { "T": "${secret:K}" } }, "old": { "url": "x/${K}" }, "no": { "url": "x" } } });
        let providers =
            json!({ "entries": [{ "title": "百炼", "options": { "apiKeySecret": "K" } }, { "title": "豆包", "options": { "key": "K" } }] });
        assert_eq!(users("K", &config, &servers, &providers), ["百炼", "豆包", "gh", "old"]);
    }

    #[test]
    fn the_tool_is_described() {
        assert!(spec()["function"]["description"].as_str().unwrap().contains("密钥"));
    }
}
