//! 直接连大脑的桌面客户端（edith.build）要的几样：能选哪些模型、这段会话上选了什么、改一条重发分出去的几支、传文件上来。
//!
//! 选了什么、分支记在 `~/.edith/friday.json`，和 edith-friday 网关是同一份、同一种写法（网关一直记在那里）：两种客户端看到的一样，
//! 在哪边改过一条重发，另一边都能切回去。几个进程都写它：每次改都先读回最新的，整个换掉（不会读到半个）。

use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use friday_core::wire::Wire;
use friday_core::{model_news, model_traits};
use serde_json::{Map, Value, json};

use crate::home;
use crate::rule::Rule;
use crate::sessions::{self, Session};

/// config.json 顶层那个模型的 id（同网关）
pub const TOP: &str = "edith";
/// 上传一块最多多大（同网关的 file.upload）
const CHUNK: usize = 1 << 20;

static WRITING: Mutex<()> = Mutex::new(());

fn path() -> PathBuf {
    home::dir().join("friday.json")
}

fn read() -> Value {
    home::read_json(&path()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn update(change: impl FnOnce(&mut Value)) -> Result<(), String> {
    let (_hold, _one) = (home::hold(), WRITING.lock().unwrap());
    let file = path();
    // 在、但读不懂（别的版本写的、坏了）：不动它，免得把别人记的清掉
    if file.exists() && home::read_json(&file).is_none_or(|value| !value.is_object()) {
        return Err(format!("{} 读不懂，没有改", file.display()));
    }
    let mut value = read();
    change(&mut value);
    home::write_json(&file, &value)
}

fn object<'a>(value: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !value[key].is_object() {
        value[key] = json!({});
    }
    value[key].as_object_mut().unwrap()
}

// MARK: - 模型

/// 能选的模型：`{default, models: [{id, title, model, vision, levels}]}`。关掉的、现在没有能力提供的（Friday 的本地模型）不列。
/// details（设置页用）：多带 `baseURL`、`key`（有没有密钥，值不出这台）、`fixed`（环境变量定的、能力提供的，这里改不了）、`tune`（见 tune）
pub fn models(details: bool) -> Value {
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_else(|| json!({}));
    let off = kept_out(&config);
    let models: Vec<Value> = listed(&config)
        .into_iter()
        .map(|engine| {
            let levels = levels(&engine);
            let title = if engine.title.is_empty() { &engine.model } else { &engine.title };
            let mut entry =
                json!({ "id": engine.id, "title": title, "model": engine.model, "vision": engine.supports_vision, "levels": levels });
            if details {
                let secret = engine.api_key_secret.trim();
                let settled = engine.vision_settled();
                let manual = settled && engine.vision_checked.as_deref().is_some_and(|checked| checked.starts_with("manual|"));
                entry["tune"] = json!({
                    "vision": if !manual { "auto" } else if engine.supports_vision { "yes" } else { "no" },
                    "known": settled,
                    "thinking": engine.thinking.as_deref().unwrap_or("auto"),
                    "usual": friday_core::engines::inferred_thinking(&engine.base_url, engine.sends_enable_thinking),
                    "tier": engine.tier.as_deref().unwrap_or("auto"),
                    "usualTier": model_traits::infer_tier(&engine.model),
                    "extraBody": engine.extra_body,
                    "contextTokens": engine.extra.get("contextTokens").and_then(Value::as_i64).unwrap_or(0),
                    "context": crate::limits::known(&engine.base_url, &engine.model),
                });
                entry["new"] = json!(engine.extra.get("fresh") == Some(&json!(true)));
                // Claude Code 的（edith-friday 照它报的记的）：一句说明、是不是其他版本（菜单里收进「更多版本」）、更新它以后还能选哪几个
                let extra = |key: &str| engine.extra.get(key).filter(|value| !value.is_null());
                if let Some(summary) = extra("summary") {
                    entry["summary"] = summary.clone();
                }
                if extra("group").is_some_and(|group| group == "overflow") {
                    entry["older"] = json!(true);
                }
                if let Some(later) = extra("needsUpdate") {
                    entry["needsUpdate"] = later.clone();
                }
                let own = engine.id == TOP;
                // 只报叫什么名字（问额度用），密钥不出这台
                entry["secret"] = json!(secret);
                entry["baseURL"] = json!(engine.base_url);
                entry["key"] = json!(if own {
                    variable("EDITH_API_KEY").is_some() || !config["apiKey"].as_str().unwrap_or("").is_empty()
                } else {
                    home::secret(secret).is_some()
                });
                entry["auto"] = json!(!off.contains(&engine.id));
                if let Some((id, until)) = crate::standin::acting(&engine) {
                    entry["standin"] = json!({ "id": id, "until": until.to_rfc3339() });
                }
                entry["fixed"] = json!((own && variable("EDITH_MODEL").is_some()) || !engine.base_url.starts_with("http"));
            }
            entry
        })
        .collect();
    let known = |id: &str| models.iter().any(|model| model["id"] == id);
    // 同 Model::load_engine：设了环境变量 EDITH_MODEL 就是顶层那个；选的没有了用顶层的，再没有就头一个
    let default = match variable("EDITH_MODEL") {
        Some(_) => TOP.to_string(),
        None => config["defaultEngine"]
            .as_str()
            .filter(|id| known(id))
            .or_else(|| known(TOP).then_some(TOP))
            .or_else(|| models.first()?["id"].as_str())
            .unwrap_or("")
            .to_string(),
    };
    let mut all = json!({ "default": default, "models": models });
    if details {
        all["fallback"] = json!(if switches(&config) { "switch" } else { "wait" });
        all["agents"] = json!(crate::staff::mode(&config));
        all["off"] = json!(turned_off(&config));
    }
    all
}

/// 这个模型能调哪几档思考（大脑认得的才列，见 brain::Prefs）
pub fn levels(engine: &friday_core::engines::EngineConfig) -> Vec<&'static str> {
    let levels = match engine.extra.get("effortLevels").and_then(Value::as_array) {
        Some(efforts) => {
            let efforts: Vec<String> = efforts.iter().filter_map(Value::as_str).map(str::to_string).collect();
            friday_core::engines::effort_thinking_levels(&efforts)
        }
        None if friday_core::claude::speaks(&engine.base_url) && engine.thinking.as_deref().is_none_or(|how| how == "effort") => {
            friday_core::claude::levels(&engine.model)
        }
        None => {
            let inferred = friday_core::engines::inferred_thinking(&engine.base_url, engine.sends_enable_thinking);
            friday_core::engines::thinking_levels(engine.thinking.as_deref().unwrap_or(inferred)).to_vec()
        }
    };
    levels.into_iter().filter(|level| crate::brain::THINKING.contains(level)).collect()
}

fn variable(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

/// 用得上的模型：顶层的那个 + engines 里开着的、现在有能力提供的
pub fn listed(config: &Value) -> Vec<friday_core::engines::EngineConfig> {
    let mut list = Vec::new();
    if let Some(model) = variable("EDITH_MODEL").or_else(|| config["model"].as_str().filter(|model| !model.is_empty()).map(str::to_string))
    {
        let base = variable("EDITH_BASE_URL").or_else(|| config["baseURL"].as_str().map(str::to_string)).unwrap_or_default();
        // 密钥写在一起、不在密钥库里；叫什么按地址起，换过地址的还叫原来的（save_service）
        let secret = secret_name(&base, config["apiKeySecret"].as_str().unwrap_or(""));
        let mut entry = json!({ "id": TOP, "title": model, "model": model, "baseURL": base.trim_end_matches('/'), "apiKeySecret": secret,
            "supportsVision": config["supportsVision"].as_bool().unwrap_or(false), "visionChecked": config["visionChecked"].as_str().unwrap_or("") });
        for key in ["thinking", "tier"] {
            if let Some(value) = config[key].as_str() {
                entry[key] = json!(value);
            }
        }
        entry["extraBody"] = json!(extra_text(&config["extraBody"]));
        entry["contextTokens"] = json!(config["contextTokens"].as_i64().unwrap_or(0));
        list.push(entry);
    }
    list.extend(config["engines"].as_array().into_iter().flatten().filter(|entry| entry["id"].is_string()).cloned());
    friday_core::engines::normalize(list)
        .into_iter()
        .filter(|engine| engine.disabled != Some(true))
        .filter(|engine| engine.base_url.starts_with("http") || crate::capabilities::serves_model(&engine.base_url))
        .collect()
}

/// 整家关掉的服务：`[{baseURL, secret, key, models: [名字], at}]`，`at` 是排在第几家（开着的一起数）
fn turned_off(config: &Value) -> Vec<Value> {
    let entries = config["engines"].as_array().into_iter().flatten().filter(|entry| entry["id"].is_string()).cloned().collect();
    let mut all = friday_core::engines::normalize(entries);
    all.splice(0..0, listed(config).into_iter().filter(|engine| engine.id == TOP));
    let mut shops: Vec<(&str, &str, Vec<&str>, bool)> = Vec::new();
    for engine in all.iter().filter(|engine| engine.base_url.starts_with("http") || crate::capabilities::serves_model(&engine.base_url)) {
        let (url, secret, on) = (engine.base_url.trim_end_matches('/'), engine.api_key_secret.trim(), engine.disabled != Some(true));
        match shops.iter_mut().find(|shop| shop.0 == url && shop.1 == secret) {
            Some(shop) => {
                shop.2.push(&engine.model);
                shop.3 |= on;
            }
            None => shops.push((url, secret, vec![&engine.model], on)),
        }
    }
    // 那台机器上带的（本地模型、Claude Code）在能力那边开关
    let off = shops.iter().enumerate().filter(|(_, shop)| !shop.3 && shop.0.starts_with("http"));
    off.map(|(at, (url, secret, models, _))| {
        json!({ "baseURL": url, "secret": secret, "key": home::secret(secret).is_some(), "models": models, "at": at })
    })
    .collect()
}

/// 接口地址：去掉两头的空白、末尾的 / 和多贴的 /chat/completions、/messages
fn endpoint(text: &str) -> Result<String, String> {
    let url = text.trim().trim_end_matches('/').trim_end_matches("/chat/completions").trim_end_matches("/messages").trim_end_matches('/');
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
    if rest.is_none_or(|rest| rest.is_empty() || rest.contains(char::is_whitespace)) {
        return Err("接口地址要以 http:// 或 https:// 开头，如 https://api.deepseek.com/v1".into());
    }
    Ok(url.to_string())
}

/// 密钥在密钥库里叫什么：界面说了用界面说的（和 Friday 同名就共用一把），没说按主机起
fn secret_name(url: &str, wanted: &str) -> String {
    let wanted = wanted.trim();
    if !wanted.is_empty() && wanted.len() <= 64 && wanted.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return wanted.to_string();
    }
    let host = url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    let host: String = host.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("{host}_API_KEY")
}

