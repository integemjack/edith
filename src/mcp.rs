//! MCP 服务：大脑直接读配置连（不是能力：MCP 只会被调用、不会主动说话，不用走套接字）。
//! 配置三层，和 Claude Code 一样的写法 `{"mcpServers": {"<名字>": {command, args?, env?, cwd?} | {type: "http", url, headers?}}}`：
//! 全局 `~/.edith/mcp.json` → 项目 `<工作目录>/.mcp.json`（提交进仓库）→ 本地 `<工作目录>/.edith/mcp.local.json`；
//! 同名的后面盖前面，`{"disabled": true}` 关掉前面那层的。字符串里的 `${VAR}`、`${VAR:-默认}` 换成环境变量，
//! `${secret:名字}` 换成密钥库里的（没有看同名的环境变量）。
//! 工具名「<服务名>__<工具名>」；写了 readOnlyHint 的算只读（权限 tools: "read" 时能用）。
//! **用到时再起**（同 Claude Code 的按需加载）：起来时不连；工具清单按配置的哈希记在 `~/.edith/mcp-cache.json`，系统提示里只列名字
//! （deferred.rs），模型用 load_tools 取回定义、或者调用它的工具时才连上；连上后刷新缓存。没连过的服务清单里写「还不知道有哪些工具」。
//! 连着的服务配置改了（地址、令牌换了：Friday 的 devices 能力重启后 edith-friday 改写 mcp.json）：调用时按新配置重连。
//! 服务自己退出了、网关那头忘了会话：下一次用到时重新起。等它的时候点停就不等了；连不上时带上它退出前自己说的（stderr 末尾）。
//! MCP 客户端是 friday-core 的 mcp_client；它的 HTTP 交给宿主发（mcpClient.httpPost 事件），EDITH 就是这个宿主。

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, mpsc};
use std::time::Duration;

use friday_core::{events, mcp_client};
use serde_json::{Map, Value, json};

use crate::capabilities::Layer;
use crate::home;
use crate::permissions::Tools;
use crate::tools::Outcome;

/// 没有「停」可以点的地方（命令行、设置里点检查）
pub static NEVER: AtomicBool = AtomicBool::new(false);

const CONNECT_TIMEOUT_MS: u64 = 60_000;
const PING_TIMEOUT_MS: u64 = 5_000;
const CALL_TIMEOUT_MS: u64 = 10 * 60_000;
pub const SEPARATOR: &str = "__";

/// 一个连着的 MCP 服务
pub struct Limb {
    client: Arc<mcp_client::Client>,
    client_id: u64,
    /// 规整过的 MCP 工具（{name, description?, inputSchema, …}）
    pub tools: Vec<Value>,
    /// 连上时那份配置的哈希：配置改了（地址、令牌换了，比如 Friday 的 devices 能力重启了）就重连
    hash: String,
    /// 上一次没等到它回话（点了停、到点了）：下次用之前先问一声还活着没有
    doubtful: AtomicBool,
}

impl Limb {
    /// 还能用：进程在；上次没等到的，ping 一下，不应就当它卡死了（活着的不重起：浏览器之类的服务有状态）
    fn usable(&self, cancel: &AtomicBool) -> bool {
        if !self.client.is_connected() {
            return false;
        }
        if !self.doubtful.load(Ordering::Relaxed) {
            return true;
        }
        let id = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        let until = std::time::Instant::now() + Duration::from_millis(PING_TIMEOUT_MS);
        let answer =
            unless_stopped(cancel, || self.client.cancel(id), || self.client.request("ping", json!({}), until, PING_TIMEOUT_MS, Some(id)));
        // 不认识 ping 的也会回一个错，算活着
        let alive = !answer.is_err_and(|failure| failure.cancelled || failure.message == mcp_client::timeout_message(PING_TIMEOUT_MS));
        if alive {
            self.doubtful.store(false, Ordering::Relaxed);
        }
        alive || cancel.load(Ordering::Relaxed)
    }
}

static LIMBS: LazyLock<RwLock<BTreeMap<String, Arc<Limb>>>> = LazyLock::new(|| RwLock::new(BTreeMap::new()));

fn layer_path(layer: Layer) -> std::path::PathBuf {
    match layer {
        Layer::Global => home::dir().join("mcp.json"),
        Layer::Project => home::workspace().join(".mcp.json"),
        Layer::Local => home::workspace_data().join("mcp.local.json"),
    }
}

fn read_layer(layer: Layer) -> Map<String, Value> {
    home::read_json(&layer_path(layer)).and_then(|value| value.get("mcpServers").and_then(Value::as_object).cloned()).unwrap_or_default()
}

