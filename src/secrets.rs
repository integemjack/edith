//! 密钥只以名字流转（同 Friday 的 SecretStore）：值只在 `~/.edith/secrets.json`，模型、存档里一律是 `${secret:名字}`。
//! - 智能体缺密钥时用 request_secret 向用户要：用户在界面里填，值直接进密钥库，模型只知道存好了；
//! - 用户在话里贴出来的、工具结果里出现的，认出来就收进库、换成名字（take；规则在 friday-core 的 secret_guard）；
//! - 跑工具前名字换成值（fill）；
//! - 界面能列出名字、存、删、说「不是密钥」（secrets.*），值从不回出去。

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use friday_core::secret_guard::{is_valid_name, reference};
use friday_core::secret_store::Vault;
use serde_json::{Map, Value, json};

use crate::brain::Context;
use crate::home;
use crate::tools::Outcome;

pub const NAME: &str = "request_secret";
/// 用户话里贴出来的，来源这么记（同 Friday）
pub const SAID: &str = "你在对话里发的消息";

pub fn spec() -> Value {
    let text = json!({ "type": "string", "description": "" });
    let parameters = json!({ "type": "object", "properties": { "name": text, "reason": text }, "required": ["name", "reason"] });
    friday_core::tool_defs::make_spec(NAME, "", &parameters, &Default::default(), None)
}

/// 改密钥库的一次一个（读、改、写是一段）；别的进程也在写，另外拿着 home::hold
static ONE: Mutex<()> = Mutex::new(());

/// 密钥库（和 Friday 同一套：secrets.json 是值，secrets-meta.json 记哪些是自动收进来的、哪些说了不是密钥）。
/// 每次现读：网关、别的目录的大脑也在写。顺手把值交给核心去认
pub fn vault() -> Vault {
    let vault = Vault::load(&home::dir());
    vault.publish();
    vault
}

pub fn has(name: &str) -> bool {
    vault().get(name).is_some_and(|value| !value.trim().is_empty())
}

/// 名字换成值；说了「不是密钥」的，名字照样换得回去
pub fn value(name: &str) -> Option<String> {
    Some(vault().substitute(&reference(name))).filter(|value| *value != reference(name))
}

/// 用户的话、工具的结果进来时：认出来的密钥收进库，连同库里已有的一起换成名字。返回换过的、新收了哪几个
pub fn take(text: &str, source: &str) -> (String, Vec<String>) {
    let (_hold, _one) = (home::hold(), ONE.lock().unwrap());
    let path = home::secrets_path();
    if path.exists() && home::read_json(&path).is_none_or(|all| !all.is_object()) {
        return (text.to_string(), Vec::new()); // 读不懂的不去盖它
    }
    let mut vault = vault();
    let before = vault.names();
    let (text, _) = vault.protect(text, source);
    let new = vault.names().into_iter().filter(|name| !before.contains(name)).collect();
    (text, new)
}