pub fn store_secret(name: &str, value: &str) -> Result<(), String> {
    let _hold = home::hold();
    let path = home::secrets_path();
    if path.exists() && home::read_json(&path).is_none_or(|all| !all.is_object()) {
        return Err(format!("{} 读不懂，没有改", path.display()));
    }
    let mut all = home::read_json(&path).unwrap_or_else(|| json!({}));
    all[name] = json!(value);
    home::write_private(&path, &all)
}

pub fn drop_secret(name: &str) -> Result<(), String> {
    let _hold = home::hold();
    let path = home::secrets_path();
    let mut all = home::read_json(&path).filter(Value::is_object).ok_or_else(|| format!("{} 读不懂，没有改", path.display()))?;
    all.as_object_mut().unwrap().remove(name).ok_or("没有这个密钥")?;
    home::write_private(&path, &all)
}

/// 同名的密钥这台已经有、值不一样：另起一个名字，不把原来的换掉（同一把以前另起过名字的用那个）
pub fn free_name(name: String, key: &str) -> String {
    if home::secret(&name).is_none_or(|old| old == key) {
        return name;
    }
    let all = home::read_json(&home::secrets_path()).unwrap_or_default();
    let before = all.as_object().into_iter().flatten().find(|(other, value)| other.starts_with(&format!("{name}_")) && *value == key);
    before.map_or_else(|| format!("{name}_{}", &uuid::Uuid::new_v4().simple().to_string().to_uppercase()[..8]), |(other, _)| other.clone())
}

/// 改 config.json：读不懂的不动（同 friday.json）
pub fn configure(change: impl FnOnce(&mut Value) -> Result<(), String>) -> Result<(), String> {
    let (_hold, _one) = (home::hold(), WRITING.lock().unwrap());
    let path = home::dir().join("config.json");
    if path.exists() && home::read_json(&path).is_none_or(|value| !value.is_object()) {
        return Err(format!("{} 读不懂，没有改", path.display()));
    }
    let mut config = home::read_json(&path).unwrap_or_else(|| json!({}));
    change(&mut config)?;
    home::write_json(&path, &config)
}

fn engine_mut<'a>(config: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    config["engines"].as_array_mut()?.iter_mut().find(|entry| entry["id"] == id)
}

/// 额外参数写成一段字（顶层的可以直接写成对象）
fn extra_text(value: &Value) -> String {
    if value.is_null() { String::new() } else { value.as_str().map_or_else(|| value.to_string(), str::to_string) }
}