/// 合并后的配置（名字 → 设置，多一个 scope）
pub fn configs() -> BTreeMap<String, Value> {
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    // 项目、本地两层要这个目录的配置被信任（trust.rs）
    let layers: &[Layer] = if crate::trust::allowed() { &[Layer::Global, Layer::Project, Layer::Local] } else { &[Layer::Global] };
    for &layer in layers {
        for (name, mut item) in read_layer(layer) {
            let name = crate::capabilities::clean_name(&name);
            if name.is_empty() || !item.is_object() {
                continue;
            }
            match merged.get_mut(&name) {
                // 只写了 disabled 之类的：改前面那层的
                Some(existing) if item.get("command").is_none() && item.get("url").is_none() => {
                    for (key, value) in item.as_object().unwrap() {
                        existing[key] = value.clone();
                    }
                }
                _ => {
                    item["scope"] = json!(layer.title());
                    merged.insert(name, item);
                }
            }
        }
    }
    merged
}

// MARK: - 设置页（桌面端）

/// 粘贴的配置、网址、命令行都认：认成 (名字, 配置)。没给名字、配置里也没写时照网址 / 包名起一个
fn understand(name: &str, what: &str) -> Result<Vec<(String, Value)>, String> {
    let what = what.trim();
    let one = |config: Value, fallback: &str| {
        let name = Some(name.trim()).filter(|name| !name.is_empty()).unwrap_or(fallback);
        let clean = crate::capabilities::clean_name(name);
        if clean.is_empty() { Err("给它起个名字（字母、数字、-、_）".to_string()) } else { Ok((clean, config)) }
    };
    if what.starts_with(['{', '"']) {
        // 说明里常见的是整段 mcpServers，也有只贴里面一项的
        let whole = if what.starts_with('"') { format!("{{{}}}", what.trim_end_matches(',')) } else { what.to_string() };
        let mut value: Value = serde_json::from_str(&whole).map_err(|error| format!("这段 JSON 读不懂：{error}"))?;
        for key in ["mcpServers", "servers"] {
            if value[key].is_object() {
                value = value[key].take();
            }
        }
        let config = |value: &Value| value["command"].is_string() || value["url"].is_string();
        if config(&value) {
            return Ok(vec![one(value, "")?]);
        }
        let all: Vec<(String, Value)> = value.as_object().into_iter().flatten().map(|(key, value)| (key.clone(), value.clone())).collect();
        if all.is_empty() || !all.iter().all(|(_, value)| config(value)) {
            return Err("这段 JSON 里没有 MCP 服务（每个要有 command 或 url）".into());
        }
        return match all.len() {
            1 => Ok(vec![one(all[0].1.clone(), &all[0].0)?]),
            _ => Ok(all),
        };
    }
    if what.starts_with("http://") || what.starts_with("https://") {
        let host = what.split("//").nth(1).unwrap_or("").split(['/', ':', '?']).next().unwrap_or("");
        let host = host.trim_start_matches("mcp.").trim_start_matches("www.").split('.').next().unwrap_or("");
        return Ok(vec![one(json!({ "type": "http", "url": what }), host)?]);
    }
    let mut words = crate::commands::split_arguments(what);
    let mut env = Map::new();
    while let Some((key, value)) = words.first().and_then(|word| word.split_once('=')) {
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            break;
        }
        env.insert(key.to_string(), json!(value));
        words.remove(0);
    }
    if words.is_empty() {
        return Err("写上启动它的命令、网址，或者贴一段配置".into());
    }
    // npx -y @某某/server-名字@latest → 名字
    let package = words[1..].iter().find(|word| !word.starts_with('-')).unwrap_or(&words[0]);
    let package = package.rsplit(['/', '\\']).next().unwrap_or("").split('@').next().unwrap_or("");
    let fallback = package.trim_start_matches("server-").trim_start_matches("mcp-").trim_end_matches("-mcp").to_string();
    let mut config = json!({ "command": words[0], "args": words[1..] });
    if !env.is_empty() {
        config["env"] = Value::Object(env);
    }
    Ok(vec![one(config, &fallback)?])
}

/// 加服务（记在全局那层），回加了哪几个；不在这里连
pub fn add(name: &str, what: &str) -> Result<Vec<String>, String> {
    let all = understand(name, what)?;
    let have = configs();
    if let Some((name, _)) = all.iter().find(|(name, _)| have.contains_key(&crate::capabilities::clean_name(name))) {
        return Err(format!("已经有「{name}」了：换个名字，或者先删掉它"));
    }
    all.into_iter().map(|(name, config)| save(&name, config, Layer::Global).map(|_| crate::capabilities::clean_name(&name))).collect()
}