/// 收一个找出来的（sweep.rs），返回叫什么：库里有这个值就用原来的名字，名字被别的占了就加 _2、_3
pub fn keep(name: &str, value: &str, source: &str) -> Result<String, String> {
    let (_hold, _one) = (home::hold(), ONE.lock().unwrap());
    let path = home::secrets_path();
    if path.exists() && home::read_json(&path).is_none_or(|all| !all.is_object()) {
        return Err(format!("{} 读不懂，没有改", path.display()));
    }
    let mut vault = vault();
    if let Some(name) = vault.names().into_iter().find(|name| vault.get(name) == Some(value)) {
        return Ok(name);
    }
    // 说过「不是密钥」的名字对话里还写着，也算占了
    let taken = |name: &str| vault.substitute(&reference(name)) != reference(name);
    let free = std::iter::once(name.to_string()).chain((2..).map(|n| format!("{name}_{n}"))).find(|name| !taken(name)).unwrap();
    vault.set(&free, value);
    vault.publish();
    // 记成自动收进来的：密钥列表里写着从哪来，认错了能点「不是密钥」
    let meta = home::dir().join("secrets-meta.json");
    let mut all = home::read_json(&meta).filter(Value::is_object).unwrap_or_else(|| json!({}));
    if !all["auto"].is_object() {
        all["auto"] = json!({});
    }
    all["auto"][&free] = json!({ "source": source, "addedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true) });
    home::write_private(&meta, &all)?;
    Ok(free)
}

/// 用户自己给的：以前自动收进来的、说过不是密钥的同名记录作废
fn store(name: &str, value: &str) -> Result<(), String> {
    let (_hold, _one) = (home::hold(), ONE.lock().unwrap());
    crate::desk::store_secret(name, value)?;
    vault().set(name, value);
    Ok(())
}

/// 只给查花费、查套餐用的（组织的管理员密钥、控制台的登录）：智能体写它的名字也换不出来
pub fn apart(name: &str) -> bool {
    name.contains("_ADMIN_KEY") || name.contains("CONSOLE_TOKEN")
}

/// 工具的参数里写的 `${secret:名字}` 换成值；库里没有的、只给查花费用的原样留着
pub fn fill(arguments: &Map<String, Value>) -> Map<String, Value> {
    let given = Value::Object(arguments.clone()).to_string();
    if given.contains("${secret:") { fill_from(&vault(), arguments, given) } else { arguments.clone() }
}

fn fill_from(vault: &Vault, arguments: &Map<String, Value>, mut given: String) -> Map<String, Value> {
    // 换之前先写成别的样子，换完再写回来
    let apart: Vec<_> =
        vault.names().into_iter().filter(|name| apart(name)).map(|name| (reference(&name), format!("${{apart:{name}}}"))).collect();
    apart.iter().for_each(|(real, aside)| given = given.replace(real, aside));
    let filled = serde_json::from_str(&given).map(|given| vault.substitute_json(given).to_string());
    let back = filled.map(|filled| apart.iter().fold(filled, |text, (real, aside)| text.replace(aside, real)));
    match back.and_then(|text| serde_json::from_str(&text)) {
        Ok(Value::Object(filled)) => filled,
        _ => arguments.clone(),
    }
}

/// 告诉模型密钥怎么写（主智能体、子智能体的系统提示都带）
pub fn prompt() -> String {
    friday_core::prompts::text("edith.secrets", &Default::default(), None)
}

/// 智能体要一个密钥：有就直接说有；没有请用户填，填了存好
pub fn run(call: &str, arguments: &Map<String, Value>, context: &Context, cancel: &AtomicBool) -> Outcome {
    let done = |ok: bool, text: String| Outcome { ok, text };
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let name = text("name").to_uppercase();
    if !is_valid_name(&name) {
        return done(false, "name 要是大写字母、数字、下划线，如 DASHSCOPE_API_KEY。".into());
    }
    if apart(&name) {
        return done(false, format!("{name} 只给设置里查花费、查套餐用，智能体用不了。换不需要它的做法。"));
    }
    let how = usage(&name);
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
    // 在等用户填、不等了：告诉看状态的能力（助手推一句「在问你」；值只能在能填的界面里填，不从聊天工具里收）
    let tell = |data: Value| crate::mind::emit(&context.session, &context.turn, "question", data);
    tell(json!({ "call": call, "waiting": true, "secret": name, "reason": text("reason") }));
    let outcome = wait(&name, &request, context, cancel, had);
    tell(json!({ "call": call, "waiting": false }));
    outcome
}

/// 告诉模型怎么用
fn usage(name: &str) -> String {
    format!("命令、写文件、MCP 配置里写 {}，执行时会换成真的值；你看不到明文，也不要让用户在对话里贴出来。", reference(name))
}

/// 等到有人填、不给，或者另外说了话
fn wait(name: &str, request: &Value, context: &Context, cancel: &AtomicBool, had: impl Fn() -> Outcome) -> Outcome {
    let done = |ok: bool, text: String| Outcome { ok, text };
    let deadline = Instant::now() + crate::question::WAIT;
    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        if crate::mind::has_more(&context.session) {
            return done(true, "用户没填密钥，另外说了话（就在后面）。按那句理解。".into());
        }
        if let Some(reply) = crate::capabilities::ask_secret(request, cancel) {
            let value = reply["value"].as_str().unwrap_or("").trim();
            if value.is_empty() {
                return done(false, format!("用户没给密钥 {name}。换不需要它的做法；做不到就在回复里说清楚缺什么，不要再要一遍。"));
            }
            return match store(name, value) {
                Ok(()) => done(true, format!("密钥 {name} 已经存好。{}", usage(name))),
                Err(problem) => done(false, format!("密钥没存上：{problem}")),
            };
        }
        if has(name) {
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

/// 这个密钥还有没有谁在用
pub fn used(name: &str) -> bool {
    let read = |file: &str| home::read_json(&home::dir().join(file)).unwrap_or_default();
    !users(name, &read("config.json"), &read("mcp.json"), &read("friday/capabilities.json")).is_empty()
}

/// 界面用的：secrets.list / set / remove / release / scan / sweep
pub fn serve(method: &str, params: &Value) -> Result<Value, String> {
    if method == "secrets.scan" {
        return Ok(crate::sweep::scan());
    }
    if method == "secrets.sweep" {
        let ids = params["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string);
        return crate::sweep::sweep(&ids.collect::<Vec<_>>());
    }
    let read = |file: &str| home::read_json(&home::dir().join(file)).unwrap_or_default();
    if method == "secrets.list" {
        let vault = vault();
        let (config, servers, providers) = (read("config.json"), read("mcp.json"), read("friday/capabilities.json"));
        let list: Vec<Value> = vault
            .names()
            .iter()
            .map(|name| {
                let mut one = json!({ "name": name, "users": users(name, &config, &servers, &providers) });
                if let Some(auto) = vault.auto().get(name) {
                    one["from"] = json!(auto.source);
                    one["at"] = json!(auto.added_at.timestamp_millis());
                }
                one
            })
            .collect();
        return Ok(json!({ "secrets": list }));
    }
    let name = params["name"].as_str().unwrap_or("").trim().to_string();
    if method == "secrets.remove" {
        crate::desk::drop_secret(&name)?;
        return Ok(json!({}));
    }
    if method == "secrets.release" {
        let (_hold, _one) = (home::hold(), ONE.lock().unwrap());
        return if vault().mark_not_secret(&name) { Ok(json!({})) } else { Err("没有这个密钥".into()) };
    }
    let name = name.to_uppercase();
    if !is_valid_name(&name) {
        return Err("名字用大写字母、数字、下划线，如 GITHUB_TOKEN".into());
    }
    let value = params["value"].as_str().unwrap_or("").trim();
    if value.is_empty() {
        return Err("还没填密钥".into());
    }
    store(&name, value)?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_uses_a_secret() {
        let config = json!({ "engines": [{ "title": "百炼", "apiKeySecret": "K" }, { "model": "m", "apiKeySecret": "OTHER" }] });
        let servers =
            json!({ "mcpServers": { "gh": { "env": { "T": "${secret:K}" } }, "old": { "url": "x/${K}" }, "no": { "url": "x" } } });
        let providers =
            json!({ "entries": [{ "title": "百炼", "options": { "apiKeySecret": "K" } }, { "title": "豆包", "options": { "key": "K" } }] });
        assert_eq!(users("K", &config, &servers, &providers), ["百炼", "豆包", "gh", "old"]);
    }

    /// 普通的换成值，管理员密钥、控制台的登录原样留着
    #[test]
    fn the_admin_key_is_not_for_agents() {
        let dir = std::env::temp_dir().join(format!("edith-secrets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut vault = Vault::load(&dir);
        for (name, value) in
            [("ANTHROPIC_ADMIN_KEY", "admin-value"), ("DASHSCOPE_CONSOLE_TOKEN", "console-value"), ("K", "plain \"value\"")]
        {
            vault.set(name, value);
        }
        let given = json!({ "command": "echo ${secret:ANTHROPIC_ADMIN_KEY} ${secret:DASHSCOPE_CONSOLE_TOKEN} ${secret:K}", "deep": [{ "x": "${secret:K}" }] });
        let filled = Value::Object(fill_from(&vault, given.as_object().unwrap(), given.to_string()));
        let wanted = "echo ${secret:ANTHROPIC_ADMIN_KEY} ${secret:DASHSCOPE_CONSOLE_TOKEN} plain \"value\"";
        assert_eq!(filled, json!({ "command": wanted, "deep": [{ "x": "plain \"value\"" }] }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_tool_is_described() {
        assert!(spec()["function"]["description"].as_str().unwrap().contains("密钥"));
    }
}