/// 模型的细项，没给的不动：`tier`（auto 照名字猜 / fast / balanced / strong）、`vision`（auto 自己认 / yes / no）、`thinking`（auto 照接口地址猜 / none / toggle / effort / thinkingType）、
/// `extraBody`（JSON 对象，每次请求都带上）、`contextTokens`（最多装多长，「256K」这样写也行，空着是不填）。写法和 Friday 一样，两边改的互相认
fn tune(entry: &mut Map<String, Value>, params: &Value, url: &str, model: &str) -> Result<(), String> {
    if let Some(vision) = params["vision"].as_str() {
        match vision {
            "yes" | "no" => {
                entry.insert("supportsVision".into(), json!(vision == "yes"));
                entry.insert("visionChecked".into(), json!(format!("manual|{url}|{model}")));
            }
            // 试出来的留着，手动定的才忘掉
            "auto" => {
                if entry.get("visionChecked").and_then(Value::as_str).is_some_and(|checked| checked.starts_with("manual|")) {
                    entry.remove("visionChecked");
                    entry.remove("supportsVision");
                }
            }
            _ => return Err("vision 要是 auto、yes 或 no".into()),
        }
    }
    if let Some(thinking) = params["thinking"].as_str() {
        match thinking {
            "auto" => {
                entry.remove("thinking");
            }
            "none" | "toggle" | "effort" | "thinkingType" => {
                entry.insert("thinking".into(), json!(thinking));
                entry.insert("sendsEnableThinking".into(), json!(thinking == "toggle"));
            }
            _ => return Err("thinking 要是 auto、none、toggle、effort 或 thinkingType".into()),
        }
    }
    // 算快的、均衡的还是强的：按活挑模型、额度用完换同一档的都看它
    if let Some(tier) = params["tier"].as_str() {
        match tier {
            "auto" => {
                entry.remove("tier");
            }
            "fast" | "balanced" | "strong" => {
                entry.insert("tier".into(), json!(tier));
            }
            _ => return Err("tier 要是 auto、fast、balanced 或 strong".into()),
        }
    }
    if !params["extraBody"].is_null() {
        let text = extra_text(&params["extraBody"]).trim().to_string();
        if !text.is_empty() && !serde_json::from_str::<Value>(&text).is_ok_and(|value| value.is_object()) {
            return Err(r#"额外参数要写成 JSON 对象，如 {"top_p": 0.9}"#.into());
        }
        entry.insert("extraBody".into(), json!(text));
    }
    if !params["contextTokens"].is_null() {
        match crate::limits::typed(&params["contextTokens"])? {
            0 => entry.remove("contextTokens"),
            tokens => entry.insert("contextTokens".into(), json!(tokens)),
        };
    }
    Ok(())
}

/// 加一个、改一个模型：`{id?, title?, baseURL, model, apiKey?, secret?}` 加上细项（见 tune），回它的 id。没给 apiKey 就用存着的。下一轮起生效
pub fn save_model(params: &Value) -> Result<String, String> {
    let text = |key: &str| params[key].as_str().unwrap_or("").trim().to_string();
    let url = endpoint(&text("baseURL"))?;
    let (model, title, key) = (text("model"), text("title"), text("apiKey"));
    if model.is_empty() {
        return Err("还没填模型名".into());
    }
    let given = text("id");
    let id = if given.is_empty() { uuid::Uuid::new_v4().to_string().to_uppercase() } else { given.clone() };
    let mut secret = None;
    configure(|config| {
        if id == TOP {
            config["baseURL"] = json!(url);
            config["model"] = json!(model);
            if !key.is_empty() {
                config["apiKey"] = json!(key);
            }
            return tune(config.as_object_mut().unwrap(), params, &url, &model);
        }
        let others: Vec<(String, String)> = config["engines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["id"] != id.as_str())
            .filter_map(|entry| Some((entry["apiKeySecret"].as_str()?.to_string(), entry["baseURL"].as_str()?.to_string())))
            .collect();
        if !given.is_empty() && engine_mut(config, &id).is_none() {
            return Err("这个模型已经不在了".into());
        }
        if given.is_empty() {
            if !config["engines"].is_array() {
                config["engines"] = json!([]);
            }
            config["engines"].as_array_mut().unwrap().push(json!({ "id": id, "supportsTools": true }));
        }
        let entry = engine_mut(config, &id).unwrap();
        let moved = entry["baseURL"].as_str().is_none_or(|old| old.trim_end_matches('/') != url);
        if moved || entry["model"] != model.as_str() {
            forget(entry);
        }
        entry["baseURL"] = json!(url);
        entry["model"] = json!(model);
        entry["title"] = json!(if title.is_empty() { &model } else { &title });
        tune(entry.as_object_mut().unwrap(), params, &url, &model)?;
        let had = entry["apiKeySecret"].as_str().filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("none")).map(str::to_string);
        let mut name = had.filter(|_| !moved).unwrap_or_else(|| secret_name(&url, params["secret"].as_str().unwrap_or("")));
        // 同一个名字已经给别的服务用着、这次又给了新的：另起一个名字，不把别人的换掉
        let host = |url: &str| url.split('/').nth(2).unwrap_or("").to_string();
        if !key.is_empty() && others.iter().any(|(other, at)| *other == name && host(at) != host(&url)) {
            name = format!("{}_{}", name, &id.replace('-', "_")[..8]);
        }
        entry["apiKeySecret"] = json!(if key.is_empty() && home::secret(&name).is_none() { "none" } else { name.as_str() });
        if !key.is_empty() {
            secret = Some(name);
        }
        Ok(())
    })?;
    if let Some(name) = secret {
        store_secret(&name, &key)?;
    }
    Ok(id)
}

/// 换了模型、换了地址：以前确认过的能不能看图、思考怎么开都不算数，重新认
fn forget(entry: &mut Value) {
    for key in ["visionChecked", "supportsVision", "thinking", "effortLevels", "sendsEnableThinking", "contextTokens", "tier"] {
        entry.as_object_mut().unwrap().remove(key);
    }
}

/// engines 里的这一项是不是这家的：接口地址、密钥都一样
fn belongs(entry: &Value, url: &str, secret: &str) -> bool {
    let read = friday_core::engines::normalize(vec![entry.clone()]).pop();
    read.is_some_and(|engine| engine.base_url.trim_end_matches('/') == url && engine.api_key_secret.trim() == secret)
}

/// 新对话默认的那个没了：不留着指不到的名字，按没选过算（同 Model::load_engine：顶层的，再没有就头一个）
fn settle_default(config: &mut Value) {
    let there = |id: &str| config["engines"].as_array().into_iter().flatten().any(|entry| entry["id"] == id);
    if config["defaultEngine"].as_str().is_some_and(|id| !there(id)) {
        config.as_object_mut().unwrap().remove("defaultEngine");
    }
}

/// 一家服务（接口地址、密钥都一样的几个模型）一起存：`{from?: {baseURL, secret}, baseURL, apiKey?, secret?, models: [名字]}`。
/// 没给 `from` 是新接一家（同一家另一个账号的密钥另起名字）；`models` 里没有的去掉、多出来的加上，地址、密钥换了几个一起换。
/// `models` 空着就是不要这家了，没别处用的密钥也删掉
pub fn save_service(params: &Value) -> Result<(), String> {
    let text = |value: &Value| value.as_str().unwrap_or("").trim().to_string();
    let mut names: Vec<String> = Vec::new();
    for name in params["models"].as_array().into_iter().flatten().map(text).filter(|name| !name.is_empty()) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let new = params["from"].is_null();
    let (was, secret) = (text(&params["from"]["baseURL"]).trim_end_matches('/').to_string(), text(&params["from"]["secret"]));
    let key = text(&params["apiKey"]);
    if new && names.is_empty() {
        return Err("还没挑模型".into());
    }
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    // 顶层那个也算这家的：它不在 engines 里，单独存
    let top = listed(&config).into_iter().find(|engine| engine.id == TOP);
    if let Some(top) = top.filter(|top| !new && top.base_url == was && top.api_key_secret.trim() == secret) {
        if names.contains(&top.model) {
            save_model(&json!({ "id": TOP, "baseURL": params["baseURL"], "model": top.model, "apiKey": key }))?;
            configure(|config| {
                config["apiKeySecret"] = json!(secret);
                Ok(())
            })?;
        } else {
            remove_model(TOP)?;
        }
        names.retain(|name| *name != top.model);
        if !config["engines"].as_array().into_iter().flatten().any(|entry| belongs(entry, &was, &secret)) {
            if names.is_empty() {
                return configure(|config| {
                    settle_default(config);
                    Ok(())
                });
            }
            // 它的密钥没在密钥库里：新加的几个要用，存一份
            let key = if key.is_empty() { text(&config["apiKey"]) } else { key };
            return save_service(&json!({ "baseURL": params["baseURL"], "apiKey": key, "secret": params["secret"], "models": names }));
        }
    }
    if names.is_empty() {
        configure(|config| {
            let all = config["engines"].as_array_mut().filter(|all| all.iter().any(|entry| belongs(entry, &was, &secret)));
            all.ok_or("这家服务已经不在了")?.retain(|entry| !belongs(entry, &was, &secret));
            settle_default(config);
            Ok(())
        })?;
        if home::secret(&secret).is_some() && !crate::secrets::used(&secret) {
            drop_secret(&secret)?;
        }
        return Ok(());
    }
    let url = endpoint(params["baseURL"].as_str().unwrap_or(""))?;
    let wanted = || secret_name(&url, params["secret"].as_str().unwrap_or(""));
    let mut name = if new || secret.is_empty() || secret.eq_ignore_ascii_case("none") { wanted() } else { secret.clone() };
    if new && !key.is_empty() {
        name = free_name(name, &key);
    } else if key.is_empty() && home::secret(&name).is_none() {
        name = "none".into();
    }
    configure(|config| {
        if !config["engines"].is_array() {
            config["engines"] = json!([]);
        }
        let all = config["engines"].as_array_mut().unwrap();
        // 开着的一家里单独关掉的几个这边没列出来过：不动
        let mine = |entry: &Value| !new && belongs(entry, &was, &secret);
        let on = all.iter().any(|entry| mine(entry) && entry["disabled"] != true);
        let shown = |entry: &Value| mine(entry) && (!on || entry["disabled"] != true);
        let listed = |entry: &Value| names.iter().any(|name| entry["model"] == name.as_str());
        // 照着配的：留下来的头一个
        let like = all.iter().filter(|entry| shown(entry)).min_by_key(|entry| !listed(entry)).cloned();
        if !new && like.is_none() {
            return Err("这家服务已经不在了".into());
        }
        let titles: Vec<Value> = all.iter().filter(|entry| mine(entry)).map(|entry| entry["title"].clone()).collect();
        all.retain(|entry| !shown(entry) || listed(entry));
        let mut at = all.len();
        for (i, entry) in all.iter_mut().enumerate().filter(|(_, entry)| mine(entry)) {
            if entry["baseURL"].as_str().is_none_or(|old| old.trim_end_matches('/') != url) {
                forget(entry);
                entry["baseURL"] = json!(url);
            }
            entry["apiKeySecret"] = json!(name);
            if on && listed(entry) {
                entry.as_object_mut().unwrap().remove("disabled");
            }
            at = i + 1;
        }
        // 照这家的另一个配，排在它们后面
        let mut plain = like.clone().unwrap_or_else(|| json!({ "supportsTools": true }));
        for key in OWN {
            plain.as_object_mut().unwrap().remove(key);
        }
        (plain["baseURL"], plain["apiKeySecret"]) = (json!(url), json!(name));
        let shared = titles.len() > 1 && titles.iter().all(|title| *title == titles[0]);
        let have: Vec<Value> = all.iter().filter(|entry| belongs(entry, &url, &name)).map(|entry| entry["model"].clone()).collect();
        for model in names.iter().filter(|model| !have.iter().any(|old| old == model.as_str())) {
            let mut entry = plain.clone();
            entry["id"] = json!(uuid::Uuid::new_v4().to_string().to_uppercase());
            entry["model"] = json!(model);
            entry["title"] = if shared { titles[0].clone() } else { json!(model) };
            all.insert(at, entry);
            at += 1;
        }
        settle_default(config);
        Ok(())
    })?;
    if key.is_empty() { Ok(()) } else { store_secret(&name, &key) }
}

/// 一个模型自己的、照着它配别的时不带的
const OWN: [&str; 8] = ["visionChecked", "supportsVision", "tier", "contextTokens", "summary", "group", "fresh", "needsUpdate"];

/// 整家打开、关掉（`{baseURL, secret, on}`）：关掉的不列、哪儿都不用，配置和密钥都留着（engines 里的 disabled，同 Friday）；
/// 默认的在里面也不改选，再打开还是它
pub fn switch_service(params: &Value) -> Result<(), String> {
    let text = |key: &str| params[key].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
    let (url, secret, on) = (text("baseURL"), text("secret"), params["on"] == true);
    configure(|config| {
        let mut found = false;
        for entry in config["engines"].as_array_mut().into_iter().flatten().filter(|entry| belongs(entry, &url, &secret)) {
            found = true;
            let entry = entry.as_object_mut().unwrap();
            if on {
                entry.remove("disabled")
            } else {
                entry.insert("disabled".into(), json!(true))
            };
        }
        if found { Ok(()) } else { Err("这家服务已经不在了".into()) }
    })
}

/// 只换密钥（pack.rs）：用同一把的模型一起换
pub fn change_key(id: &str, key: &str) -> Result<(), String> {
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    let engine = if id == TOP { Some(&config) } else { config["engines"].as_array().into_iter().flatten().find(|entry| entry["id"] == id) };
    let mut engine = engine.ok_or("这个模型已经不在了")?.clone();
    engine["id"] = json!(id);
    engine["apiKey"] = json!(key);
    save_model(&engine).map(|_| ())
}

/// 从另一台带来的（pack.rs）：`{engine, key, default}`。有同一个模型、只是没密钥的补上密钥；这台还没有默认的，那台默认的就当默认
pub fn adopt_model(data: &Value) -> Result<(), String> {
    let (mut engine, key) = (data["engine"].clone(), data["key"].as_str().unwrap_or(""));
    let part = |value: &Value, key: &str| value[key].as_str().unwrap_or("").trim().trim_end_matches('/').to_lowercase();
    let (url, model) = (endpoint(engine["baseURL"].as_str().unwrap_or(""))?, part(&engine, "model"));
    if model.is_empty() {
        return Err("包里没写是哪个模型".into());
    }
    let mut secret = String::new();
    configure(|config| {
        if !config["engines"].is_array() {
            config["engines"] = json!([]);
        }
        let blank = config["defaultEngine"].as_str().unwrap_or("").is_empty() && config["model"].as_str().unwrap_or("").is_empty();
        let all = config["engines"].as_array_mut().unwrap();
        let at = all.iter().position(|entry| part(entry, "baseURL") == part(&engine, "baseURL") && part(entry, "model") == model);
        let given = engine["id"].as_str().filter(|id| !id.is_empty() && *id != TOP && !all.iter().any(|entry| entry["id"] == *id));
        let id = given.map_or_else(|| uuid::Uuid::new_v4().to_string().to_uppercase(), str::to_string);
        let name = secret_name(&url, engine["apiKeySecret"].as_str().filter(|name| !name.eq_ignore_ascii_case("none")).unwrap_or(""));
        let name = free_name(name, key);
        let name = if key.is_empty() { "none".to_string() } else { name };
        if !key.is_empty() {
            secret.clone_from(&name);
        }
        match at {
            Some(at) => all[at]["apiKeySecret"] = json!(name),
            None => {
                engine["id"] = json!(id);
                engine["apiKeySecret"] = json!(name);
                if engine["title"].as_str().unwrap_or("").is_empty() {
                    engine["title"] = engine["model"].clone();
                }
                all.push(engine.clone());
                if blank && data["default"] == true {
                    config["defaultEngine"] = json!(id);
                }
            }
        }
        Ok(())
    })?;
    if secret.is_empty() { Ok(()) } else { store_secret(&secret, key) }
}

/// 删一个（密钥留着：别的模型、Friday 可能还在用）
pub fn remove_model(id: &str) -> Result<(), String> {
    configure(|config| {
        if id == TOP {
            for key in [
                "baseURL",
                "model",
                "apiKey",
                "apiKeySecret",
                "supportsVision",
                "visionChecked",
                "thinking",
                "extraBody",
                "contextTokens",
                "tier",
            ] {
                config.as_object_mut().unwrap().remove(key);
            }
        } else if let Some(all) = config["engines"].as_array_mut() {
            all.retain(|entry| entry["id"] != id);
        }
        if config["defaultEngine"] == id {
            config.as_object_mut().unwrap().remove("defaultEngine");
        }
        Ok(())
    })
}

/// 新对话默认用哪个
pub fn set_default_model(id: &str) -> Result<(), String> {
    configure(|config| {
        if id == TOP {
            config.as_object_mut().unwrap().remove("defaultEngine");
        } else if engine_mut(config, id).is_some() {
            config["defaultEngine"] = json!(id);
        } else {
            return Err("没有这个模型".into());
        }
        Ok(())
    })
}

/// 套餐里的（付过钱、里面的模型随便用）对话模型
pub fn is_plan(engine: &friday_core::engines::EngineConfig) -> bool {
    let billing = engine.billing.as_deref().unwrap_or_else(|| model_traits::infer_billing(&engine.base_url, &engine.title, &engine.model));
    billing == "plan" && engine.base_url.starts_with("http") && model_traits::is_chat_model(&engine.model)
}

/// 一家套餐服务报了它的模型列表：以前没见过的对话模型接进来、标上「新」（fresh，和 Friday 同一个标记），新对话默认的换成同系列的新版本。
/// 头一回问到的只记下（seen-models.json）。返回接进来几个
pub fn adopt_new(url: &str, offered: &[String]) -> Result<usize, String> {
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    let here = |engine: &friday_core::engines::EngineConfig| engine.base_url.trim_end_matches('/') == url;
    let mine: Vec<_> = listed(&config).into_iter().filter(here).collect();
    let Some(like) = mine.iter().find(|engine| is_plan(engine)) else { return Ok(0) };
    let new = {
        let _hold = home::hold();
        let path = home::dir().join("seen-models.json");
        let mut seen = home::read_json(&path).unwrap_or_default();
        let before = seen.clone();
        let have = mine.iter().map(|engine| engine.model.clone());
        let all: Vec<String> = offered.iter().filter(|name| model_traits::is_chat_model(name)).cloned().chain(have).collect();
        let new = model_news::unseen(&mut seen, url, &all);
        if seen != before {
            home::write_json(&path, &seen)?;
        }
        new
    };
    let new: Vec<String> = new.into_iter().filter(|name| mine.iter().all(|engine| engine.model != *name)).collect();
    if new.is_empty() {
        return Ok(0);
    }
    // 照这家的另一个配；顶层那个的密钥不在密钥库里，存一份进去
    let mut template = json!({ "supportsTools": true, "baseURL": like.base_url, "apiKeySecret": "none", "extraBody": like.extra_body });
    if like.id != TOP {
        template = json!(like);
    } else {
        if let Some(thinking) = &like.thinking {
            template["thinking"] = json!(thinking);
        }
        let key = variable("EDITH_API_KEY").or_else(|| config["apiKey"].as_str().map(str::to_string)).unwrap_or_default();
        if !key.is_empty() && key != "none" {
            let name = free_name(secret_name(url, ""), &key);
            store_secret(&name, &key)?;
            template["apiKeySecret"] = json!(name);
        }
    }
    for key in OWN {
        template.as_object_mut().unwrap().remove(key);
    }
    // 几个模型都叫服务的名字：新的也这么叫；不然叫模型名
    let shared = mine.iter().filter(|engine| engine.title == like.title).count() > 1;
    template["fresh"] = json!(true);
    configure(|config| {
        if !config["engines"].is_array() {
            config["engines"] = json!([]);
        }
        // 排在这家别的模型后面
        let engines = config["engines"].as_array_mut().unwrap();
        let same = |entry: &Value| entry["baseURL"].as_str().is_some_and(|old| old.trim_end_matches('/') == url);
        let mut at = engines.iter().rposition(same).map_or(engines.len(), |last| last + 1);
        let mut all: Vec<(String, String, bool)> = mine.iter().map(|engine| (engine.id.clone(), engine.model.clone(), false)).collect();
        for name in &new {
            let mut entry = template.clone();
            let id = uuid::Uuid::new_v4().to_string().to_uppercase();
            (entry["id"], entry["model"]) = (json!(id), json!(name));
            entry["title"] = json!(if shared { &like.title } else { name });
            engines.insert(at, entry);
            at += 1;
            all.push((id, name.clone(), true));
        }
        let now = config["defaultEngine"].as_str().unwrap_or(TOP).to_string();
        if let Some((_, was, _)) = all.iter().find(|one| one.0 == now) {
            let all: Vec<_> = all.iter().map(|(id, name, fresh)| model_news::Listed { id, name, fresh: *fresh }).collect();
            if let Some(next) = model_news::next_default(&now, was, &all, None) {
                config["defaultEngine"] = json!(next);
            }
        }
        Ok(())
    })?;
    Ok(new.len())
}

/// 打开模型菜单看过了：不再标「新」
pub fn seen_new() -> Result<(), String> {
    configure(|config| {
        for entry in config["engines"].as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
            entry.remove("fresh");
        }
        Ok(())
    })
}