/// 改一个：整段换掉写着它的那层里的，开关照旧；name 和 old 不一样是改名。回新名字
pub fn edit(old: &str, name: &str, what: &str) -> Result<String, String> {
    let (layer, key) = defined_in(old).ok_or(format!("没有 MCP 服务「{old}」"))?;
    let mut all = understand(if name.trim().is_empty() { old } else { name }, what)?;
    if all.len() > 1 {
        return Err("改一个的时候只能写一个服务".into());
    }
    let (name, mut config) = all.remove(0);
    if name != old && configs().contains_key(&name) {
        return Err(format!("已经有「{name}」了：换个名字，或者先删掉它"));
    }
    let object = config.as_object_mut().unwrap();
    object.remove("scope");
    // 开关照文件里原来的：给项目的服务点的「信任」记在本地那层，不跟着写进仓库
    let kept: &[&str] = if layer == Layer::Project { &["disabled", TRUSTED] } else { &["disabled"] };
    for &field in kept {
        object.remove(field);
        if let Some(value) = read_layer(layer).get(&key).and_then(|config| config.get(field)) {
            object.insert(field.into(), value.clone());
        }
    }
    let (url, over) = (address(old), read_layer(Layer::Local).get(&key).cloned());
    // 名字照旧就照文件里的写法
    let to = if name == old { key.clone() } else { name.clone() };
    swap(layer, &key, &to, config)?;
    // 本地那层给它记的开关跟着改名
    if to != key
        && layer != Layer::Local
        && let Some(over) = over
    {
        swap(Layer::Local, &key, &to, over)?;
    }
    detach(old);
    forget_sign_in(url);
    Ok(name)
}

/// 写着它的那层（后面的盖前面的），名字照文件里写的
fn defined_in(name: &str) -> Option<(Layer, String)> {
    let layers: &[Layer] = if crate::trust::allowed() { &[Layer::Local, Layer::Project, Layer::Global] } else { &[Layer::Global] };
    layers.iter().find_map(|&layer| {
        let found = read_layer(layer).into_iter().find(|(key, item)| {
            crate::capabilities::clean_name(key) == name && (item.get("command").is_some() || item.get("url").is_some())
        });
        found.map(|(key, _)| (layer, key))
    })
}

/// 关掉 / 打开
pub fn switch(name: &str, on: bool) -> Result<(), String> {
    set(name, "disabled", !on)?;
    if !on {
        detach(name);
    }
    Ok(())
}

/// 信任它：它的工具不再一次次问
const TRUSTED: &str = "autoApprove";

pub fn trust(name: &str, on: bool) -> Result<(), String> {
    set(name, TRUSTED, on)
}

/// 改一个服务上的一项开关：改写着它的那层；项目的那份提交进了仓库，不改它，记在本地那层
fn set(name: &str, field: &str, to: bool) -> Result<(), String> {
    let (layer, key) = defined_in(name).ok_or(format!("没有 MCP 服务「{name}」"))?;
    let now = |layer: Layer| read_layer(layer).get(&key).cloned().unwrap_or_else(|| json!({}));
    let layer = if layer == Layer::Project { Layer::Local } else { layer };
    let mut config = now(layer);
    // 本地那层盖着前面的：不要的也要写明
    if to || layer == Layer::Local {
        config[field] = json!(to);
    } else {
        config.as_object_mut().unwrap().remove(field);
    }
    write(layer, &key, Some(config))?;
    if configs().get(name).is_some_and(|config| (config[field] == true) != to) {
        let mut over = now(Layer::Local);
        over[field] = json!(to);
        write(Layer::Local, &key, Some(over))?;
    }
    Ok(())
}

/// 删掉：写着它的那层里去掉，本地那层记的开关也去掉
pub fn forget(name: &str) -> Result<(), String> {
    let (layer, key) = defined_in(name).ok_or(format!("没有 MCP 服务「{name}」"))?;
    let url = address(name);
    write(layer, &key, None)?;
    if layer == Layer::Project && read_layer(Layer::Local).contains_key(&key) {
        write(Layer::Local, &key, None)?;
    }
    detach(name);
    forget_sign_in(url);
    Ok(())
}

/// 没有服务再用这个网址：它的登录也忘掉
fn forget_sign_in(url: Result<String, String>) {
    if let Ok(url) = url
        && !configs().keys().any(|name| address(name).as_deref() == Ok(url.as_str()))
    {
        crate::mcp_auth::forget(&url);
    }
}

/// 这个服务的网址（本机起的没有）
fn address(name: &str) -> Result<String, String> {
    let config = configs().remove(name).ok_or(format!("没有 MCP 服务「{name}」"))?;
    config["url"].as_str().map(expand).ok_or("它是本机起的，不用登录".into())
}

/// 登录：开始（回要打开的网页）；浏览器跳回来之后换令牌
pub fn sign_in(name: &str, redirect: &str) -> Result<String, String> {
    let config = configs().remove(name).map(|config| expand_all(&config)).unwrap_or(Value::Null);
    crate::mcp_auth::begin(&address(name)?, &config, redirect)
}

pub fn signed_in(state: &str, code: &str) -> Result<Vec<String>, String> {
    let url = crate::mcp_auth::finish(state, code)?;
    let names: Vec<String> = configs().into_keys().filter(|name| address(name).as_deref() == Ok(url.as_str())).collect();
    for name in &names {
        detach(name);
    }
    Ok(names)
}

pub const NEEDS_SIGN_IN: &str = "要登录";

/// 连上看看有几个工具
pub fn check(name: &str) -> Result<usize, String> {
    // 界面看到「要登录」就给登录按钮
    ensure(name, &NEVER).map_err(|error| if error.contains("Authentication required") { NEEDS_SIGN_IN.to_string() } else { error })?;
    Ok(LIMBS.read().unwrap().get(name).map_or(0, |limb| limb.tools.len()))
}

fn disabled(config: &Value) -> bool {
    config.get("disabled").and_then(Value::as_bool) == Some(true)
}

/// 记进那一层（同名的换掉）
pub fn save(name: &str, config: Value, layer: Layer) -> Result<(), String> {
    let name = crate::capabilities::clean_name(name);
    if name.is_empty() {
        return Err("MCP 服务要有名字（字母、数字、-、_）".into());
    }
    write(layer, &name, Some(config))
}

/// 改那一层里的一项；None 是去掉
fn write(layer: Layer, key: &str, config: Option<Value>) -> Result<(), String> {
    change(layer, |servers| {
        match config {
            Some(config) => servers.insert(key.to_string(), config),
            None => servers.remove(key),
        };
    })
}

/// 那一层里的 from 换成 to（一次写完：改名不会两头落空）
fn swap(layer: Layer, from: &str, to: &str, config: Value) -> Result<(), String> {
    change(layer, |servers| {
        if from != to {
            servers.remove(from);
        }
        servers.insert(to.to_string(), config);
    })
}

/// 文件读不懂时不改（免得把别的都丢了）
fn change(layer: Layer, with: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let _hold = home::hold();
    let path = layer_path(layer);
    if path.exists() && home::read_json(&path).is_none_or(|value| !value.is_object()) {
        return Err(format!("{} 读不懂，没有改", path.display()));
    }
    let mut file = home::read_json(&path).unwrap_or_else(|| json!({}));
    if !file["mcpServers"].is_object() {
        file["mcpServers"] = json!({});
    }
    with(file["mcpServers"].as_object_mut().unwrap());
    let was_trusted = crate::trust::trusted();
    home::write_json(&path, &file)?;
    // 全局的那份常带着密钥（env、请求头）
    if layer == Layer::Global {
        home::only_mine(&path);
    }
    crate::trust::after_own_write(was_trusted);
    Ok(())
}

/// 从那一层去掉；没有返回 false
pub fn remove(name: &str, layer: Layer) -> bool {
    let removed = read_layer(layer).contains_key(name) && write(layer, name, None).is_ok();
    detach(name);
    removed
}