/// 额度用完时换一个能用的接着做（config.json 的 quotaFallback，和 Friday 设置里的「额度用完时」是同一份）；不是就等恢复
pub fn switches(config: &Value) -> bool {
    config["quotaFallback"] != "wait"
}

/// 自动换上、按活挑给子智能体时不用的那几个（config.json 的 disallowedSubAgentEngines，和 Friday 设置里的「子智能体可以用的服务」是同一份）
pub fn kept_out(config: &Value) -> Vec<String> {
    config["disallowedSubAgentEngines"].as_array().into_iter().flatten().filter_map(|id| id.as_str().map(str::to_string)).collect()
}

/// 额度用完时怎么办（mode：switch / wait）、id 那个能不能自动换上（auto）：给了哪样改哪样
pub fn set_fallback(params: &Value) -> Result<(), String> {
    let (mode, id) = (params["mode"].as_str(), params["id"].as_str());
    if mode.is_some_and(|mode| !["switch", "wait"].contains(&mode)) {
        return Err("mode 要是 switch 或 wait".into());
    }
    configure(|config| {
        if let Some(mode) = mode {
            config["quotaFallback"] = json!(mode);
        }
        if let Some(id) = id {
            let mut off = kept_out(config);
            off.retain(|other| other != id);
            if params["auto"] == false {
                off.push(id.to_string());
            }
            config["disallowedSubAgentEngines"] = json!(off);
        }
        Ok(())
    })
}

const MODES: [&str; 3] = ["auto", "plan", "full"];

/// 会话上没选过权限的按哪个（config.json 的 defaultPermissionMode，和 Friday 设置里的「默认权限」是同一份）
fn usual_mode(config: &Value) -> &str {
    config["defaultPermissionMode"].as_str().filter(|mode| MODES.contains(mode)).unwrap_or("auto")
}

/// 看、改这个默认的：给了 mode 就先改
pub fn default_mode(mode: Option<&str>) -> Result<Value, String> {
    if let Some(mode) = mode {
        if !MODES.contains(&mode) {
            return Err(format!("没有「{mode}」这种权限：auto、plan、full 里选一个"));
        }
        configure(|config| {
            config["defaultPermissionMode"] = json!(mode);
            Ok(())
        })?;
    }
    Ok(json!({ "mode": usual_mode(&home::read_json(&home::dir().join("config.json")).unwrap_or_default()) }))
}

/// 看、改用户自己写的那段系统提示（config.json 的 systemPrompt，和 Friday 设置里的「系统提示词」是同一份）：给了 text 就先改，空的是不要了
pub fn own_prompt(text: Option<&str>) -> Result<Value, String> {
    if let Some(text) = text.map(str::trim) {
        configure(|config| {
            match text.is_empty() {
                true => drop(config.as_object_mut().map(|all| all.remove("systemPrompt"))),
                false => config["systemPrompt"] = json!(text),
            }
            Ok(())
        })?;
    }
    Ok(json!({ "text": home::extra_prompt() }))
}

/// 看、改哪些事停下来交给用户（config.json 的 userStopsOff）和用付费能力前问不问（confirmPaidCalls，网关照它停），
/// 和 Friday 设置里的是同一份：给了 key 就先把那样改成 on
pub fn stops(key: Option<&str>, on: bool) -> Result<Value, String> {
    if let Some(key) = key {
        let all = home::stop_list();
        if key != "paid" && !all.iter().any(|(one, ..)| *one == key) {
            return Err(format!("没有「{key}」这一样"));
        }
        configure(|config| {
            if key == "paid" {
                config["confirmPaidCalls"] = json!(on);
            } else {
                config["userStopsOff"] =
                    all.iter().filter(|(one, _, stops)| if *one == key { !on } else { !stops }).map(|(one, ..)| *one).collect();
            }
            Ok(())
        })?;
    }
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    let mut items: Vec<Value> = home::stop_list().iter().map(|(key, title, on)| json!({ "key": key, "title": title, "on": on })).collect();
    items.push(json!({ "key": "paid", "title": "用按量计费的生图、生视频", "on": config["confirmPaidCalls"] == true }));
    Ok(json!({ "items": items }))
}

/// 关掉 / 打开几个工具（config.json 的 disabledTools，和 Friday 的 设置 › 工具 同一份）
pub fn switch_tools(names: &[&str], on: bool) -> Result<(), String> {
    configure(|config| {
        let mut off: Vec<Value> = config["disabledTools"].as_array().cloned().unwrap_or_default();
        off.retain(|item| !names.iter().any(|name| item == name));
        if !on {
            off.extend(names.iter().map(|name| json!(name)));
        }
        config["disabledTools"] = json!(off);
        Ok(())
    })
}

/// 命令头里写的模型是哪个：id、模型名、名字一样的，再是名字里带着它的（「sonnet」）；没有就照会话的来
pub fn engine_like(name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    let all = models(false)["models"].take();
    let all = all.as_array()?;
    let names = |model: &Value| ["id", "model", "title"].map(|key| model[key].as_str().unwrap_or("").to_lowercase());
    let same = all.iter().find(|model| names(model).contains(&name));
    let like = || all.iter().find(|model| names(model)[1..].iter().any(|other| other.contains(&name)));
    same.or_else(like).filter(|_| !name.is_empty())?["id"].as_str().map(str::to_string)
}

/// 记忆页一次最多给几条
const MEMORIES: usize = 200;