/// `${VAR}`、`${VAR:-默认}` 换成环境变量，`${secret:名字}` 换成密钥
fn expand(text: &str) -> String {
    static VARIABLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\$\{(secret:)?([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").unwrap());
    VARIABLE
        .replace_all(text, |captures: &regex::Captures| {
            let name = &captures[2];
            let found = if captures.get(1).is_some() {
                crate::home::secret(name).or_else(|| crate::secrets::value(name)).filter(|_| !crate::secrets::apart(name))
            } else {
                std::env::var(name).ok()
            };
            found.filter(|value| !value.is_empty()).unwrap_or_else(|| captures.get(3).map_or("", |m| m.as_str()).to_string())
        })
        .into_owned()
}

fn expand_all(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(expand(text)),
        Value::Array(items) => Value::Array(items.iter().map(expand_all).collect()),
        Value::Object(object) => Value::Object(object.iter().map(|(key, value)| (key.clone(), expand_all(value))).collect()),
        other => other.clone(),
    }
}

/// 缓存的工具清单：服务名 → {hash（配置的哈希）, tools}
fn cache_path() -> std::path::PathBuf {
    home::dir().join("mcp-cache.json")
}

/// 配置的哈希（只算起服务用的那些：configs() 加的 scope、开关不算）
fn config_hash(config: &Value) -> String {
    use sha2::Digest;
    let mut config = config.clone();
    if let Some(object) = config.as_object_mut() {
        ["scope", "disabled", TRUSTED].iter().for_each(|field| drop(object.remove(*field)));
    }
    sha2::Sha256::digest(config.to_string().as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn remember_tools(name: &str, config: &Value, tools: &[Value]) {
    let path = cache_path();
    let mut cache = home::read_json(&path).filter(Value::is_object).unwrap_or_else(|| json!({}));
    cache[name] = json!({ "hash": config_hash(config), "tools": tools });
    let _ = home::write_json(&path, &cache);
}

/// 配置里开着的服务：名字 → 配置（不含 scope 等加的字段）
fn enabled() -> Vec<(String, Value)> {
    configs()
        .into_iter()
        .filter(|(_, config)| !disabled(config))
        .map(|(name, mut config)| {
            if let Some(object) = config.as_object_mut() {
                object.remove("scope");
            }
            (name, config)
        })
        .collect()
}

/// 知道工具清单的服务：连着的用实时的，没连的用缓存的（配置变了的缓存不算）
pub fn known() -> Vec<(String, Vec<Value>)> {
    let live: BTreeMap<String, Arc<Limb>> = LIMBS.read().unwrap().clone();
    let cache = home::read_json(&cache_path()).unwrap_or(Value::Null);
    enabled()
        .into_iter()
        .filter_map(|(name, config)| {
            // 连着的用实时的（配置改了也先认它的清单：调用时 ensure 按新配置重连）
            if let Some(limb) = live.get(&name) {
                return Some((name, limb.tools.clone()));
            }
            let cached = &cache[&name];
            (cached["hash"].as_str() == Some(config_hash(&config).as_str()))
                .then(|| (name.clone(), cached["tools"].as_array().cloned().unwrap_or_default()))
        })
        .collect()
}

/// 还不知道有哪些工具的服务（没连过，或者配置改过）
pub fn unknown() -> Vec<String> {
    let known: Vec<String> = known().into_iter().map(|(name, _)| name).collect();
    enabled().into_iter().map(|(name, _)| name).filter(|name| !known.contains(name)).collect()
}

/// 用到时连上（已经连着、配置没改就不动；配置改了、它自己退出了的重连）
pub fn ensure(name: &str, cancel: &AtomicBool) -> Result<(), String> {
    let config =
        enabled().into_iter().find(|(server, _)| server == name).map(|(_, config)| config).ok_or(format!("没有 MCP 服务「{name}」"))?;
    let limb = LIMBS.read().unwrap().get(name).cloned();
    if limb.is_some_and(|limb| limb.hash == config_hash(&config) && limb.usable(cancel)) {
        return Ok(());
    }
    // 连不上的，没有网就等通了再连一次
    attach(name, config, cancel).map(|_| ()).inspect_err(|_| crate::tools::note_away(format!("连不上 MCP 服务「{name}」")))
}

/// 退出前：都断开
pub fn stop_all() {
    let all: Vec<Arc<Limb>> = std::mem::take(&mut *LIMBS.write().unwrap()).into_values().collect();
    for limb in all {
        close(limb.client_id);
    }
}

/// 做 work 的同时看着「停」：点了就 stop（让 work 马上失败回来）
fn unless_stopped<T>(cancel: &AtomicBool, stop: impl Fn() + Send, work: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        scope.spawn(move || {
            while finished.recv_timeout(Duration::from_millis(50)) == Err(mpsc::RecvTimeoutError::Timeout) {
                if cancel.load(Ordering::Relaxed) {
                    stop();
                }
            }
        });
        let result = work();
        drop(done);
        result
    })
}

/// 服务往 stderr 写的末尾一段：出错时带上（少了密钥、装不上包，原因都在这）
static SAID: LazyLock<Mutex<HashMap<u64, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const SAID_CHARS: usize = 600;

fn close(client_id: u64) {
    mcp_client::close(client_id);
    SAID.lock().unwrap().remove(&client_id);
}

/// 出错的话后面带上服务自己说的
fn with_said(client_id: u64, message: String) -> String {
    match SAID.lock().unwrap().get(&client_id).map(|said| said.trim()).filter(|said| !said.is_empty()) {
        Some(said) => format!("{message}\n它说：{said}"),
        None => message,
    }
}

/// 连上一个 MCP 服务（同名的先断开）；name 已经规整过
pub fn attach(name: &str, config: Value, cancel: &AtomicBool) -> Result<Arc<Limb>, String> {
    install_http_host();
    let raw = config.clone();
    let config = expand_all(&config);
    let object = config.as_object().ok_or("MCP 服务的设置要是 JSON 对象")?;
    let name = name.to_string();
    detach(&name);
    let client_id = mcp_client::open("EDITH", home::VERSION);
    let client = mcp_client::get(client_id).ok_or("开不了 MCP 客户端")?;
    // 等的时候点了停：断开它，等着的马上失败
    let tools = match unless_stopped(cancel, || mcp_client::close(client_id), || connect(&client, object)) {
        Ok(tools) => tools,
        Err(message) => {
            let message = message.trim_end_matches(UNSENT).to_string();
            let message = if cancel.load(Ordering::Relaxed) { STOPPED.to_string() } else { with_said(client_id, message) };
            close(client_id);
            return Err(message);
        }
    };
    remember_tools(&name, &raw, &tools);
    let limb = Arc::new(Limb { client, client_id, tools, hash: config_hash(&raw), doubtful: AtomicBool::new(false) });
    let mut limbs = LIMBS.write().unwrap();
    // 别的会话同时在连同一个、先连上了：用它那条，不留两份进程
    if let Some(first) = limbs.get(&name).filter(|first| first.hash == limb.hash && first.client.is_connected()).cloned() {
        drop(limbs);
        close(client_id);
        return Ok(first);
    }
    limbs.insert(name, limb.clone());
    Ok(limb)
}

const STOPPED: &str = "停下了，没有等它";
/// http_post 交回的话后面带着它：还没发过去就没成
const UNSENT: &str = "（还没发过去）";

/// 握手、取工具清单
fn connect(client: &Arc<mcp_client::Client>, object: &Map<String, Value>) -> Result<Vec<Value>, String> {
    if let Some(command) = object.get("command").and_then(Value::as_str) {
        let arguments: Vec<String> = object
            .get("args")
            .and_then(Value::as_array)
            .map(|args| args.iter().filter_map(|arg| arg.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let mut environment: HashMap<String, String> = std::env::vars().collect();
        if let Some(extra) = object.get("env").and_then(Value::as_object) {
            for (key, value) in extra {
                environment.insert(key.clone(), value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()));
            }
        }
        let cwd = object.get("cwd").and_then(Value::as_str).unwrap_or("");
        if !cwd.is_empty() && !std::path::Path::new(cwd).is_dir() {
            return Err(format!("没有这个目录：{cwd}"));
        }
        client.connect_stdio(command, &arguments, &environment, cwd, CONNECT_TIMEOUT_MS, None).map_err(|failure| {
            // 命令找不到时系统只说「No such file or directory」（Windows 上是「program not found」）
            let missing = std::io::Error::from_raw_os_error(2).to_string();
            if failure.message == missing || failure.message == "program not found" {
                format!("找不到命令「{command}」（没装，或者不在 PATH 里）")
            } else {
                failure.message
            }
        })?;
    } else if let Some(url) = object.get("url").and_then(Value::as_str) {
        let headers = object
            .get("headers")
            .and_then(Value::as_object)
            .map(|headers| headers.iter().map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_string())).collect())
            .unwrap_or_default();
        client.connect_http(url, headers, CONNECT_TIMEOUT_MS, None).map_err(|failure| failure.message)?;
    } else {
        return Err("MCP 服务要给 command（本机起的）或 url（HTTP 的）".into());
    }
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = client.list_tools(cursor.as_deref(), CONNECT_TIMEOUT_MS, None).map_err(|failure| failure.message)?;
        // list_tools 已经规整过（再规整一遍会丢掉 readOnlyHint：它从 annotations 里取）
        tools.extend(page.get("tools").and_then(Value::as_array).into_iter().flatten().cloned());
        cursor = page.get("nextCursor").and_then(Value::as_str).filter(|next| !next.is_empty()).map(str::to_string);
        if cursor.is_none() {
            return Ok(tools);
        }
    }
}

/// 断开；没连着返回 false
pub fn detach(name: &str) -> bool {
    let removed = LIMBS.write().unwrap().remove(name);
    if let Some(limb) = &removed {
        close(limb.client_id);
    }
    removed.is_some()
}

pub fn read_only(tool: &Value) -> bool {
    tool.get("readOnlyHint").and_then(Value::as_bool) == Some(true)
}

/// 给模型的、设置里开关的都是这个名字：「<服务名>__<工具名>」，太长的截到 64 个字符
pub fn full_name(server: &str, tool: &Value) -> String {
    format!("{server}{SEPARATOR}{}", tool["name"].as_str().unwrap_or("")).chars().take(64).collect()
}

/// MCP 服务带来的工具定义（OpenAI 格式；只给这一轮许可的）。
/// 没连的服务用缓存的清单（不为了列定义去起服务）
pub fn specs(allowed: &Tools) -> Vec<Value> {
    let mut specs = Vec::new();
    for (server, tools) in known() {
        for tool in &tools {
            let full = full_name(&server, tool);
            if !allowed.allows(&full, read_only(tool)) {
                continue;
            }
            let description = tool.get("description").and_then(Value::as_str).unwrap_or("");
            specs.push(json!({
                "type": "function",
                "function": {
                    "name": full,
                    "description": format!("（MCP 服务「{server}」）{description}"),
                    "parameters": tool.get("inputSchema").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                },
            }));
        }
    }
    specs
}

/// 工具名 → (服务名, 工具)：连着的、缓存的都找；名字截过的按前缀找回原名
fn find(full_name: &str) -> Option<(String, Value)> {
    let (server, rest) = full_name.split_once(SEPARATOR)?;
    let (_, tools) = known().into_iter().find(|(name, _)| name == server)?;
    let tool = tools.into_iter().find(|tool| {
        tool.get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name == rest || (full_name.chars().count() == 64 && name.starts_with(rest)))
    })?;
    Some((server.to_string(), tool))
}

/// 这个服务在设置里点了「自动批准」（配置里 autoApprove: true，Friday 的 设置 › 工具 › MCP 服务）：它的工具不再问
pub fn auto_approved(full_name: &str) -> bool {
    full_name.split_once(SEPARATOR).is_some_and(|(server, _)| configs().get(server).is_some_and(|config| config[TRUSTED] == true))
}

/// 这个工具名是 MCP 服务的工具
pub fn is_tool(full_name: &str) -> bool {
    find(full_name).is_some()
}

/// 这个工具名是 MCP 服务的只读工具
pub fn is_read_only(full_name: &str) -> bool {
    find(full_name).is_some_and(|(_, tool)| read_only(&tool))
}