/// 设置页的工具、记忆：`tools.switch`、`mcp.*`、`memory.*`
pub fn settings(method: &str, params: &Value) -> Result<Value, String> {
    let text = |key: &str| params[key].as_str().map(str::trim).unwrap_or("");
    let need = |key: &str| Some(text(key)).filter(|value| !value.is_empty()).ok_or(format!("要给 {key}"));
    let book = crate::memory::book();
    let done = |_: ()| json!({});
    match method {
        "tools.switch" => {
            let names: Vec<&str> = params["names"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            switch_tools(&if names.is_empty() { vec![need("name")?] } else { names }, params["on"] == true).map(done)
        }
        "mcp.add" => crate::mcp::add(text("name"), need("what")?).map(|names| json!({ "names": names })),
        "mcp.edit" => crate::mcp::edit(need("old")?, text("name"), need("what")?).map(|name| json!({ "names": [name] })),
        "mcp.switch" => crate::mcp::switch(need("name")?, params["on"] == true).map(done),
        "mcp.trust" => crate::mcp::trust(need("name")?, params["on"] == true).map(done),
        "mcp.remove" => crate::mcp::forget(need("name")?).map(done),
        "mcp.check" => crate::mcp::check(need("name")?).map(|tools| json!({ "tools": tools })),
        "mcp.login" => crate::mcp::sign_in(need("name")?, need("redirect")?).map(|url| json!({ "url": url })),
        "mcp.login.finish" => crate::mcp::signed_in(need("state")?, need("code")?).map(|names| json!({ "names": names })),
        "memory.list" => {
            let (mut items, total, archived) = book.list(text("query"), params["archived"] == true, MEMORIES);
            for item in items.iter_mut().filter(|item| crate::memory::is_rule(item)) {
                item["rule"] = json!(true);
            }
            Ok(json!({ "items": items, "total": total, "archived": archived }))
        }
        "memory.add" => book.save(need("text")?, "preference", "", None, "user"),
        "memory.set" => {
            let words = params["text"].as_str().map(str::trim).filter(|words| !words.is_empty());
            let id = need("id")?;
            if let Some(archived) = params["archived"].as_bool() {
                book.put_away(id, archived)?;
            }
            if words.is_none() && params["pinned"].is_null() {
                return Ok(done(()));
            }
            book.change(id, words, params["pinned"].as_bool()).map(done)
        }
        "memory.remove" => book.remove(need("id")?).map(done),
        "import.list" => Ok(crate::import::list(params["quiet"] == true)),
        "import.take" => crate::import::take(params),
        other => Err(format!("没有这个方法：{other}")),
    }
}

/// 这个接口报的模型名（GET /models）：`{baseURL, apiKey?, secret?, id?}`，没给密钥就用存着的。只有这个 id 的接口地址没改才用它的密钥
/// （不把存着的密钥发给别的地址）
pub fn offered_models(params: &Value) -> Result<Vec<String>, String> {
    let url = endpoint(params["baseURL"].as_str().unwrap_or(""))?;
    let mut key = params["apiKey"].as_str().unwrap_or("").trim().to_string();
    if key.is_empty() {
        let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
        let same = |entry: &Value| entry["baseURL"].as_str().is_some_and(|old| old.trim_end_matches('/') == url);
        let engines = config["engines"].as_array().into_iter().flatten();
        let secret = params["secret"].as_str().filter(|name| !name.is_empty()).and_then(home::secret);
        key = secret
            .or_else(|| engines.filter(|entry| same(entry)).find_map(|entry| home::secret(entry["apiKeySecret"].as_str()?)))
            .unwrap_or_default();
        if key.is_empty() && same(&config) {
            key = config["apiKey"].as_str().unwrap_or("").to_string();
        }
    }
    let items = list_models(&url, &key)?;
    crate::limits::remember(&url, &items);
    let mut names: Vec<String> = items.iter().filter_map(|model| model["id"].as_str()).map(str::to_string).collect();
    names.sort();
    names.dedup();
    // 向量、生图、语音这些不能对话的不列（全都认不出来就照列）
    if names.iter().any(|name| model_traits::is_chat_model(name)) {
        names.retain(|name| model_traits::is_chat_model(name));
    }
    if names.is_empty() { Err("这个接口没报出模型：直接填模型名".into()) } else { Ok(names) }
}

/// GET /models 回的那一串
pub fn list_models(url: &str, key: &str) -> Result<Vec<Value>, String> {
    let wire = Wire::of(url, "");
    let mut request =
        crate::http::agent().get(wire.models_url(url)).config().timeout_global(Some(std::time::Duration::from_secs(20))).build();
    for (name, value) in wire.headers(url, key, &Value::Null) {
        request = request.header(name, value);
    }
    let mut response = request.call().map_err(|error| crate::http::network(url, &error.to_string()))?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().map_err(|error| format!("读不完：{error}"))?;
    match status {
        200..300 => {}
        401 | 403 => return Err(format!("密钥不对，或者没有权限（HTTP {status}）")),
        404 => return Err("这个接口不报模型列表：直接填模型名".into()),
        _ => return Err(format!("HTTP {status}：{}", body.chars().take(200).collect::<String>())),
    }
    let answer: Value = serde_json::from_str(&body).map_err(|_| "回的不是 JSON：接口地址可能少了 /v1".to_string())?;
    Ok(answer["data"].as_array().cloned().unwrap_or_default())
}

// MARK: - 会话上选的

/// 协议里的名字 → friday.json 里的
const PREFS: [(&str, &str); 4] = [("mode", "permissionMode"), ("thinking", "thinking"), ("engine", "engineID"), ("team", "teamMode")];

/// friday.json 里这段会话另外加的目录
const DIRS: &str = "directories";
const MAX_DIRS: usize = 20;

/// friday.json 里这段会话答过「都行」的
const ALLOWED: &str = "allowed";
const MAX_ALLOWED: usize = 200;

pub fn allowed(id: &str) -> Vec<Rule> {
    rules(&read()["settings"][id.to_lowercase()])
}

fn rules(chosen: &Value) -> Vec<Rule> {
    chosen[ALLOWED].as_array().into_iter().flatten().filter_map(Rule::from_json).collect()
}

/// 这段会话里再加一条不用问的（太多了去掉最早的）
pub fn allow(id: &str, rule: &Rule) -> Result<(), String> {
    update(|value| {
        let entry = object(value, "settings").entry(id.to_lowercase()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let mut all = rules(entry);
        all.retain(|had| had != rule);
        all.push(rule.clone());
        entry[ALLOWED] = all[all.len().saturating_sub(MAX_ALLOWED)..].iter().map(Rule::to_json).collect();
    })
}

/// 这段会话上选的：`{mode, thinking, engine, team, dirs, allowed}`，没选过的是 null，dirs、allowed 没有是空的。mode、team 没选过时给新对话的默认
pub fn prefs(id: &str) -> Value {
    let value = read();
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    let chosen = &value["settings"][id.to_lowercase()];
    let mut out = json!({});
    for (name, key) in PREFS {
        out[name] = chosen[key].clone();
    }
    if out["mode"].is_null() {
        out["mode"] = json!(usual_mode(&config));
    }
    let team = out["team"].as_str().or(value["teamMode"].as_str()).unwrap_or("");
    out["team"] = json!(if ["ultra", "workflow"].contains(&team) { "workflow" } else { "default" });
    out["dirs"] = json!(chosen[DIRS].as_array().cloned().unwrap_or_default());
    out["allowed"] = rules(chosen).iter().map(Rule::to_json).collect();
    out
}

/// 这段会话上选过的（没选过的是 None）
pub fn chosen_prefs(id: &str) -> crate::brain::Prefs {
    let chosen = &read()["settings"][id.to_lowercase()];
    let mut out = json!({});
    for (name, key) in PREFS {
        out[name] = chosen[key].clone();
    }
    if out["team"].as_str().is_some_and(|team| !["ultra", "workflow"].contains(&team)) {
        out["team"] = json!("default");
    }
    out["dirs"] = chosen[DIRS].clone();
    crate::brain::Prefs::from_params(&out)
}

/// 这段会话用哪个模型：选过的，没选过就定在现在默认的上——默认以后换了（手动换的、出了新版本自动换的）只管新对话
pub fn settled_engine(id: &str) -> Option<String> {
    chosen_prefs(id).engine.or_else(|| {
        let engine = models(false)["default"].as_str().filter(|engine| !engine.is_empty())?.to_string();
        let _ = set_prefs(id, &json!({ "engine": engine }));
        Some(engine)
    })
}

/// 子会话没自己加过、去过目录的照上级的：建好时抄过来，以后各管各的
pub fn pass_dirs(id: &str, dirs: Vec<String>) {
    if dirs.is_empty() {
        return;
    }
    // 有没有、写进去在一次里做：去掉目录的那句可能同时到
    let _ = update(|value| {
        let entry = object(value, "settings").entry(id.to_lowercase()).or_insert_with(|| json!({}));
        if let Some(entry) = entry.as_object_mut().filter(|entry| !entry.contains_key(DIRS)) {
            entry.insert(DIRS.into(), json!(dirs));
        }
    });
}

/// 哪段会话加过的都算
fn known_dirs() -> Vec<String> {
    let value = read();
    let all = value["settings"].as_object().into_iter().flat_map(|all| all.values()).flat_map(|chosen| chosen[DIRS].as_array()).flatten();
    all.filter_map(|dir| dir.as_str().map(str::to_string)).collect()
}

/// 另外加的目录：写全、没有重复、不是工作目录自己。新加的要真有这个目录，以前加的（had）不在了照样留着
fn settle_dirs(given: Vec<String>, had: &[String]) -> Result<Vec<String>, String> {
    // Windows 上同一个目录有长短两种写法：比真正在哪；不在了的比字面
    let real = |dir: &str| crate::tools::slash_path(&std::fs::canonicalize(dir).unwrap_or_else(|_| dir.into()));
    let same = |a: &str, b: &str| real(a) == real(b);
    let mut out: Vec<String> = Vec::new();
    for dir in given {
        let dir = match dir.strip_prefix("~/") {
            Some(rest) => home::user_home().join(rest).to_string_lossy().into_owned(),
            None => dir,
        };
        let dir = if dir.len() > 1 { dir.trim_end_matches(['/', '\\']).to_string() } else { dir };
        if out.iter().any(|one| same(one, &dir)) || same(&dir, &home::workspace().to_string_lossy()) {
            continue;
        }
        if !had.iter().any(|one| same(one, &dir)) && !(Path::new(&dir).is_absolute() && Path::new(&dir).is_dir()) {
            return Err(format!("没有这个目录：{dir}"));
        }
        out.push(dir);
    }
    if out.len() > MAX_DIRS { Err(format!("最多另外加 {MAX_DIRS} 个目录")) } else { Ok(out) }
}

/// 改选的（给了哪几样改哪几样）
pub fn set_prefs(id: &str, params: &Value) -> Result<(), String> {
    let given = crate::brain::Prefs::from_params(params);
    let team = given.team.map(|team| if team == "workflow" { "ultra".to_string() } else { "delegatesHeavy".into() });
    let new = [("permissionMode", given.mode), ("thinking", given.thinking), ("engineID", given.engine), ("teamMode", team)];
    let dirs = given.dirs.map(|dirs| settle_dirs(dirs, &known_dirs())).transpose()?;
    // 「都行」的：只留给的这几条。只能从这里收回，放开的要在批准时点
    let keep: Option<Vec<Rule>> = params["allowed"].as_array().map(|all| all.iter().filter_map(Rule::from_json).collect());
    if dirs.is_none() && keep.is_none() && new.iter().all(|(_, value)| value.is_none()) {
        return Ok(());
    }
    update(|value| {
        let entry = object(value, "settings").entry(id.to_lowercase()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        for (key, chosen) in new {
            if let Some(chosen) = chosen {
                entry[key] = json!(chosen);
            }
        }
        // 都去掉了也记着：建子会话时不再照上级的
        if let Some(dirs) = dirs {
            entry[DIRS] = json!(dirs);
        }
        if let Some(keep) = keep {
            entry[ALLOWED] = rules(entry).iter().filter(|rule| keep.contains(rule)).map(Rule::to_json).collect();
        }
    })
}

/// 带到别处的（carry.rs）：只有选过的；模型的 id 各台不一样，给接口地址和模型名。另外加的目录只为了说一声没带
pub fn chosen(id: &str) -> Value {
    let chosen = &read()["settings"][id.to_lowercase()];
    let mut out = json!({});
    for (name, key) in PREFS.iter().filter(|(_, key)| chosen[key].is_string()) {
        out[name] = chosen[key].clone();
    }
    if chosen[DIRS].as_array().is_some_and(|dirs| !dirs.is_empty()) {
        out["dirs"] = chosen[DIRS].clone();
    }
    if let Some(engine) = out["engine"].as_str().map(str::to_string) {
        let known = models(true)["models"].as_array().into_iter().flatten().find(|model| model["id"] == engine.as_str()).cloned();
        out["engine"] =
            known.map_or(Value::Null, |model| json!({ "title": model["title"], "model": model["model"], "baseURL": model["baseURL"] }));
    }
    out
}

/// 别处带来的：这里没选过的才照它。「都不问」、另外加的目录不带（换了一台，那台的东西没答应过）；这里没有的模型用默认的。返回没照做的
pub fn adopt(id: &str, given: &Value) -> Result<Value, String> {
    let had = read()["settings"][id.to_lowercase()].clone();
    let (mut new, mut missed) = (json!({}), json!({}));
    for (name, _) in PREFS.iter().filter(|(_, key)| !had[key].is_string()) {
        let value = &given[name];
        match *name {
            "mode" if value == "full" => missed["mode"] = value.clone(),
            "engine" if value.is_object() => {
                let all = models(true);
                let same = |model: &&Value| model["model"] == value["model"] && model["baseURL"] == value["baseURL"];
                match all["models"].as_array().into_iter().flatten().find(same) {
                    Some(model) => new["engine"] = model["id"].clone(),
                    None => missed["engine"] = value["title"].clone(),
                }
            }
            _ => new[name] = value.clone(),
        }
    }
    let dirs: Vec<&Value> =
        given["dirs"].as_array().into_iter().flatten().filter(|dir| had[DIRS].as_array().is_none_or(|had| !had.contains(dir))).collect();
    if !dirs.is_empty() {
        missed["dirs"] = json!(dirs);
    }
    set_prefs(id, &new)?;
    Ok(missed)
}

/// 置顶的会话（小写 id），和网关、Friday 是同一份
pub fn pinned() -> Vec<String> {
    read()["pinned"].as_array().into_iter().flatten().filter_map(|id| id.as_str().map(str::to_lowercase)).collect()
}

pub fn pin(id: &str, on: bool) -> Result<(), String> {
    let id = id.to_lowercase();
    update(|value| {
        let mut ids: Vec<Value> = value["pinned"].as_array().cloned().unwrap_or_default();
        ids.retain(|had| had.as_str().is_none_or(|had| had.to_lowercase() != id));
        if on {
            ids.push(json!(id));
        }
        value["pinned"] = json!(ids);
    })
}

// MARK: - 分支

/// 记着的：(主干的先后, [(藏起来的会话, 先后)])
fn recorded(id: &str) -> (u64, Vec<(String, u64)>) {
    let entry = &read()["branches"][id.to_lowercase()];
    let paths = entry["paths"].as_array().into_iter().flatten();
    let paths = paths.filter_map(|path| Some((path["id"].as_str()?.to_string(), path["rank"].as_u64()?))).collect();
    (entry["main"].as_u64().unwrap_or(0), paths)
}

/// 分支换了以后跟着消息走的（网关记的增删行数、用量、怎么结束的）一起搬，规则同网关的 move_with_branch
fn record(id: &str, archive: &str, picked: Option<&str>, main: u64, paths: &[(String, u64)]) -> Result<(), String> {
    let id = id.to_lowercase();
    update(|value| {
        let paths: Vec<Value> = paths.iter().map(|(path, rank)| json!({ "id": path, "rank": rank })).collect();
        object(value, "branches").insert(id.clone(), json!({ "main": main, "paths": paths }));
        for key in ["lines", "stats", "ended"] {
            let entries = object(value, key);
            let current = entries.get(&id).cloned();
            if let Some(picked) = picked {
                entries.remove(&id);
                if let Some(entry) = entries.remove(&picked.to_lowercase()) {
                    entries.insert(id.clone(), entry);
                }
            } else if key != "lines" {
                entries.remove(&id);
            }
            if let Some(current) = current {
                entries.insert(archive.to_lowercase(), current);
            }
        }
    })
}

/// 整段存成藏起来的一支
fn archive(session: &Session) -> Result<String, String> {
    archive_as(session, session.history.clone())
}

/// 这段会话的另一支：历史是给的这份
pub fn archive_as(session: &Session, history: Vec<Value>) -> Result<String, String> {
    let mut copy = Session::new(&session.cwd);
    copy.history = history;
    copy.title = session.title.clone();
    copy.instructions = session.instructions.clone();
    copy.owner = sessions::ARCHIVED.into();
    copy.save()?;
    Ok(copy.id)
}

/// 别的几支，带到别处用：(正在用的这支的先后, [(先后, 会话)])
pub fn others(id: &str) -> (u64, Vec<(u64, Session)>) {
    let (main, paths) = recorded(id);
    (main, paths.into_iter().filter_map(|(id, rank)| Some((rank, Session::load(&id)?))).collect())
}

/// 记下带来的几支：[(藏起来的会话, 先后)]
pub fn graft(id: &str, main: u64, paths: &[(String, u64)]) -> Result<(), String> {
    let paths: Vec<Value> = paths.iter().map(|(path, rank)| json!({ "id": path, "rank": rank })).collect();
    update(|value| {
        object(value, "branches").insert(id.to_lowercase(), json!({ "main": main, "paths": paths }));
    })
}

/// 这段会话分出去的几支：`[{at, index, choices: [分支 id，正在用的这支是 null]}]`——在历史第 at 条分开，按分出来的先后排，
/// 正在用的是第 index 个。同一处分开、开头又一样的几支只算一个（它们在更后面才分开），取最近分出来的
pub fn branches(session: &Session) -> Value {
    let (main, paths) = recorded(&session.id);
    // 分开的地方 → [(先后, 分支, 分开后的头一条)]
    let mut forks: std::collections::BTreeMap<usize, Vec<(u64, Option<String>, Value)>> = Default::default();
    let mut paths: Vec<_> = paths.into_iter().filter_map(|(id, rank)| Some((rank, Session::load(&id)?))).collect();
    paths.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
    for (rank, other) in paths {
        let at = session.history.iter().zip(&other.history).take_while(|(a, b)| a == b).count();
        // 一支是另一支的开头：没有分开的那一条，切过去也看不出来
        let Some(first) = other.history.get(at).cloned() else { continue };
        let list = forks.entry(at).or_default();
        match list.iter_mut().find(|item| item.2 == first) {
            Some(item) => item.0 = item.0.min(rank),
            None => list.push((rank, Some(other.id), first)),
        }
    }
    let forks = forks.into_iter().map(|(at, mut list)| {
        list.push((main, None, Value::Null));
        list.sort_by_key(|item| item.0);
        let index = list.iter().position(|item| item.1.is_none());
        json!({ "at": at, "index": index, "choices": list.into_iter().map(|item| item.1).collect::<Vec<_>>() })
    });
    Value::Array(forks.collect())
}

/// 改一条重发之前：整段存成另一支，历史截到第 at 条之前
pub fn branch(session: &mut Session, at: usize) -> Result<(), String> {
    if at >= session.history.len() {
        return Err(format!("没有第 {at} 条"));
    }
    let archived = archive(session)?;
    let (main, mut paths) = recorded(&session.id);
    let next = paths.iter().map(|path| path.1).chain([main]).max().unwrap_or(0) + 1;
    paths.push((archived.clone(), main));
    // 先记下再截：中间断了最多多出一支，不会丢
    record(&session.id, &archived, None, next, &paths)?;
    session.history.truncate(at);
    session.save()
}

/// 切到另一支：正在用的整个存起来，选中的换上来
pub fn select(session: &mut Session, wanted: &str) -> Result<(), String> {
    let (main, paths) = recorded(&session.id);
    let rank = paths.iter().find(|path| path.0 == wanted).map(|path| path.1).ok_or("没有这一支")?;
    let picked = Session::load(wanted).ok_or("这一支的存档不在了")?;
    let archived = archive(session)?;
    let paths: Vec<_> = paths.into_iter().map(|path| if path.0 == wanted { (archived.clone(), main) } else { path }).collect();
    session.history = picked.history;
    session.save()?;
    record(&session.id, &archived, Some(wanted), rank, &paths)?;
    sessions::remove(wanted);
    Ok(())
}

// MARK: - 传文件上来

/// 一块一块写（同网关的 file.upload，放在同一个地方）：`{id, name, offset?, data（base64）}` → 存在哪
pub fn put_file(id: &str, name: &str, offset: u64, data: &str) -> Result<String, String> {
    use base64::Engine;
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("id 只能是字母、数字和 -".into());
    }
    let name = Path::new(name).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "附件".into());
    let data = base64::engine::general_purpose::STANDARD.decode(data).map_err(|error| format!("data 不是 base64：{error}"))?;
    if data.len() > CHUNK {
        return Err("一块最多 1 MB".into());
    }
    let dir = home::dir().join("uploads").join(id);
    let file = dir.join(name);
    // 隔了几天才接着传，前面的可能清掉了：别写出一个前面空着的
    if std::fs::metadata(&file).map_or(0, |it| it.len()) < offset {
        return Err("前面传的不在了，要从头传".into());
    }
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut handle = std::fs::OpenOptions::new().create(true).write(true).truncate(offset == 0).open(&file)?;
        handle.seek(std::io::SeekFrom::Start(offset))?;
        handle.write_all(&data)
    };
    write().map_err(|error| format!("写不了 {}：{error}", file.display()))?;
    Ok(file.to_string_lossy().into_owned())
}