/// 调 MCP 服务的工具（名字不是它们的返回 None）：服务还没起就先起
pub fn call(full_name: &str, arguments: &Map<String, Value>, cancel: &AtomicBool) -> Option<Outcome> {
    let (server, tool) = find(full_name)?;
    // 没做成像是因为没有网的：只看不改的、还没发过去的才再做一次，别的不知道那边做了没有
    let harmless = read_only(&tool);
    let away = || crate::tools::note_away(format!("MCP 服务「{server}」没做成"));
    let tool = tool.get("name").and_then(Value::as_str).unwrap_or("");
    let mut again = true;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Some(Outcome { ok: false, text: format!("MCP 服务「{server}」：{STOPPED}") });
        }
        if let Err(error) = ensure(&server, cancel) {
            return Some(Outcome { ok: false, text: format!("MCP 服务「{server}」起不来：{error}") });
        }
        let limb = LIMBS.read().unwrap().get(&server).cloned()?;
        let id = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        let result = unless_stopped(
            cancel,
            || limb.client.cancel(id),
            || limb.client.call_tool(tool, Value::Object(arguments.clone()), CALL_TIMEOUT_MS, Some(id)),
        );
        let failure = match result {
            Ok(result) => {
                let failed = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
                // 本机起的那种自己去上网，没上成只会说没做成
                if failed && harmless {
                    away();
                }
                let text = content_text(&result);
                let text = friday_core::tool_files::truncate(if text.is_empty() { "（没有内容）" } else { &text });
                return Some(Outcome { ok: !failed, text });
            }
            Err(failure) => failure,
        };
        if failure.cancelled || failure.message == mcp_client::timeout_message(CALL_TIMEOUT_MS) {
            limb.doubtful.store(true, Ordering::Relaxed);
        }
        if failure.cancelled {
            return Some(Outcome { ok: false, text: format!("MCP 服务「{server}」：{STOPPED}") });
        }
        // HTTP 的服务重启过、不认这个会话了（按规范回 404，有的回 400）：没有执行，重连再试一次
        if again && (failure.message.ends_with("Session expired") || failure.message.ends_with("Bad request")) {
            again = false;
            detach(&server);
            continue;
        }
        let said = failure.message.trim_end_matches(UNSENT);
        if harmless || said != failure.message {
            away();
        }
        return Some(Outcome {
            ok: false, text: format!("MCP 服务「{server}」出错：{}", with_said(limb.client_id, said.to_string()))
        });
    }
}

static NEXT_CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 结果里的内容拼成文字（friday-core 解码过的：{kind, text?, uri?, resourceText?, …}；图片、音频只说有一个）
fn content_text(result: &Value) -> String {
    let mut parts = Vec::new();
    for item in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        let field = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        match item.get("kind").and_then(Value::as_str) {
            Some("text") => parts.push(field("text")),
            Some("image") => parts.push(format!("［图片 {}］", field("mimeType"))),
            Some("audio") => parts.push(format!("［音频 {}］", field("mimeType"))),
            Some("resource") => parts.push(item.get("resourceText").and_then(Value::as_str).map_or_else(|| field("uri"), str::to_string)),
            Some("resource_link") => parts.push(format!("{}（{}）", field("name"), field("uri"))),
            _ => {}
        }
    }
    parts.join("\n")
}

// MARK: - MCP 的 HTTP（friday-core 推 mcpClient.httpPost，这里发出去、把响应一块块交回）

static ABORTED: LazyLock<Mutex<HashMap<(u64, u64), bool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn install_http_host() {
    if events::has_handler() {
        return;
    }
    events::set_handler(Some(Box::new(|message: &str| {
        let Ok(message) = serde_json::from_str::<Value>(message) else { return };
        let data = message.get("data").cloned().unwrap_or(Value::Null);
        let number = |key: &str| data.get(key).and_then(Value::as_u64).unwrap_or(0);
        match message.get("event").and_then(Value::as_str) {
            Some("mcpClient.httpPost") => {
                let (client, post) = (number("client"), number("post"));
                ABORTED.lock().unwrap().insert((client, post), false);
                std::thread::spawn(move || http_post(client, post, &data));
            }
            Some("mcpClient.stderr") => {
                // 断开以后才读到的不记（没人再清它）
                if mcp_client::get(number("client")).is_none() {
                    return;
                }
                let mut all = SAID.lock().unwrap();
                let said = all.entry(number("client")).or_default();
                said.push_str(data["text"].as_str().unwrap_or(""));
                if let Some((from, _)) = said.char_indices().rev().nth(SAID_CHARS) {
                    said.drain(..from);
                }
            }
            Some("mcpClient.httpAbort") => {
                if let Some(flag) = ABORTED.lock().unwrap().get_mut(&(number("client"), number("post"))) {
                    *flag = true;
                }
            }
            _ => {}
        }
    })));
}

fn http_post(client_id: u64, post: u64, data: &Value) {
    let aborted = || ABORTED.lock().unwrap().get(&(client_id, post)).copied().unwrap_or(true);
    let finish = |error: Option<&str>, was_aborted: bool| {
        ABORTED.lock().unwrap().remove(&(client_id, post));
        if let Some(client) = mcp_client::get(client_id) {
            client.http_end(post, error, was_aborted);
        }
    };
    let url = data.get("url").and_then(Value::as_str).unwrap_or("");
    let pairs = data.get("headers").and_then(Value::as_array).into_iter().flatten();
    let headers: Vec<(&str, &str)> = pairs.filter_map(|pair| Some((pair.get(0)?.as_str()?, pair.get(1)?.as_str()?))).collect();
    // 配置里自己写了令牌的照它的；登录过的带上登录来的
    let own = headers.iter().any(|(key, _)| key.eq_ignore_ascii_case("authorization"));
    let send = |token: Option<&str>| {
        crate::lively::unmet();
        let mut request = crate::http::agent().post(url);
        for (key, value) in &headers {
            request = request.header(*key, *value);
        }
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request.send(data.get("body").and_then(Value::as_str).unwrap_or(""))
    };
    let token = if own { None } else { crate::mcp_auth::token(url, None) };
    let mut sent = send(token.as_deref());
    // 令牌被拒了：续一次再试
    if let (Ok(response), Some(used)) = (&sent, &token)
        && response.status().as_u16() == 401
        && let Some(fresh) = crate::mcp_auth::token(url, Some(used))
    {
        sent = send(Some(&fresh));
    }
    let mut response = match sent {
        Ok(response) => response,
        Err(error) => {
            let mark = if crate::http::unsent(&error) { UNSENT } else { "" };
            return finish(Some(&format!("{}{mark}", crate::http::cut_off(&error.to_string()))), false);
        }
    };
    let header = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok()).unwrap_or("").to_string();
    let (content_type, session) = (header("content-type"), header("mcp-session-id"));
    let Some(client) = mcp_client::get(client_id) else { return };
    client.http_head(post, response.status().as_u16() as i64, &content_type, &session);
    let mut reader = response.body_mut().as_reader();
    let mut buffer = [0u8; 8192];
    loop {
        if aborted() {
            return finish(None, true);
        }
        match reader.read(&mut buffer) {
            Ok(0) => return finish(None, false),
            Ok(count) => client.http_data(post, &buffer[..count]),
            Err(error) => return finish(Some(&crate::http::cut_off(&error.to_string())), false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_variables() {
        unsafe { std::env::set_var("EDITH_TEST_TOKEN", "abc") };
        assert_eq!(super::expand("Bearer ${EDITH_TEST_TOKEN}"), "Bearer abc");
        assert_eq!(super::expand("${EDITH_NOPE_X:-def}/x"), "def/x");
        assert_eq!(super::expand("Bearer ${secret:EDITH_TEST_TOKEN}"), "Bearer abc");
    }

    #[test]
    fn project_servers_are_switched_locally() {
        let _one = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        home::set_workspace(root.join("work"));
        let project = home::workspace().join(".mcp.json");
        home::write_json(&project, &json!({ "mcpServers": { "p": { "command": "a" } } })).unwrap();
        crate::trust::grant().unwrap();
        let state = || configs().get("p").map(|config| (config["scope"].as_str().unwrap().to_string(), disabled(config)));
        switch("p", false).unwrap();
        assert_eq!(state(), Some(("项目".into(), true)));
        switch("p", true).unwrap();
        assert_eq!(state(), Some(("项目".into(), false)));
        // 提交进仓库的那份没动
        assert_eq!(home::read_json(&project).unwrap()["mcpServers"]["p"], json!({ "command": "a" }));
        // 信任也记在本地那层：和开关互不相干，改配置时不会带进仓库；不算配置变了
        let hash = || config_hash(&configs()["p"]);
        let before = hash();
        trust("p", true).unwrap();
        switch("p", false).unwrap();
        assert!(auto_approved("p__x") && state().unwrap().1 && hash() == before);
        edit("p", "", r#"{ "command": "b", "autoApprove": true }"#).unwrap();
        assert_eq!(home::read_json(&project).unwrap()["mcpServers"]["p"], json!({ "command": "b" }));
        trust("p", false).unwrap();
        assert!(!auto_approved("p__x") && state().unwrap().1);
        switch("p", true).unwrap();
        edit("p", "", r#"{ "command": "a" }"#).unwrap();
        // 改项目里的那个：改它自己那份，记在本地的开关跟着改名
        switch("p", false).unwrap();
        assert_eq!(edit("p", "q", r#"{ "command": "b", "scope": "项目", "disabled": true }"#).unwrap(), "q");
        assert_eq!(home::read_json(&project).unwrap()["mcpServers"], json!({ "q": { "command": "b" } }));
        assert_eq!((state(), disabled(&configs()["q"]), read_layer(Layer::Local).len()), (None, true, 1));
        assert_eq!(edit("q", "", "a").unwrap(), "q");
        switch("q", true).unwrap();
        edit("q", "p", "a").unwrap();
        assert_eq!(state(), Some(("项目".into(), false)));
        forget("p").unwrap();
        assert_eq!((state(), read_layer(Layer::Local).len()), (None, 0));
        // 全局的被本地那层关着：打开要真的打开
        save("g", json!({ "command": "a" }), Layer::Global).unwrap();
        save("g", json!({ "disabled": true }), Layer::Local).unwrap();
        switch("g", true).unwrap();
        assert!(!disabled(&configs()["g"]));
    }
}