/// 多大以内的文件看看是什么编码
const CODED: u64 = 4 << 20;

/// 什么时候改的（毫秒）；问不出的是 0
fn modified(metadata: &std::fs::Metadata) -> u64 {
    metadata.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |at| at.as_millis() as u64)
}

/// 读一块文件（界面显示对话里的图用）：`{size, modified, data（base64）}`，一块最多 1 MB，要得更小就按要的给
pub fn get_file(path: &str, offset: u64, limit: Option<u64>) -> Result<Value, String> {
    use base64::Engine;
    use std::io::Read;
    let failed = |error: std::io::Error| format!("读不了 {path}：{error}");
    let mut file = std::fs::File::open(path).map_err(failed)?;
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() {
        return Err(format!("{path} 不是文件"));
    }
    file.seek(std::io::SeekFrom::Start(offset)).map_err(failed)?;
    let mut data = Vec::new();
    file.take(limit.unwrap_or(u64::MAX).min(CHUNK as u64)).read_to_end(&mut data).map_err(failed)?;
    let mut reply =
        json!({ "size": metadata.len(), "modified": modified(&metadata), "data": base64::engine::general_purpose::STANDARD.encode(&data) });
    // 最后一块带上编码：不是 UTF-8 的文字，界面照它读
    if offset + data.len() as u64 == metadata.len()
        && metadata.len() <= CODED
        && let Some((_, name)) = std::fs::read(path).ok().and_then(|data| crate::charset::decode(&data)).filter(|found| !found.1.is_empty())
    {
        reply["charset"] = json!(name);
    }
    Ok(reply)
}

/// 目录里的一层（界面翻目录用）：`{path, items: [{name, dir, size, modified}], more}`，目录在前、按名字（不分大小写、数字按大小）排。
/// 指到目录的链接算目录；最多列 LISTED 个，more 是没列的有几个
pub fn list_dir(path: &str) -> Result<Value, String> {
    const LISTED: usize = 2000;
    let entries = std::fs::read_dir(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => "没有权限看".to_string(),
        std::io::ErrorKind::NotFound => "没有这个目录".to_string(),
        _ => format!("打不开：{error}"),
    })?;
    let mut items: Vec<(bool, String, u64, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // 断了的链接：照文件列
            let metadata = std::fs::metadata(entry.path()).or_else(|_| entry.metadata()).ok()?;
            Some((metadata.is_dir(), name, if metadata.is_file() { metadata.len() } else { 0 }, modified(&metadata)))
        })
        .collect();
    items.sort_by_cached_key(|(dir, name, ..)| (!dir, in_order(name), name.clone()));
    let more = items.len().saturating_sub(LISTED);
    items.truncate(LISTED);
    let items: Vec<Value> = items
        .into_iter()
        .map(|(dir, name, size, modified)| json!({ "name": name, "dir": dir, "size": size, "modified": modified }))
        .collect();
    Ok(json!({ "path": path, "items": items, "more": more }))
}

/// 排名字用的：小写，一串数字补零到一样长（2 在 10 前面）
fn in_order(name: &str) -> String {
    let (mut out, mut digits) = (String::new(), String::new());
    for c in name.to_lowercase().chars().chain(['\0']) {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            if !digits.is_empty() {
                out.push_str(&format!("{:0>20}", std::mem::take(&mut digits)));
            }
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_one_level_in_order() {
        let root = std::env::temp_dir().join(format!("edith-level-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("源码/里面")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        for (name, text) in [("b10.txt", "12"), ("B2.txt", ""), ("a.txt", "1"), (".env", "")] {
            std::fs::write(root.join(name), text).unwrap();
        }
        let got = list_dir(&root.to_string_lossy()).unwrap();
        let names: Vec<&str> = got["items"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
        assert_eq!(names, [".git", "源码", ".env", "a.txt", "B2.txt", "b10.txt"]);
        assert_eq!((&got["items"][1]["dir"], &got["items"][5]["size"], &got["more"]), (&json!(true), &json!(2), &json!(0)));
        assert!(got["items"][5]["modified"].as_u64().unwrap() > 1_600_000_000_000);
        assert!(list_dir(&root.join("没有").to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tells_what_a_model_is_and_which_are_older() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-older-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        let engine = |id: &str, more: Value| {
            let mut engine = json!({ "id": id, "title": id, "baseURL": "http://127.0.0.1:9/v1", "model": id, "apiKeySecret": "none" });
            engine.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            engine
        };
        let engines = [
            engine("default", json!({ "summary": "Opus 5 with 1M context", "needsUpdate": ["Opus 5.6"] })),
            engine("opus-4-7", json!({ "group": "overflow" })),
            engine("别家的", json!({ "group": "main", "summary": null })),
        ];
        std::fs::write(home.join("config.json"), json!({ "engines": engines }).to_string()).unwrap();
        let all = models(true);
        let said: Vec<_> =
            all["models"].as_array().unwrap().iter().map(|m| (m["summary"].as_str(), m.get("older"), m.get("needsUpdate"))).collect();
        assert_eq!(
            said,
            [(Some("Opus 5 with 1M context"), None, Some(&json!(["Opus 5.6"]))), (None, Some(&json!(true)), None), (None, None, None)]
        );
        assert!(models(false)["models"][0].get("summary").is_none(), "只有设置页、菜单要细的时候才带");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_service_is_kept_as_one() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-service-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        let names = || -> Vec<String> {
            models(true)["models"].as_array().unwrap().iter().map(|m| m["model"].as_str().unwrap().to_string()).collect()
        };
        let default = || {
            let all = models(true);
            let found = all["models"].as_array().unwrap().iter().find(|m| m["id"] == all["default"]).map(|m| m["model"].clone());
            found.unwrap_or_default()
        };
        // 接一家：几个模型一次加上，头一个当默认
        let (x, y) = ("https://api.x.com/v1", "https://y.com/v1");
        assert!(save_service(&json!({ "baseURL": x, "models": [] })).is_err());
        save_service(&json!({ "baseURL": format!("{x}/"), "apiKey": "k1", "secret": "X_KEY", "models": ["a", "b", " a ", ""] })).unwrap();
        assert_eq!((names(), default(), home::secret("X_KEY").as_deref()), (vec!["a".into(), "b".into()], json!("a"), Some("k1")));
        // 同一家另一个账号：密钥另起名字，不把原来的换掉
        save_service(&json!({ "baseURL": x, "apiKey": "k2", "secret": "X_KEY", "models": ["a"] })).unwrap();
        let second = models(true)["models"][2]["secret"].as_str().unwrap().to_string();
        assert!(
            second.starts_with("X_KEY_")
                && home::secret(&second).as_deref() == Some("k2")
                && home::secret("X_KEY").as_deref() == Some("k1")
        );
        // 勾掉一个、加一个：排在一起，照这家的另一个配；默认的没了换一个；密钥没填就不动
        let from = json!({ "baseURL": x, "secret": "X_KEY" });
        configure(|config| {
            config["engines"][1]["extraBody"] = json!(r#"{"seed":1}"#);
            config["engines"][1]["supportsVision"] = json!(true);
            Ok(())
        })
        .unwrap();
        save_service(&json!({ "from": from, "baseURL": x, "models": ["b", "c"] })).unwrap();
        assert_eq!(
            (names(), default(), home::secret("X_KEY").as_deref()),
            (vec!["b".into(), "c".into(), "a".into()], json!("b"), Some("k1"))
        );
        let c = home::read_json(&home.join("config.json")).unwrap()["engines"][1].clone();
        assert_eq!((c["extraBody"].as_str(), &c["supportsVision"], c["title"].as_str()), (Some(r#"{"seed":1}"#), &Value::Null, Some("c")));
        // 关掉：不列、不用，另外报出来；选着它的会话用默认的；再打开还在
        let b = models(true)["models"][0]["id"].as_str().unwrap().to_string();
        switch_service(&json!({ "baseURL": x, "secret": "X_KEY", "on": false })).unwrap();
        assert_eq!((names(), default()), (vec!["a".into()], json!("a")));
        assert_eq!(models(true)["off"], json!([{ "baseURL": x, "secret": "X_KEY", "key": true, "models": ["b", "c"], "at": 0 }]));
        assert_eq!(home::Model::load_engine(Some(&b)).unwrap().model, "a");
        // 默认的那家关了再开，还是它
        set_default_model(&b).unwrap();
        assert_eq!(default(), "a");
        // 关着也能改；加进来的跟着关着
        save_service(&json!({ "from": from, "baseURL": x, "models": ["b", "c", "d"] })).unwrap();
        assert_eq!((names().len(), models(true)["off"][0]["models"].clone()), (1, json!(["b", "c", "d"])));
        switch_service(&json!({ "baseURL": x, "secret": "X_KEY", "on": true })).unwrap();
        assert_eq!((names().len(), models(true)["off"].clone(), default()), (4, json!([]), json!("b")));
        // 地址、密钥几个一起换：密钥还是那个名字
        save_service(&json!({ "from": from, "baseURL": y, "apiKey": "k3", "models": ["b", "c", "d"] })).unwrap();
        let all = models(true);
        let moved = all["models"].as_array().unwrap().iter().filter(|m| m["baseURL"] == y && m["secret"] == "X_KEY").count();
        assert_eq!((moved, home::secret("X_KEY").as_deref()), (3, Some("k3")));
        // 不要了：没别处用的密钥跟着删，还有人用的留着
        save_service(&json!({ "from": { "baseURL": x, "secret": second }, "baseURL": x, "models": [] })).unwrap();
        assert_eq!((names().len(), home::secret(&second)), (3, None));
        std::fs::write(home.join("mcp.json"), r#"{"mcpServers":{"s":{"env":{"K":"${secret:X_KEY}"}}}}"#).unwrap();
        save_service(&json!({ "from": { "baseURL": y, "secret": "X_KEY" }, "models": [] })).unwrap();
        assert_eq!((names(), home::secret("X_KEY").as_deref()), (vec![], Some("k3")));
        assert!(save_service(&json!({ "from": from, "baseURL": x, "models": ["a"] })).is_err());
        // 写在顶层的那个也算这家的：加别的，用它的密钥；勾掉它
        configure(|config| {
            (config["baseURL"], config["model"], config["apiKey"]) = (json!(x), json!("top"), json!("kt"));
            Ok(())
        })
        .unwrap();
        let from = json!({ "baseURL": x, "secret": "API_X_COM_API_KEY" });
        assert_eq!(models(true)["models"][0]["secret"], from["secret"]);
        save_service(&json!({ "from": from, "baseURL": x, "models": ["top", "new"] })).unwrap();
        let all = models(true);
        assert_eq!((names(), default(), all["models"][1]["key"].clone()), (vec!["top".into(), "new".into()], json!("top"), json!(true)));
        assert_eq!(all["models"][1]["secret"], from["secret"], "还是一家");
        save_service(&json!({ "from": from, "baseURL": y, "apiKey": "k5", "models": ["top", "new", "more"] })).unwrap();
        assert_eq!((names().len(), home::Model::load_engine(Some(TOP)).unwrap().api_key), (3, "k5".to_string()));
        let from = json!({ "baseURL": y, "secret": "API_X_COM_API_KEY" });
        save_service(&json!({ "from": from, "baseURL": y, "models": ["more"] })).unwrap();
        assert_eq!((names(), default()), (vec!["more".into()], json!("more")));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn models_are_added_changed_and_removed() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        let config = || home::read_json(&home.join("config.json")).unwrap();
        assert_eq!(models(true)["models"], json!([]));
        assert!(save_model(&json!({ "baseURL": "api.x.com", "model": "m" })).is_err());
        let id = save_model(&json!({ "baseURL": " https://api.x.com/v1/chat/completions ", "model": "m1", "apiKey": "k1" })).unwrap();
        let listed = models(true);
        let first = &listed["models"][0];
        assert_eq!(
            (first["baseURL"].as_str(), first["title"].as_str(), first["key"].as_bool()),
            (Some("https://api.x.com/v1"), Some("m1"), Some(true))
        );
        assert!(!listed.to_string().contains("k1"), "密钥不出这台");
        assert_eq!(first["secret"], "API_X_COM_API_KEY");
        assert_eq!(home::secret("API_X_COM_API_KEY").as_deref(), Some("k1"));
        // 同名密钥给了别的主机：另起名字
        let other =
            save_model(&json!({ "baseURL": "https://y.com/v1", "model": "m2", "apiKey": "k2", "secret": "API_X_COM_API_KEY" })).unwrap();
        assert_eq!(home::secret("API_X_COM_API_KEY").as_deref(), Some("k1"));
        // 换模型：确认过的不算数；没给密钥的留着
        configure(|config| {
            engine_mut(config, &id).unwrap()["visionChecked"] = json!("https://api.x.com/v1|m1");
            config["mine"] = json!(1);
            Ok(())
        })
        .unwrap();
        save_model(&json!({ "id": id, "baseURL": "https://api.x.com/v1", "model": "m3", "title": "三" })).unwrap();
        assert_eq!((config()["engines"][0]["visionChecked"].clone(), config()["mine"].clone()), (Value::Null, json!(1)));
        assert_eq!(models(true)["models"][0]["key"], true);
        // 细项：定了能不能看图、思考怎么开、额外参数；没给的不动；回到自动
        let detail = |id: &str| models(true)["models"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone();
        let change = |id: &str, more: Value| {
            let mut params = json!({ "id": id, "baseURL": "https://api.x.com/v1", "model": "m3" });
            params.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            save_model(&params)
        };
        let usual = json!({ "vision": "auto", "known": false, "thinking": "auto", "usual": "effort", "extraBody": "", "contextTokens": 0, "context": null, "tier": "auto", "usualTier": "balanced" });
        assert_eq!((detail(&id)["tune"].clone(), detail(&id)["vision"].clone()), (usual.clone(), json!(true)));
        change(&id, json!({ "vision": "no", "thinking": "toggle", "extraBody": r#"{"top_p": 0.9}"# })).unwrap();
        change(&id, json!({})).unwrap();
        let now = detail(&id);
        assert_eq!(
            (now["vision"].clone(), now["levels"].clone(), now["tune"]["vision"].clone()),
            (json!(false), json!(["off", "medium"]), json!("no"))
        );
        assert_eq!((now["tune"]["thinking"].as_str(), now["tune"]["extraBody"].as_str()), (Some("toggle"), Some(r#"{"top_p": 0.9}"#)));
        change(&id, json!({ "tier": "strong" })).unwrap();
        change(&id, json!({})).unwrap();
        assert_eq!((detail(&id)["tune"]["tier"].clone(), config()["engines"][0]["tier"].clone()), (json!("strong"), json!("strong")));
        change(&id, json!({ "tier": "auto" })).unwrap();
        assert!(change(&id, json!({ "tier": "最强" })).is_err() && config()["engines"][0].get("tier").is_none());
        let before = config();
        assert!(change(&id, json!({ "extraBody": "[1]" })).unwrap_err().contains("JSON") && change(&id, json!({ "vision": "?" })).is_err());
        assert_eq!(config(), before, "写错了什么都不改");
        // 最多装多长：填的存成数；服务商报的另外给
        change(&id, json!({ "contextTokens": "256K" })).unwrap();
        change(&id, json!({})).unwrap();
        crate::limits::remember("https://api.x.com/v1", &[json!({ "id": "M3", "context_length": 128_000 })]);
        assert_eq!(
            (config()["engines"][0]["contextTokens"].clone(), home::Model::load_engine(Some(&id)).unwrap().context_tokens),
            (json!(256_000), 256_000)
        );
        assert_eq!(
            (detail(&id)["tune"]["contextTokens"].clone(), detail(&id)["tune"]["context"].clone()),
            (json!(256_000), json!(128_000))
        );
        assert!(change(&id, json!({ "contextTokens": "很长" })).is_err());
        friday_core::context::reset(false, true);
        change(&id, json!({ "vision": "auto", "thinking": "effort", "extraBody": "", "contextTokens": "" })).unwrap();
        change(&id, json!({ "thinking": "auto" })).unwrap();
        assert_eq!(detail(&id)["tune"], usual);
        // 试出来看不了的，留在自动不会忘
        home::remember_vision("https://api.x.com/v1", "m3", false).unwrap();
        change(&id, json!({ "vision": "auto" })).unwrap();
        assert_eq!((detail(&id)["vision"].clone(), detail(&id)["tune"]["known"].clone()), (json!(false), json!(true)));
        // 顶层那个也认
        save_model(&json!({ "id": TOP, "baseURL": "https://t.com/v1", "model": "t", "vision": "no", "thinking": "none", "extraBody": { "seed": 1 } })).unwrap();
        let top = detail(TOP);
        assert_eq!(
            (top["vision"].clone(), top["levels"].clone(), top["tune"]["extraBody"].clone()),
            (json!(false), json!([]), json!(r#"{"seed":1}"#))
        );
        remove_model(TOP).unwrap();
        set_default_model(&other).unwrap();
        assert_eq!(models(false)["default"], other.as_str());
        // 会话选的删了：用默认的；默认的也删了：用剩下的头一个
        let used = |chosen: &str| home::Model::load_engine(Some(chosen)).map(|model| model.model);
        assert_eq!((used(&id), used("删了的")), (Ok("m3".into()), Ok("m2".into())));
        remove_model(&other).unwrap();
        assert_eq!((used(&other), used(TOP)), (Ok("m3".into()), Ok("m3".into())));
        assert_eq!((models(false)["models"].as_array().unwrap().len(), config()["defaultEngine"].clone()), (1, Value::Null));
        assert!(
            set_default_model("没有").is_err() && save_model(&json!({ "id": other, "baseURL": "https://y.com", "model": "m" })).is_err()
        );
        // 默认权限：没选过的会话跟着变，选过的不动
        let (a, b) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
        set_prefs(&b, &json!({ "mode": "auto" })).unwrap();
        assert_eq!((default_mode(None).unwrap()["mode"].clone(), prefs(&a)["mode"].clone()), (json!("auto"), json!("auto")));
        assert_eq!(default_mode(Some("plan")).unwrap()["mode"], "plan");
        assert_eq!(
            (prefs(&a)["mode"].clone(), prefs(&b)["mode"].clone(), config()["mine"].clone()),
            (json!("plan"), json!("auto"), json!(1))
        );
        assert!(default_mode(Some("随便")).is_err() && prefs(&a)["mode"] == "plan");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    #[test]
    fn keeps_the_owners_prompt() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        home::write_json(&home.join("config.json"), &json!({ "model": "m" })).unwrap();
        assert_eq!(own_prompt(None).unwrap()["text"], "");
        assert_eq!(own_prompt(Some(" 先说结论\n")).unwrap()["text"], "先说结论");
        assert_eq!((own_prompt(None).unwrap()["text"].as_str(), home::extra_prompt().as_str()), (Some("先说结论"), "先说结论"));
        // 清掉就没有这一项，别的不动
        own_prompt(Some("")).unwrap();
        assert_eq!(home::read_json(&home.join("config.json")).unwrap(), json!({ "model": "m" }));
        // 哪些事停下来：改一样只动那一样，付费前问不问另记一项；不认识的不改
        assert!(super::stops(Some("别的"), false).is_err());
        super::stops(Some("system"), false).unwrap();
        super::stops(Some("money"), false).unwrap();
        super::stops(Some("system"), true).unwrap();
        let shown = super::stops(Some("paid"), true).unwrap();
        let on = |key: &str| shown["items"].as_array().unwrap().iter().find(|item| item["key"] == key).unwrap()["on"].clone();
        assert_eq!((on("money"), on("system"), on("paid")), (json!(false), json!(true), json!(true)));
        let saved = home::read_json(&home.join("config.json")).unwrap();
        assert_eq!((saved["userStopsOff"].clone(), saved["model"].as_str()), (json!(["money"]), Some("m")));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn branches_come_and_go() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-desk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        home::set_workspace(home.join("work"));
        // 网关记的别的东西不能动
        home::write_json(&path(), &json!({ "pinned": ["x"], "settings": { "other": { "thinking": "low" } } })).unwrap();
        let mut session = Session::new("/w");
        session.history = vec![user("一"), json!({ "role": "assistant", "content": "A" }), user("二")];
        session.save().unwrap();
        assert_eq!(branches(&session), json!([]));

        // 改第二句重发，再改一次：同一处三支
        for text in ["二改", "二再改"] {
            branch(&mut session, 2).unwrap();
            assert_eq!(session.history.len(), 2);
            session.history.push(user(text));
            session.save().unwrap();
        }
        let forks = branches(&session);
        assert_eq!(
            (forks[0]["at"].as_u64(), forks[0]["index"].as_u64(), forks[0]["choices"].as_array().unwrap().len()),
            (Some(2), Some(2), 3)
        );

        // 切回最早那支：先后不变，换下来的那支还在
        let first = forks[0]["choices"][0].as_str().unwrap().to_string();
        select(&mut session, &first).unwrap();
        assert_eq!(session.history[2], user("二"));
        let forks = branches(&session);
        assert_eq!((forks[0]["index"].as_u64(), forks[0]["choices"].as_array().unwrap().len()), (Some(0), 3));
        assert!(Session::load(&first).is_none(), "换上来的那份不用再留");
        let last = forks[0]["choices"][2].as_str().unwrap().to_string();
        assert_eq!(Session::load(&last).unwrap().history[2], user("二再改"));

        // 在第一句上再分：三支在那里只算一个，切过去是最近的那支
        branch(&mut session, 0).unwrap();
        session.history.push(user("重来"));
        session.save().unwrap();
        let forks = branches(&session);
        assert_eq!(forks.as_array().unwrap().len(), 1);
        assert_eq!(
            (forks[0]["at"].as_u64(), forks[0]["index"].as_u64(), forks[0]["choices"].as_array().unwrap().len()),
            (Some(0), Some(1), 2)
        );

        assert!(select(&mut session, "0000").is_err());
        assert!(branch(&mut session, 9).is_err());

        // 选的：和网关同一份、同一种写法
        set_prefs(&session.id, &json!({ "mode": "plan", "team": "workflow", "thinking": "乱写" })).unwrap();
        assert_eq!(
            prefs(&session.id),
            json!({ "mode": "plan", "thinking": null, "engine": null, "team": "workflow", "dirs": [], "allowed": [] })
        );
        let saved = read();
        assert_eq!(saved["settings"][&session.id], json!({ "permissionMode": "plan", "teamMode": "ultra" }));
        assert_eq!((&saved["pinned"], &saved["settings"]["other"]["thinking"]), (&json!(["x"]), &json!("low")));
        // 置顶：大小写不管，重复的不多记，取消只去掉它
        pin("ABC", true).unwrap();
        pin("abc", true).unwrap();
        assert_eq!(pinned(), ["x", "abc"]);
        pin("Abc", false).unwrap();
        assert_eq!(pinned(), ["x"]);

        // 模型：不露地址、密钥；关掉的、没有能力提供的不列
        home::write_json(
            &home.join("config.json"),
            &json!({ "baseURL": "https://a/v1", "apiKey": "密", "model": "m", "defaultEngine": "E1", "engines": [
                { "id": "E1", "title": "快的", "baseURL": "https://b/v1", "model": "b", "thinking": "toggle", "apiKeySecret": "K" },
                { "id": "E2", "title": "关掉的", "baseURL": "https://b/v1", "model": "c", "disabled": true },
                { "id": "E3", "title": "本地的", "baseURL": "power://llm", "model": "d" },
            ]}),
        )
        .unwrap();
        let listed = models(false);
        let ids: Vec<_> = listed["models"].as_array().unwrap().iter().map(|model| model["id"].as_str().unwrap()).collect();
        assert_eq!((ids, listed["default"].as_str()), (vec!["edith", "E1"], Some("E1")));
        assert_eq!(listed["models"][1]["levels"], json!(["off", "medium"]));
        assert!(!["密", "https", "\"K\""].iter().any(|secret| listed.to_string().contains(secret)), "{listed}");

        // 传文件：分两块；名字里的路径不算
        put_file("u1", "../../a b.txt", 0, "5L2g").unwrap();
        let saved = put_file("u1", "../../a b.txt", 3, "5aW9").unwrap();
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "你好");
        assert_eq!(Path::new(&saved), home.join("uploads/u1/a b.txt"));
        // 重发的一块照写；前面的不在了、不够长：不接着写
        put_file("u1", "a b.txt", 3, "5aW9").unwrap();
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "你好");
        assert!(put_file("u1", "a b.txt", 7, "5aW9").unwrap_err().contains("从头传"));
        assert!(put_file("u2", "a b.txt", 3, "5aW9").is_err() && !home.join("uploads/u2").exists());
        assert!(put_file("../x", "a", 0, "").is_err());

        // 文件坏了：不动它
        std::fs::write(path(), "{坏的").unwrap();
        assert!(set_prefs(&session.id, &json!({ "mode": "full" })).is_err());
        assert_eq!(std::fs::read_to_string(path()).unwrap(), "{坏的");
        let _ = std::fs::remove_dir_all(&home);
    }
}
