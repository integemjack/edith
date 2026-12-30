//! 能力：大脑的四肢，讲能力协议（docs/CAPABILITY-PROTOCOL.md）：双向、实时，能力能主动推内容（sense）、交事（ask），
//! 大脑能让它做动作（act）、把干活的过程推给它（event）。
//!
//! 大脑只有一个接口：本机套接字（instance.rs）。**所有能力都从它连进来，都是一级能力**：
//! - 配置里的：大脑起它的程序（给 EDITH_ACCESS / 它专用的 EDITH_ACCESS_TOKEN / EDITH_CAPABILITY），程序自己连进来，
//!   名字就是配置里的（令牌定的，别人抢不走）；它那条连接断了，过一会儿再起它（restart 不是 false 时）；
//! - 它替别人开的（edith-websocket 替远程设备）：同一个令牌加 `as`，名字 `<能力>-<as>`，权限收窄（permissions.relay）；
//! - 自己打开的：终端（edith attach）、桌面端……拿登记里的主令牌，用它回的名字（配置里的名字不给），断开就摘掉。
//!
//! 每条连接能做什么由令牌定（permissions.rs），越权的回 NOT_PERMITTED；它交来的话那一轮只能用它许可的工具。
//!
//! 共用的工具（WebSocket 中转、共享设备、MCP 桥）在 integemjack/edith.tools，本机没有就下载（downloads.rs）。
//!
//! 配置三层（同名的后面盖前面）：全局 `~/.edith/capabilities.json` → 项目 `<工作目录>/.edith/capabilities.json`（提交进仓库）
//! → 本地 `<工作目录>/.edith/capabilities.local.json`（只给自己）：
//! `{"capabilities": [{name, command, args?, env?, cwd?, disabled?, restart?, permissions?}]}`，
//! permissions：`{sense?, ask?, sessions?: "none"|"read"|"all", events?, tools?: "all"|"read"|"none"|[名字…], relay?: {同样几项}}`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::brain::Context;
use crate::home;
use crate::mind::{self, Disposition, Origin, Urgency};
use crate::permissions::{self, Authority, Grant, Sessions};
use crate::protocol::{self, Message};
use crate::sessions::{self, Session};
use crate::tools::Outcome;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// 起了程序后等它连进来多久
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ACTION_TIMEOUT: u64 = 600;
/// 动作的工具名：<能力名>__<动作名>
pub const SEPARATOR: &str = "__";
/// 能被订阅的事件
pub const EVENT_TYPES: &[&str] = &[
    "turn.started",
    "input",
    "text",
    "thinking",
    "tool",
    "result",
    "stats",
    "notice",
    // 别处执行的工具的活动（Claude Code 的智能体跑的，只显示）
    "external",
    "approval",
    // 停下来问用户、要密钥
    "question",
    "done",
    "agent",
    "agent.event",
    "usage",
];

/// 派出去的都了结了、不会再有一轮（见 mind::rested）：同 `changed`，要单独写明
pub const REST: &str = "rest";

/// 会话本身变了（改名、删掉、换分支、排着的话……）：不算在 `*` 里，要单独写明——老的界面不认识，会以为那段会话在干活
pub const CHANGED: &str = "changed";

/// 一个连着的能力
pub struct Capability {
    pub name: String,
    /// initialize 回的 capability（title、version、description）
    pub info: Value,
    pub senses: Vec<Value>,
    /// {name, description, parameters, timeoutSeconds?, exclusive?, holds?, releases?}；它可以随时用 capability.update 换一份
    actions: RwLock<Vec<Value>>,
    pub receives: Vec<String>,
    /// 这条连接能做什么（令牌定的）
    pub grant: Grant,
    /// 它能批准（initialize 回了 approves: true；只有全权的才问它）
    approves: bool,
    /// 它能替用户答题（initialize 回了 asks: true；只有全权的才问它）
    asks: bool,
    /// 它会显示「接着做哪一块」（initialize 回了 offers: true）
    offers: bool,
    /// 它能让用户填密钥（initialize 回了 secrets: true；只有全权的才问它）
    fills: bool,
    /// 只要焦点会话的事件（sessions: "focus"）
    focus_only: bool,
    /// 握手做完了（之前它发来的请求一律回 NOT_INITIALIZED）
    ready: bool,
    /// 它对外开的入口（initialize 回的 endpoints：WebSocket 地址等），登记进 instances/ 让别人找得到
    pub endpoints: Vec<Value>,
    /// 它能给出真地址的模型网址前缀（initialize 回的 models，如 "power://"：Friday 的本地模型；只认全权的）
    models: Vec<String>,
    /// 要它管的钩子时机（initialize 回的 hooks：PreToolUse / PostToolUse / Stop / UserPromptSubmit；只认全权的）
    hooks: Vec<String>,
    /// 常驻、一直连着的（initialize 回 resident: true，如 edith-friday 常驻的那份）：不算有人连着，run --linger 照样按时退
    resident: bool,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, Value>>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    /// 它 ask 的那几轮：这几轮的事件不管订没订都推给它
    asked: Mutex<HashSet<String>>,
    /// 正在做的动作：call → (会话, 轮)（进度推到那一轮）
    acting: Mutex<HashMap<String, (String, String)>>,
    listener: Mutex<Option<u64>>,
    /// 上次给它的会话列表（会话 → 那一行）：`sessions.list` 带 `delta` 的只回变了的
    listed: Mutex<HashMap<String, Listed>>,
}

/// 会话列表里的一行
struct Listed {
    session: Arc<Session>,
    pinned: bool,
    /// 存档里没有的（live）
    live: Map<String, Value>,
}

impl Listed {
    /// 和上次给它的一样：几千段里绝大多数没变过，不用拼出来就知道
    fn same(&self, other: &Listed) -> bool {
        self.pinned == other.pinned
            && self.live == other.live
            && (Arc::ptr_eq(&self.session, &other.session) || self.session.summary() == other.session.summary())
    }

    fn row(&self) -> Value {
        let mut row = self.session.summary();
        if let Some(row) = row.as_object_mut() {
            row.insert("working".into(), json!(self.live.contains_key("turn")));
            row.extend(self.live.clone());
            if self.pinned {
                row.insert("pinned".into(), json!(true));
            }
        }
        row
    }
}

/// 一段会话这会儿在干什么（闲着的是空的）
fn live(id: &str) -> Map<String, Value> {
    let mut live = Map::new();
    // 先看排着的再看在干的：轮到的那句从排着的里拿出来就在干了，倒过来看会两头都没有
    let words = mind::waiting_words(id);
    // 在干的那一轮：哪一轮、交来的原话（后连上来的客户端据此接着显示）
    if let Some((turn, text)) = mind::current(id) {
        let mut turn = json!({ "id": turn, "text": text });
        if let Some(request) = mind::unasked(id) {
            turn["kind"] = json!(crate::next::KIND);
            if !request.is_empty() {
                turn["request"] = json!(request);
            }
        }
        live.insert("turn".into(), turn);
        live.insert("waiting".into(), json!(mind::waiting(id)));
    }
    // 派出去、还没交回的有几件：它自己停下了也写着；它们停着等用户的
    let out = crate::team::out(id);
    if out > 0 {
        live.insert("team".into(), json!(out));
        live.insert("asking".into(), json!(crate::team::asking(id)));
        live.insert("resting".into(), json!(crate::team::resting(id)));
    }
    if mind::awaits(id) {
        live.insert("more".into(), json!(true));
    }
    for (key, words) in ["adding", "queue"].into_iter().zip(words) {
        if !words.is_empty() {
            live.insert(key.into(), json!(words));
        }
    }
    live
}

static CAPABILITIES: LazyLock<RwLock<BTreeMap<String, Arc<Capability>>>> = LazyLock::new(|| RwLock::new(BTreeMap::new()));
/// 大脑按配置起的程序（能力名 → 进程）：退出、去掉能力时结束它
static LAUNCHED: LazyLock<Mutex<HashMap<String, Child>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static STOPPING: AtomicBool = AtomicBool::new(false);
/// 大脑开着门、配置里的能力还没都连进来（expect 到 start_all 完）
static ARRIVING: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
/// 头一句最多等它们这么久：有一个起不来的不能一直拖着
const ARRIVAL: Duration = Duration::from_secs(10);
/// 连接断了时请求的错误说法（批准时据此改问别人 / 等下一个连上来）
const GONE: &str = "能力已经断开";

/// 能力名只留字母、数字、-、_（动作的工具名要合 OpenAI 的规矩）
pub fn clean_name(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    cleaned.trim_matches('_').chars().take(24).collect()
}

/// 配置在哪一层
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Global,
    Project,
    Local,
}

impl Layer {
    pub fn title(self) -> &'static str {
        match self {
            Layer::Global => "全局",
            Layer::Project => "项目",
            Layer::Local => "本地",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Layer::Global => "global",
            Layer::Project => "project",
            Layer::Local => "local",
        }
    }
}

fn layer_path(layer: Layer) -> PathBuf {
    match layer {
        Layer::Global => home::dir().join("capabilities.json"),
        Layer::Project => home::workspace_data().join("capabilities.json"),
        Layer::Local => home::workspace_data().join("capabilities.local.json"),
    }
}

/// 用到的层（工作目录就是家目录时项目层就是全局那个文件，只算一次）；项目、本地两层要这个目录的配置被信任（trust.rs）
fn layers() -> Vec<Layer> {
    let canonical = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let mut layers = vec![Layer::Global];
    if crate::trust::allowed() {
        if canonical(home::dir()) != canonical(home::workspace_data()) {
            layers.push(Layer::Project);
        }
        layers.push(Layer::Local);
    }
    layers
}

fn read_layer(layer: Layer) -> Vec<Value> {
    home::read_json(&layer_path(layer)).and_then(|value| value.get("capabilities").and_then(Value::as_array).cloned()).unwrap_or_default()
}

fn name_of(config: &Value) -> String {
    clean_name(config.get("name").and_then(Value::as_str).unwrap_or(""))
}

/// 合并后的配置：全局 → 项目 → 本地，同名的后面盖前面（只写 `{"name": "x", "disabled": true}` 就是关掉前面那层的 x）；
/// 每项多一个 "scope"：global / project / local
pub fn configs() -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    for layer in layers() {
        for mut item in read_layer(layer) {
            item["scope"] = json!(layer.key());
            let name = name_of(&item);
            match merged.iter_mut().find(|existing| name_of(existing) == name) {
                // 只写了 disabled 之类的：改前面那层的，别的照旧
                Some(existing) if item.get("command").is_none() => {
                    for (key, value) in item.as_object().unwrap() {
                        existing[key] = value.clone();
                    }
                }
                Some(existing) => *existing = item,
                None => merged.push(item),
            }
        }
    }
    merged
}

/// 配置里开着的：名字、那一项
pub fn enabled() -> impl Iterator<Item = (String, Value)> {
    configs().into_iter().filter(|item| item["disabled"] != true).map(|item| (name_of(&item), item))
}

fn enabled_config(name: &str) -> Option<Value> {
    enabled().find(|(one, _)| one == name).map(|(_, item)| item)
}

fn save_layer(layer: Layer, items: &[Value]) -> Result<(), String> {
    home::write_json(&layer_path(layer), &json!({ "capabilities": items }))
}

/// 一层原样的配置（不管信任；升级迁移用）
pub fn raw_layer(layer: Layer) -> Vec<Value> {
    read_layer(layer)
}

/// 原样写回一层（升级迁移用）
pub fn write_raw_layer(layer: Layer, items: &[Value]) -> Result<(), String> {
    save_layer(layer, items)
}

/// 能力的日志：`<项目数据>/logs/<名字>.log`
pub fn log_file(name: &str) -> PathBuf {
    home::project_dir().join("logs").join(format!("{name}.log"))
}

pub fn log_line(name: &str, text: &str) {
    let path = log_file(name);
    // 工作目录没了（改了名，数据已经跟着新的走了）：不在原处再建一份
    if let Some(dir) = path.parent().filter(|_| home::data_workspace().exists()) {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{} {text}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
    if std::env::var_os("EDITH_VERBOSE").is_some() {
        eprintln!("\x1b[2m[{name}] {text}\x1b[0m");
    }
}

/// 要开门了、能力随后才起：这期间说的话先等等（settle）
pub fn expect() {
    *ARRIVING.0.lock().unwrap() = true;
}

/// 等启动时要起的能力都有个结果。界面在它们之前就能连上来，头一句说得快，钩子、它们的动作还没登记：该拦的漏过去
pub fn settle(cancel: &AtomicBool) {
    let until = Instant::now() + ARRIVAL;
    let mut arriving = ARRIVING.0.lock().unwrap();
    while *arriving && Instant::now() < until && !cancel.load(Ordering::Relaxed) {
        arriving = ARRIVING.1.wait_timeout(arriving, Duration::from_millis(100)).unwrap().0;
    }
}

/// 启动时把配置里没关掉的都起来、等它们连进来（接不上的报原因、跳过；会自己重启的过一会儿再试）
pub fn start_all(report: &mut dyn FnMut(String)) {
    STOPPING.store(false, Ordering::Relaxed);
    let wanted: Vec<Value> = configs().into_iter().filter(|config| config.get("disabled").and_then(Value::as_bool) != Some(true)).collect();
    // 一起起、一起等（每个最多 30 秒）
    let (sender, results) = mpsc::channel();
    for config in &wanted {
        let sender = sender.clone();
        let config = config.clone();
        std::thread::spawn(move || {
            let name = name_of(&config);
            let _ = sender.send((name.clone(), config.clone(), launch(&name, &config)));
        });
    }
    drop(sender);
    for (name, config, outcome) in results {
        if let Err(error) = outcome {
            report(format!("能力「{name}」接不上：{error}"));
            if restarts(&config) {
                schedule_restart(name, Duration::from_secs(2));
            }
        }
    }
    *ARRIVING.0.lock().unwrap() = false;
    ARRIVING.1.notify_all();
}

/// 加一个能力：先起来试试，连得进来才记进那一层的配置（同名的换掉）。返回接上后的说明
pub fn add(config: Value, layer: Layer) -> Result<Value, String> {
    let name = name_of(&config);
    let mut stored = config.clone();
    stored["name"] = json!(name);
    stop(&name);
    launch(&name, &stored)?;
    save(stored, layer)?;
    Ok(describe(&name).unwrap_or(Value::Null))
}

/// 只记进配置、不起（这个目录的大脑在别的进程里跑着时用；它重启后生效）
pub fn save(config: Value, layer: Layer) -> Result<(), String> {
    let name = name_of(&config);
    if name.is_empty() {
        return Err("能力要有名字（name：字母、数字、-、_）".into());
    }
    let was_trusted = crate::trust::trusted();
    let mut items = read_layer(layer);
    items.retain(|item| name_of(item) != name);
    items.push(config);
    save_layer(layer, &items)?;
    crate::trust::after_own_write(was_trusted);
    Ok(())
}

/// 去掉一个能力（断开、结束它的程序，并从那一层的配置删掉）；没有这个返回 false
pub fn remove(name: &str, layer: Layer) -> bool {
    let name = clean_name(name);
    let mut items = read_layer(layer);
    let before = items.len();
    items.retain(|item| name_of(item) != name);
    let removed = items.len() != before;
    if removed {
        let was_trusted = crate::trust::trusted();
        let _ = save_layer(layer, &items);
        crate::trust::after_own_write(was_trusted);
    }
    let stopped = stop(&name);
    if enabled_config(&name).is_none() {
        permissions::revoke(&name);
    }
    stopped || removed
}

/// 断开一个、结束大脑起的那个程序（不改配置）
fn stop(name: &str) -> bool {
    let connected = CAPABILITIES.write().unwrap().remove(name);
    if let Some(capability) = &connected {
        capability.shutdown();
    }
    let launched = LAUNCHED.lock().unwrap().remove(name);
    if let Some(child) = launched {
        finish(vec![child]);
    }
    connected.is_some()
}

/// 等进程自己退（最多 3 秒），不退的结束掉
fn finish(mut children: Vec<Child>) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && children.iter_mut().any(|child| matches!(child.try_wait(), Ok(None))) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for mut child in children {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

/// 退出前：通知所有能力、断开，结束大脑起的程序
pub fn stop_all() {
    STOPPING.store(true, Ordering::Relaxed);
    let all: Vec<Arc<Capability>> = std::mem::take(&mut *CAPABILITIES.write().unwrap()).into_values().collect();
    for capability in &all {
        capability.shutdown();
    }
    let children: Vec<Child> = LAUNCHED.lock().unwrap().drain().map(|(_, child)| child).collect();
    finish(children);
    crate::mcp::stop_all();
    crate::sessions::flush();
}

fn restarts(config: &Value) -> bool {
    config.get("restart").and_then(Value::as_bool).unwrap_or(true)
}

fn schedule_restart(name: String, delay: Duration) {
    std::thread::spawn(move || {
        let mut delay = delay;
        loop {
            std::thread::sleep(delay);
            if STOPPING.load(Ordering::Relaxed) || CAPABILITIES.read().unwrap().contains_key(&name) {
                return;
            }
            // 按配置里现在的样子起；已经删掉、关掉的不再起
            let Some(config) = enabled_config(&name) else { return };
            match launch(&name, &config) {
                Ok(()) => {
                    log_line(&name, "重新连上了");
                    return;
                }
                Err(error) => log_line(&name, &format!("重起没成功：{error}")),
            }
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    });
}

/// 起配置里的程序，等它用这个名字连进来（最多 30 秒）。程序可以一直开着（它就是那个能力），也可以让别人替它连进来后自己退出
fn launch(name: &str, config: &Value) -> Result<(), String> {
    if name.is_empty() {
        return Err("能力要有名字（name：字母、数字、-、_）".into());
    }
    let (address, _) = crate::instance::access().ok_or("大脑的套接字还没开")?;
    let token = permissions::token_for(name, config);
    let command =
        config.get("command").and_then(Value::as_str).filter(|command| !command.is_empty()).ok_or("能力要给 command（怎么起它）")?;
    let program = crate::downloads::resolve(command)?;
    let arguments: Vec<String> = config
        .get("args")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter_map(|arg| arg.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let workspace = home::workspace();
    let mut process = Command::new(&program);
    process
        .args(&arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("EDITH_ACCESS", &address)
        .env("EDITH_ACCESS_TOKEN", &token)
        .env("EDITH_CAPABILITY", name)
        .env("EDITH_WORKSPACE", &workspace);
    if let Some(extra) = config.get("env").and_then(Value::as_object) {
        for (key, value) in extra {
            process.env(key, value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()));
        }
    }
    // 没写 cwd 的在工作目录里跑
    match config.get("cwd").and_then(Value::as_str).filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => process.current_dir(cwd),
        None => process.current_dir(&workspace),
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = friday_core::launch::spawn(&mut process).map_err(|error| format!("起不了 {command}：{error}"))?;
    // 它的输出都记进日志
    for pipe in [
        child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let name = name.to_string();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                log_line(&name, &line);
            }
        });
    }
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    let mut exited: Option<std::process::ExitStatus> = None;
    loop {
        if CAPABILITIES.read().unwrap().contains_key(name) {
            break;
        }
        if exited.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            // 退出码不是 0：起不来；是 0：多半是让别人替它连（启动器），接着等
            if !status.success() {
                return Err(format!("{command} 退出了（{status}），没连进来（日志在 {}）", log_file(name).display()));
            }
            exited = Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{command} 起来了，但 {} 秒内没用「{name}」这个名字连进来（日志在 {}）",
                LAUNCH_TIMEOUT.as_secs(),
                log_file(name).display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if exited.is_none() {
        let old = LAUNCHED.lock().unwrap().insert(name.to_string(), child);
        if let Some(old) = old {
            finish(vec![old]);
        }
    }
    Ok(())
}

/// 连进来的一个（instance.rs 接到、认出令牌后调）：握手。名字令牌定了的用它（配置里的能力已经连着就不收），
/// 主令牌的用它回的 name（重名的、和配置里的能力重名的加编号）
pub fn accept(reader: Box<dyn Read + Send>, mut writer: Box<dyn Write + Send>, authority: Authority) -> Result<Arc<Capability>, String> {
    if let Some(name) = &authority.name
        && !authority.relayed
        && CAPABILITIES.read().unwrap().contains_key(name)
    {
        let refusal = protocol::error(
            &Value::Null,
            protocol::NOT_PERMITTED,
            &format!("「{name}」已经连着：一个令牌只能有一条自己的连接（替别人连用 auth 的 as）"),
        );
        let _ = writeln!(writer, "{refusal}");
        return Err(format!("「{name}」已经连着"));
    }
    handshake(writer, reader, authority)
}

/// 客人找自己名下的会话、没有就建，一次只走一句（prepare）
static GUEST: Mutex<()> = Mutex::new(());

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// 回话里的 actions（名字只能是字母、数字、-、_，不合规的忽略）
fn parse_actions(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|action| action.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty() && clean_name(name) == name))
        .cloned()
        .collect()
}

/// 取名到登记那一段一次只走一条连接（handshake）
static NAMING: Mutex<()> = Mutex::new(());

/// 用一个不重名的名字：想要的已经被占了（连着的、主令牌的连接还不能用配置里的名字）就加 -2、-3……
fn unique_name(wanted: &str, reserve_configured: bool) -> String {
    let base = {
        let cleaned = clean_name(wanted);
        if cleaned.is_empty() { "client".to_string() } else { cleaned }
    };
    let configured: HashSet<String> = if reserve_configured { configs().iter().map(name_of).collect() } else { HashSet::new() };
    let taken = |name: &str| CAPABILITIES.read().unwrap().contains_key(name) || configured.contains(name);
    if !taken(&base) {
        return base;
    }
    (2..).map(|index| format!("{base}-{index}")).find(|name| !taken(name)).unwrap()
}

/// 握手（EDITH 发 initialize、它回话、EDITH 发 initialized）并登记
fn handshake(writer: Box<dyn Write + Send>, reader: Box<dyn Read + Send>, authority: Authority) -> Result<Arc<Capability>, String> {
    // 握手前先用一个临时的壳收发（还不知道它报了什么）
    let shell = Arc::new(Capability {
        name: "connecting".into(),
        info: Value::Null,
        senses: Vec::new(),
        actions: RwLock::new(Vec::new()),
        receives: Vec::new(),
        grant: authority.grant.clone(),
        approves: false,
        asks: false,
        offers: false,
        fills: false,
        focus_only: false,
        ready: false,
        endpoints: Vec::new(),
        models: Vec::new(),
        hooks: Vec::new(),
        resident: false,
        writer: Mutex::new(Some(writer)),
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        alive: AtomicBool::new(true),
        asked: Mutex::new(HashSet::new()),
        acting: Mutex::new(HashMap::new()),
        listener: Mutex::new(None),
        listed: Mutex::new(HashMap::new()),
    });
    let current: Arc<Mutex<Weak<Capability>>> = Arc::new(Mutex::new(Arc::downgrade(&shell)));
    // 回了话紧跟着就来的请求等登记完再办（initialize 里的 early）；没登记成，这头跟着没了，那边也不再等
    let (registered, met) = mpsc::channel::<()>();
    {
        let current = current.clone();
        std::thread::spawn(move || read_loop(reader, current, met));
    }
    let model = crate::home::Model::load().map(|model| model.model).unwrap_or_default();
    let params = json!({
        "protocolVersion": protocol::VERSION,
        "brain": {
            "name": "EDITH",
            "version": home::VERSION,
            "model": model,
            "id": crate::instance::brain_id(),
            "workspace": home::workspace_name(&home::workspace()),
        },
        "name": authority.name.clone().unwrap_or_default(),
        "focus": mind::focus(),
        "grant": authority.grant.to_json(),
        "early": true,
        // sense 认 once（同一句不说两遍）和 at（改了重发）
        "once": true,
    });
    let reply = match shell.request("initialize", params, HANDSHAKE_TIMEOUT, None) {
        Ok(reply) => reply,
        Err(error) => {
            *shell.writer.lock().unwrap() = None;
            return Err(format!("握手没成功：{}", error_text(&error)));
        }
    };
    // 取不重名的名字到登记进表是一段：两条连接同时握手（两个 Friday 客户端一起连上）时不会都叫同一个名字、后登记的把前一条挤掉
    let naming = NAMING.lock().unwrap();
    let name = match &authority.name {
        // 中转的子连接可能重名（同一台设备连了两次）：加编号
        Some(fixed) if authority.relayed => unique_name(fixed, false),
        Some(fixed) => fixed.clone(),
        None => unique_name(reply.get("name").and_then(Value::as_str).unwrap_or("client"), true),
    };
    let name = name.as_str();
    let actions = parse_actions(reply.get("actions"));
    let receives: Vec<String> = reply
        .get("receives")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .flat_map(|kind| if kind == "*" { EVENT_TYPES.iter().map(|kind| kind.to_string()).collect() } else { vec![kind.to_string()] })
        .collect();
    let capability = Arc::new(Capability {
        name: name.to_string(),
        info: reply.get("capability").cloned().unwrap_or(Value::Null),
        senses: reply.get("senses").and_then(Value::as_array).cloned().unwrap_or_default(),
        actions: RwLock::new(actions),
        receives,
        grant: authority.grant,
        approves: reply.get("approves").and_then(Value::as_bool) == Some(true),
        asks: reply.get("asks").and_then(Value::as_bool) == Some(true),
        offers: reply.get("offers").and_then(Value::as_bool) == Some(true),
        fills: reply.get("secrets").and_then(Value::as_bool) == Some(true),
        focus_only: reply.get("sessions").and_then(Value::as_str) == Some("focus"),
        ready: true,
        endpoints: reply.get("endpoints").and_then(Value::as_array).cloned().unwrap_or_default(),
        models: strings(reply.get("models")),
        hooks: strings(reply.get("hooks")),
        resident: reply.get("resident").and_then(Value::as_bool).unwrap_or(false),
        writer: Mutex::new(shell.writer.lock().unwrap().take()),
        pending: Mutex::new(std::mem::take(&mut *shell.pending.lock().unwrap())),
        next_id: AtomicU64::new(shell.next_id.load(Ordering::Relaxed)),
        alive: AtomicBool::new(true),
        asked: Mutex::new(HashSet::new()),
        acting: Mutex::new(HashMap::new()),
        listener: Mutex::new(None),
        listed: Mutex::new(HashMap::new()),
    });
    if let Some(minutes) = reply["utcOffset"].as_i64().filter(|_| capability.full()) {
        crate::clock::told(minutes);
    }
    *current.lock().unwrap() = Arc::downgrade(&capability);
    // 事件：订了的类型、它自己 ask 的那几轮
    let weak = Arc::downgrade(&capability);
    let listener = mind::listen(move |envelope| {
        let Some(capability) = weak.upgrade() else { return };
        capability.deliver(envelope);
    });
    *capability.listener.lock().unwrap() = Some(listener);
    CAPABILITIES.write().unwrap().insert(name.to_string(), capability.clone());
    drop(naming);
    capability.notify("initialized", json!({}));
    drop(registered);
    crate::instance::refresh();
    log_line(
        name,
        &format!(
            "连上了：{} 个动作，感知 {} 种，订了 {} 种事件",
            capability.actions().len(),
            capability.senses.len(),
            capability.receives.len()
        ),
    );
    Ok(capability)
}

fn error_text(error: &Value) -> String {
    error.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| error.to_string())
}

/// 读它的标准输出：一行一条
fn read_loop(reader: Box<dyn Read + Send>, current: Arc<Mutex<Weak<Capability>>>, met: mpsc::Receiver<()>) {
    for line in BufReader::new(reader).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Some(capability) = current.lock().unwrap().upgrade() else { break };
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(_) => {
                capability.send(&protocol::error(&Value::Null, protocol::PARSE_ERROR, "不是一行 JSON"));
                log_line(&capability.name, &format!("读不懂：{}", line.chars().take(200).collect::<String>()));
                continue;
            }
        };
        match protocol::classify(&message) {
            Message::Response { id, outcome } => {
                let sender = id.as_u64().and_then(|id| capability.pending.lock().unwrap().remove(&id));
                if let Some(sender) = sender {
                    let _ = sender.send(outcome.cloned().map_err(Clone::clone));
                    if !capability.ready {
                        drop(capability);
                        let _ = met.recv();
                    }
                }
            }
            Message::Request { id, method, params } => {
                let (id, method, params) = (id.clone(), method.to_string(), params.clone());
                std::thread::spawn(move || {
                    // 给整份的：抄的时候起，发出去了才放
                    let mut held = None;
                    let handled = home::guarded(|| capability.handle(&method, &params, &mut held));
                    let reply = match handled.unwrap_or_else(|message| Err((protocol::INTERNAL_ERROR, message))) {
                        Ok(result) => protocol::result(&id, result),
                        Err((code, message)) => protocol::error(&id, code, &message),
                    };
                    capability.send(&reply);
                    drop(held);
                });
            }
            Message::Notification { method, params } => capability.handle_notification(method, params),
            Message::Invalid => {
                capability.send(&protocol::error(&Value::Null, protocol::INVALID_REQUEST, "不是 JSON-RPC 2.0 消息"));
            }
        }
    }
    // 断开了：摘掉
    let capability = current.lock().unwrap().upgrade();
    if let Some(capability) = capability {
        capability.ended();
    }
}

type Failure = (i64, String);

/// 模型表里有没有标着「新」的
fn any_new(all: &Value) -> bool {
    all["models"].as_array().into_iter().flatten().any(|model| model["new"] == true)
}

fn invalid(message: impl Into<String>) -> Failure {
    (protocol::INVALID_PARAMS, message.into())
}

impl Capability {
    /// 现在的动作
    fn actions(&self) -> Vec<Value> {
        self.actions.read().unwrap().clone()
    }

    fn send(&self, message: &Value) -> bool {
        let mut writer = self.writer.lock().unwrap();
        let Some(pipe) = writer.as_mut() else { return false };
        // 一次写完：writeln 直接写是一小截一小截的，套接字上后面的要等对方回执（Linux 上每条晚 40 毫秒）
        let ok = pipe.write_all(format!("{message}\n").as_bytes()).and_then(|_| pipe.flush()).is_ok();
        if !ok {
            *writer = None;
        }
        ok
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&protocol::notification(method, params));
    }

    /// 发请求等回话（cancel：等的时候被停下就不等了）
    fn request(&self, method: &str, params: Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, sender);
        if !self.send(&protocol::request(id, method, params)) {
            self.pending.lock().unwrap().remove(&id);
            return Err(json!({ "code": protocol::INTERNAL_ERROR, "message": GONE }));
        }
        let asked = Instant::now();
        let deadline = asked + timeout;
        loop {
            match receiver.recv_timeout(glance(asked)) {
                Ok(outcome) => return outcome,
                Err(RecvTimeoutError::Disconnected) => return Err(json!({ "code": protocol::INTERNAL_ERROR, "message": GONE })),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
                self.pending.lock().unwrap().remove(&id);
                return Err(json!({ "code": protocol::CANCELLED, "message": "已停下" }));
            }
            if Instant::now() >= deadline {
                self.pending.lock().unwrap().remove(&id);
                return Err(json!({ "code": protocol::INTERNAL_ERROR, "message": format!("等了 {} 秒没回话", timeout.as_secs()) }));
            }
        }
    }

    /// 做成了的这件事让哪段会话变了、变了什么：告诉别的连接（自己改的自己知道）
    fn tell(&self, method: &str, params: &Value, reply: &Value) {
        // 模型表不属于哪段会话：会话是空的
        if matches!(
            method,
            "models.save" | "models.remove" | "models.default" | "models.fallback" | "models.agents" | "models.service" | "models.switch"
        ) || method == "sessions.touch" && params["what"] == "models"
            || method == "models.list" && params["look"] == true && any_new(reply)
        {
            return mind::emit("", "", CHANGED, json!({ "what": "models", "by": self.name }));
        }
        let what = match method {
            "sessions.rename" | "sessions.pin" | "sessions.create" => "list",
            "sessions.fork" if params["hidden"] != true => "list",
            "sessions.dequeue" if reply["removed"] == true => "list",
            // 停了，排着的也清掉了
            "sessions.stop" if reply["stopping"] == true => "list",
            "sense" if ["queued", "interjected"].iter().any(|how| reply["disposition"] == *how) => "list",
            "sessions.prefs" if params.as_object().is_some_and(|params| params.keys().any(|key| !["id", "parent"].contains(&&**key))) => {
                "prefs"
            }
            "sessions.branch" | "sessions.select" | "sessions.truncate" | "sessions.copy" => "history",
            "sessions.remove" if reply["removed"] == true => "gone",
            "changes.revert" => "files",
            // 直接改了 friday.json、存档的（edith-friday）自己来说
            "sessions.touch" => params["what"].as_str().filter(|what| ["list", "prefs", "history"].contains(what)).unwrap_or("list"),
            _ => return,
        };
        // 新的一段的 id 在回话里；sense 可以不给会话
        let from = if matches!(method, "sessions.fork" | "sessions.create") { reply } else { params };
        let Some(id) = from["id"].as_str().or(reply["session"].as_str()).or(params["session"].as_str()) else { return };
        let id = id.to_lowercase();
        // 藏起来的（分出去的一支、助手自己的）不在谁的列表里
        if !sessions::owner_of(&id).starts_with('#') {
            mind::emit(&id, "", CHANGED, json!({ "what": what, "by": self.name }));
        }
    }

    fn deliver(&self, envelope: &mind::Envelope) {
        if envelope.kind == CHANGED && envelope.data["by"] == self.name.as_str() {
            return;
        }
        let asked = self.asked.lock().unwrap().contains(&envelope.turn);
        let subscribed = self.grant.events
            && self.receives.iter().any(|kind| kind == envelope.kind)
            && (!self.focus_only || envelope.session == mind::focus())
            && self.owns(&envelope.session);
        if asked || subscribed {
            self.notify("event", envelope.to_json());
        }
        if asked && envelope.kind == "done" {
            self.asked.lock().unwrap().remove(&envelope.turn);
        }
    }

    fn origin(&self, params: &Value) -> Origin {
        // user：用户自己打的字（Friday 客户端、edith attach），交给模型时不包「由能力传来」——只有全权的连接能这样说，
        // 客人说 user 照样当能力传来的；agent 是子智能体交回的专用说法，能力不能冒用
        let kind = match params.get("kind").and_then(Value::as_str).unwrap_or("") {
            "user" if !self.full() => "message",
            "agent" | "session" => "message",
            kind => kind,
        };
        // 权限模式、思考档位、模型、附图：只有全权的连接说了算（客人不能替自己放开审批，也不能拿这台的文件给模型看）
        let full = self.full();
        let images = params
            .get("images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|path| full && Path::new(path).is_file())
            .map(str::to_string)
            .collect();
        Origin {
            capability: self.name.clone(),
            kind: kind.to_string(),
            from: params.get("from").and_then(Value::as_str).unwrap_or("").to_string(),
            tools: self.grant.tools.clone(),
            prefs: if full { crate::brain::Prefs::from_params(params) } else { Default::default() },
            images,
            commands: full && params["commands"] == true,
            between: Default::default(),
            turns: Vec::new(),
            once: params["once"].as_str().filter(|once| once.len() <= 64).unwrap_or("").to_string(),
        }
    }

    /// 权限全开（主人、没收窄的能力）：和终端共用会话。不全的是「客人」：只能用自己名下的会话、只收自己会话的事件——
    /// 不然它交来的话进了主人的会话历史，之后全权的那一轮照样看得到（借权注入），它也能看主人的全部对话
    fn full(&self) -> bool {
        self.grant.tools == permissions::Tools::All && self.grant.sessions == Sessions::All
    }

    /// 模型地址归不归它管
    fn serves(&self, base_url: &str) -> bool {
        self.full() && self.models.iter().any(|prefix| base_url.starts_with(prefix.as_str()))
    }

    /// 客人能不能碰这个会话
    fn owns(&self, session: &str) -> bool {
        self.full() || sessions::owner_of(session) == self.name
    }

    /// 客人的新会话（记在它名下）
    fn guest_session(&self) -> Result<String, Failure> {
        let mut session = Session::new(&focus_cwd());
        session.owner = self.name.clone();
        session.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
        Ok(session.id)
    }

    /// 这条连接能不能做这件事
    fn permitted(&self, method: &str) -> Result<(), Failure> {
        let allowed = match method {
            "sense" => self.grant.sense,
            "ask" => self.grant.ask,
            "sessions.list" | "sessions.get" | "agents.list" | "changes.list" | "changes.diff" | "tools.list" => {
                self.grant.sessions >= Sessions::Read
            }
            "sessions.create" | "sessions.focus" | "sessions.stop" | "sessions.remove" | "sessions.dequeue" | "sessions.fork"
            | "sessions.truncate" | "sessions.copy" | "agents.stop" | "agents.send" | "agents.dequeue" | "changes.revert" => {
                self.grant.sessions == Sessions::All
            }
            _ => true,
        };
        if allowed {
            Ok(())
        } else {
            Err((protocol::NOT_PERMITTED, format!("没有权限：「{}」不能 {method}（权限在能力配置的 permissions 里）", self.name)))
        }
    }

    /// 参数里写着连下面的几段一起（kids）：是哪几段
    fn kids(&self, id: &str, params: &Value, besides: &[String]) -> Vec<String> {
        let mut kids = if params["kids"] == true { sessions::below(id, besides) } else { Vec::new() };
        kids.retain(|kid| self.owns(kid));
        kids
    }

    fn handle(&self, method: &str, params: &Value, held: &mut Option<mind::Steady>) -> Result<Value, Failure> {
        let reply = self.perform(method, params, held)?;
        self.tell(method, params, &reply);
        Ok(reply)
    }

    fn perform(&self, method: &str, params: &Value, held: &mut Option<mind::Steady>) -> Result<Value, Failure> {
        if !self.ready && method != "ping" {
            return Err((protocol::NOT_INITIALIZED, "还没握手：等 EDITH 的 initialize、回了话再发".into()));
        }
        self.permitted(method)?;
        match method {
            "ping" => Ok(json!({})),
            "sense" => self.sense(params),
            "ask" => self.ask(params),
            // 桌面客户端要的（desk.rs）：都只给全权的连接
            "models.list" | "models.save" | "models.remove" | "models.default" | "models.offered" | "models.fallback" | "models.agents"
            | "models.service" | "models.switch" | "sessions.retry" | "modes.default" | "prompt.own" | "prompt.stops"
            | "sessions.prefs" | "sessions.branches" | "sessions.branch" | "sessions.select" | "sessions.rename" | "sessions.search"
            | "sessions.elsewhere" | "files.put" | "files.get" | "files.find" | "files.list" | "commands.list" | "tools.switch"
            | "workspace.branch" | "mcp.add" | "mcp.edit" | "mcp.switch" | "mcp.trust" | "mcp.remove" | "mcp.check" | "mcp.login"
            | "mcp.login.finish" | "memory.list" | "memory.add" | "memory.set" | "memory.remove" | "import.list" | "import.take"
            | "defs.list" | "defs.get" | "defs.save" | "defs.remove" | "sessions.pin" | "sessions.touch" | "secrets.list"
            | "secrets.set" | "secrets.remove" | "secrets.release" | "secrets.scan" | "secrets.sweep" | "space.list" | "space.clear"
            | "sessions.strays" | "sessions.adopt"
                if !self.full() =>
            {
                Err((protocol::NOT_PERMITTED, format!("没有权限：只有全权的连接能 {method}")))
            }
            "models.list" => {
                let all = crate::desk::models(params["details"].as_bool().unwrap_or(false));
                // 打开了模型菜单：看过就不再标「新」，顺便看看各家有没有又出新的
                if params["look"] == true {
                    if any_new(&all) {
                        crate::desk::seen_new().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                    }
                    crate::limits::look();
                }
                Ok(all)
            }
            "models.save" => Ok(json!({ "id": crate::desk::save_model(params).map_err(invalid)? })),
            "models.remove" | "models.default" => {
                let id = params["id"].as_str().ok_or_else(|| invalid("要给 id"))?;
                let change = if method == "models.remove" { crate::desk::remove_model } else { crate::desk::set_default_model };
                change(id).map_err(invalid)?;
                Ok(json!({}))
            }
            "models.service" => crate::desk::save_service(params).map(|_| json!({})).map_err(invalid),
            "models.switch" => crate::desk::switch_service(params).map(|_| json!({})).map_err(invalid),
            "models.fallback" => crate::desk::set_fallback(params).map(|_| json!({})).map_err(invalid),
            // 子智能体用哪个模型：id 空的是和对话一样、auto 按活挑
            "models.agents" => crate::staff::set(params["id"].as_str().unwrap_or("")).map(|_| json!({})).map_err(invalid),
            "sessions.retry" => {
                let retrying =
                    crate::standin::nudge(params["id"].as_str().unwrap_or(""), params["agent"].as_str(), params["engine"].as_str());
                Ok(json!({ "retrying": retrying }))
            }
            // 新会话默认的权限模式、做完一轮有下一块时自动继续：给了哪样改哪样
            "modes.default" => {
                let mut now = crate::desk::default_mode(params["mode"].as_str()).map_err(invalid)?;
                now["autoContinue"] = json!(crate::next::auto(params["autoContinue"].as_bool()).map_err(invalid)?);
                Ok(now)
            }
            "prompt.stops" => crate::desk::stops(params["key"].as_str(), params["on"] == true).map_err(invalid),
            "prompt.own" => crate::desk::own_prompt(params["text"].as_str()).map_err(invalid),
            "tools.switch" | "mcp.add" | "mcp.edit" | "mcp.switch" | "mcp.trust" | "mcp.remove" | "mcp.check" | "mcp.login"
            | "mcp.login.finish" | "memory.list" | "memory.add" | "memory.set" | "memory.remove" | "import.list" | "import.take" => {
                crate::desk::settings(method, params).map_err(invalid)
            }
            "secrets.list" | "secrets.set" | "secrets.remove" | "secrets.release" | "secrets.scan" | "secrets.sweep" => {
                crate::secrets::serve(method, params).map_err(invalid)
            }
            "space.list" => crate::space::list().map_err(|message| (protocol::INTERNAL_ERROR, message)),
            "space.clear" => crate::space::clear(params["id"].as_str().unwrap_or("")).map_err(invalid),
            "defs.list" => Ok(crate::defs::list()),
            "defs.get" => crate::defs::get(params).map_err(invalid),
            "defs.save" => crate::defs::save(params).map(|_| json!({})).map_err(invalid),
            "defs.remove" => crate::defs::remove(params).map(|_| json!({})).map_err(invalid),
            "sessions.search" => Ok(Value::Array(sessions::search(params["query"].as_str().unwrap_or("")))),
            "sessions.elsewhere" => Ok(Value::Array(sessions::elsewhere())),
            "sessions.strays" => Ok(Value::Array(crate::moved::strays())),
            "sessions.adopt" => {
                let dir = params["dir"].as_str().ok_or_else(|| invalid("要给 dir"))?;
                Ok(json!({ "count": crate::moved::adopt(dir).map_err(|message| (protocol::INTERNAL_ERROR, message))? }))
            }
            "commands.list" => Ok(crate::commands::list()),
            "workspace.branch" => Ok(json!({ "branch": crate::git::current() })),
            "files.find" => {
                let dirs = params["session"].as_str().and_then(|id| crate::desk::chosen_prefs(id).dirs).unwrap_or_default();
                Ok(json!(crate::commands::files(params["query"].as_str().unwrap_or(""), &dirs, 50)))
            }
            "models.offered" => Ok(json!({ "models": crate::desk::offered_models(params).map_err(invalid)? })),
            "sessions.touch" => Ok(json!({})),
            "sessions.pin" => {
                let id = params["id"].as_str().ok_or_else(|| invalid("要给 id"))?;
                let session = Session::find(id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                crate::desk::pin(&session.id, params["pinned"].as_bool().unwrap_or(true))
                    .map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                Ok(json!({}))
            }
            "sessions.rename" => {
                let id = params["id"].as_str().ok_or_else(|| invalid("要给 id"))?;
                let title =
                    params["title"].as_str().map(|title| title.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
                let title: String = title.chars().take(200).collect();
                if title.is_empty() {
                    return Err(invalid("名字不能是空的"));
                }
                let mut session = Session::find(id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                // 在干着也能改：存档只追加，这里只多一行标题，那一轮手里的标题没变就不会再写
                session.rename(&title).map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                Ok(json!({ "title": title }))
            }
            "files.list" => {
                let path = params["path"].as_str().ok_or_else(|| invalid("要给 path"))?;
                crate::desk::list_dir(path).map_err(invalid)
            }
            "files.get" => {
                let path = params["path"].as_str().ok_or_else(|| invalid("要给 path"))?;
                crate::desk::get_file(path, params["offset"].as_u64().unwrap_or(0), params["limit"].as_u64()).map_err(invalid)
            }
            "files.put" => {
                let text = |key: &str| params[key].as_str().unwrap_or("");
                let offset = params["offset"].as_u64().unwrap_or(0);
                let path = crate::desk::put_file(text("id"), text("name"), offset, text("data")).map_err(invalid)?;
                Ok(json!({ "path": path }))
            }
            "sessions.prefs" => {
                let id =
                    params["id"].as_str().filter(|id| uuid::Uuid::parse_str(id).is_ok()).ok_or_else(|| invalid("id 要是会话的 UUID"))?;
                crate::desk::set_prefs(id, params).map_err(invalid)?;
                let mut all = crate::desk::prefs(id);
                // 还没建出来的子会话：建好了会照上级的
                if let Some(parent) = params["parent"].as_str().filter(|_| crate::desk::chosen_prefs(id).dirs.is_none()) {
                    all["dirs"] = crate::desk::prefs(parent)["dirs"].clone();
                }
                Ok(all)
            }
            "sessions.branches" | "sessions.branch" | "sessions.select" => {
                let id = params["id"].as_str().ok_or_else(|| invalid("要给 id"))?;
                let mut session = Session::find(id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                if method != "sessions.branches" {
                    if mind::busy(&session.id) {
                        return Err((protocol::INVALID_REQUEST, "这段会话在干活：先停下".into()));
                    }
                    if method == "sessions.branch" {
                        let at = params["at"].as_u64().ok_or_else(|| invalid("要给 at"))?;
                        crate::desk::branch(&mut session, at as usize).map_err(invalid)?;
                    } else {
                        let branch = params["branch"].as_str().ok_or_else(|| invalid("要给 branch"))?;
                        crate::desk::select(&mut session, branch).map_err(invalid)?;
                    }
                }
                Ok(crate::desk::branches(&session))
            }
            // 2026-11-25 替用户答一件正在等批准的（Friday 助手按设置自己批、用户在聊天工具里点了批准）：只有全权的连接能
            "approvals.resolve" => {
                if !self.full() {
                    return Err((protocol::NOT_PERMITTED, "没有权限：只有全权的连接能替用户批准".into()));
                }
                let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("");
                if text("session").is_empty() || text("call").is_empty() {
                    return Err(invalid("要给 session、call"));
                }
                let decision = match text("decision") {
                    "allow" => crate::approval::Decision::Allow,
                    "always" => crate::approval::Decision::Always,
                    "deny" => crate::approval::Decision::Deny(text("reason").to_string()),
                    other => return Err(invalid(format!("decision 只能是 allow / always / deny，不是 {other}"))),
                };
                Ok(json!({ "resolved": crate::approval::resolve(text("session"), text("call"), text("agent"), decision) }))
            }
            // 替用户答一次正在问的（助手页、聊天工具里答的）：同上，只有全权的连接能
            "questions.answer" => {
                if !self.full() {
                    return Err((protocol::NOT_PERMITTED, "没有权限：只有全权的连接能替用户答题".into()));
                }
                Ok(json!({ "resolved": crate::question::answer(params) }))
            }
            "sessions.list" => {
                let pinned: HashSet<String> = crate::desk::pinned().into_iter().collect();
                // 锁到回话为止：两条同时来也不会对着旧的比
                let mut listed = self.listed.lock().unwrap();
                let rows = sessions::rows();
                *held = Some(mind::steady());
                let all = rows
                    .into_iter()
                    .filter(|session| (self.full() && session.owner != sessions::ARCHIVED) || session.owner == self.name)
                    .map(|session| Listed { live: live(&session.id), pinned: pinned.contains(&session.id.to_lowercase()), session });
                if params["delta"] != true {
                    return Ok(all.map(|one| one.row()).collect());
                }
                let mut had = std::mem::take(&mut *listed);
                let mut changed: Vec<Value> = Vec::new();
                for one in all {
                    if had.remove(&one.session.id).is_none_or(|before| !before.same(&one)) {
                        changed.push(one.row());
                    }
                    listed.insert(one.session.id.clone(), one);
                }
                Ok(json!({ "sessions": changed, "gone": had.into_keys().collect::<Vec<_>>() }))
            }
            "sessions.create" => {
                let cwd = match params.get("cwd").and_then(Value::as_str) {
                    Some(cwd) => cwd.to_string(),
                    None => focus_cwd(),
                };
                if !std::path::Path::new(&cwd).is_dir() {
                    return Err(invalid(format!("工作目录不存在：{cwd}")));
                }
                // 带着第一句的一个一个来：断开前交的那遍还在大脑手上（建着、交着），又来的那遍等它做完再看说没说过
                static FIRST: Mutex<()> = Mutex::new(());
                let _first = params["first"].is_object().then(|| FIRST.lock().unwrap_or_else(|broken| broken.into_inner()));
                let mut session = Session::new(&cwd);
                // 用对方给的 id（edith-friday：Friday 客户端自己定会话的 UUID）；已经有这个会话就照旧回它
                if let Some(id) = params.get("id").and_then(Value::as_str) {
                    let id = id.to_lowercase();
                    if uuid::Uuid::parse_str(&id).is_err() {
                        return Err(invalid(format!("id 要是 UUID：{id}")));
                    }
                    if let Some(mut existing) = Session::load(&id).filter(|existing| self.owns(&existing.id)) {
                        // 全权的能力给了不一样的专用系统提示（Friday 助手的人设改了）：换成新的，下一轮起用它
                        if self.full()
                            && let Some(instructions) = params.get("instructions").and_then(Value::as_str)
                            && existing.instructions != instructions
                        {
                            existing.instructions = instructions.to_string();
                            existing.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                        }
                        return self.first_words(&existing, params);
                    }
                    session.id = id;
                }
                if !self.full() {
                    session.owner = self.name.clone();
                }
                // 全权的能力可以给这段会话一段专用的系统提示（如 Friday 助手的人设）、把它记在「#」开头的名下（会话列表里不出现，同分出去的另一支）
                if self.full() {
                    if let Some(instructions) = params.get("instructions").and_then(Value::as_str) {
                        session.instructions = instructions.to_string();
                    }
                    if let Some(owner) = params.get("owner").and_then(Value::as_str).filter(|owner| owner.starts_with('#')) {
                        session.owner = owner.to_string();
                    }
                    // 用户在一段会话下面开的
                    if let Some(parent) = params.get("parent").and_then(Value::as_str) {
                        let parent = sessions::head_of(&parent.to_lowercase()).filter(|parent| parent.owner.is_empty());
                        session.under(&parent.ok_or_else(|| invalid("parent 不是这里的会话"))?.id);
                    }
                }
                session.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                if !session.parent.is_empty() {
                    crate::desk::pass_dirs(&session.id, crate::desk::chosen_prefs(&session.parent).dirs.unwrap_or_default());
                }
                if params.get("focus").and_then(Value::as_bool) == Some(true) && self.full() {
                    mind::set_focus(&session.id);
                }
                self.first_words(&session, params).inspect_err(|_| _ = sessions::remove(&session.id))
            }
            "sessions.get" => {
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let find =
                    || Session::find(id).filter(|session| self.owns(&session.id)).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")));
                let mut session = find()?;
                // 正在干的那一轮到现在的：读历史的前后是同一轮，才不会两边都有、两边都没有
                let mut live = None;
                if params["live"] == true {
                    let turn = |live: &Option<(String, Value)>| live.as_ref().map(|live| live.0.clone());
                    for _ in 0..5 {
                        let before = mind::live(&session.id);
                        session = find()?;
                        live = mind::live(&session.id);
                        if turn(&before) == turn(&live) {
                            break;
                        }
                    }
                }
                let mut value = session.to_json();
                if let Some((turn, mut events)) = live {
                    events["turn"] = json!(turn);
                    value["live"] = events;
                }
                // 只要一段（长会话先看最近的，往上翻再要）：带上从第几条开始、一共几条
                let number = |key: &str| params.get(key).and_then(Value::as_u64).map(|number| number as usize);
                let (from, before, limit) = (number("from"), number("before"), number("limit"));
                if from.is_some() || before.is_some() || limit.is_some() {
                    let part = sessions::part(&session.history, from, before, limit);
                    value["from"] = json!(part.start);
                    value["total"] = json!(session.history.len());
                    value["history"] = json!(session.history[part]);
                }
                value["working"] = json!(mind::current(&session.id).map(|(turn, _)| turn));
                value["focus"] = json!(session.id == mind::focus());
                Ok(value)
            }
            "sessions.focus" => {
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let session = Session::find(id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                if !self.full() {
                    return Err((protocol::NOT_PERMITTED, "没有权限：焦点是主人的，权限不全的连接不能换".into()));
                }
                mind::set_focus(&session.id);
                Ok(json!({ "focus": session.id }))
            }
            "sessions.stop" => {
                let id = params.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(mind::focus);
                if !self.owns(&id) {
                    return Err((protocol::NOT_PERMITTED, "没有权限：只能停下自己名下的会话".into()));
                }
                // kids：连下面的几段一起停。先停上面的：下面的回话送上来就只记下了
                let mut reply = json!({ "stopping": false });
                for id in std::iter::once(id.clone()).chain(self.kids(&id, params, &[])) {
                    let Some(unsaid) = mind::stop(&id) else { continue };
                    reply["stopping"] = json!(true);
                    if !unsaid.is_empty() {
                        reply["unsaid"][&id] = json!(unsaid);
                    }
                }
                Ok(reply)
            }
            // 分叉、截短、换历史（Friday 的分叉、改一条重发、切分支、重试）：在干活的会话不动
            "sessions.fork" | "sessions.truncate" | "sessions.copy" => {
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let mut session =
                    Session::find(id).filter(|session| self.owns(&session.id)).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                let keep = params.get("keep").and_then(Value::as_u64).map(|keep| keep as usize);
                if method != "sessions.fork" && mind::busy(&session.id) {
                    return Err((protocol::INVALID_REQUEST, "这段会话在干活：先停下".into()));
                }
                match method {
                    "sessions.fork" => {
                        // 复制一段（keep：只要前这么多条）；hidden：记在 branch 名下（列表里不出现，存放分出去的另一支）
                        let mut fork = Session::new(&session.cwd);
                        if let Some(new) = params.get("newID").and_then(Value::as_str) {
                            let new = new.to_lowercase();
                            if uuid::Uuid::parse_str(&new).is_err() || Session::load(&new).is_some() {
                                return Err(invalid(format!("newID 要是没用过的 UUID：{new}")));
                            }
                            fork.id = new;
                        }
                        fork.history = session.history[..keep.unwrap_or(session.history.len()).min(session.history.len())].to_vec();
                        fork.title = session.title.clone();
                        fork.instructions = session.instructions.clone();
                        fork.under(&session.parent);
                        if params.get("hidden").and_then(Value::as_bool) == Some(true) {
                            fork.owner = sessions::ARCHIVED.into();
                        } else if !self.full() {
                            fork.owner = self.name.clone();
                        }
                        fork.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                        Ok(fork.summary())
                    }
                    "sessions.truncate" => {
                        let keep = keep.ok_or_else(|| invalid("要给 keep"))?;
                        session.history.truncate(keep);
                        session.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                        Ok(session.summary())
                    }
                    _ => {
                        let from = params.get("from").and_then(Value::as_str).ok_or_else(|| invalid("要给 from"))?;
                        let source = Session::find(from)
                            .filter(|source| self.owns(&source.id))
                            .ok_or((protocol::NO_SESSION, format!("没有会话 {from}")))?;
                        session.history = source.history.clone();
                        session.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                        Ok(session.summary())
                    }
                }
            }
            // 设置页（Friday 的 设置 › 工具）：有哪些工具（自带的、记忆、派子智能体的、能力的动作、MCP 的）、哪些关掉了、技能、MCP 服务
            "tools.list" => Ok(tools_listing()),
            "sessions.dequeue" => {
                // 拿掉一段排着的（sense 排队时回的 turn）
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let turn = params.get("turn").and_then(Value::as_str).ok_or_else(|| invalid("要给 turn"))?;
                let session =
                    Session::find(id).filter(|session| self.owns(&session.id)).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                Ok(json!({ "removed": mind::dequeue(&session.id, turn) }))
            }
            "sessions.remove" => {
                // 删掉一段会话（在干活的先停下）：存档、改动基线、子 Agent 的运行记录一起删
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let session =
                    Session::find(id).filter(|session| self.owns(&session.id)).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                // 停下后等这一轮、派出去的子 Agent 都收完（它们结束时会存档、存运行记录，删早了又被写回来）
                // kids：下面的几段一起删，都停下了再删。自己置顶了的在列表里单独放着，留下
                let kids = self.kids(&session.id, params, &crate::desk::pinned());
                let all = || std::iter::once(&session.id).chain(&kids);
                for id in all() {
                    mind::stop(id);
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let still = |id: &String| mind::working(id).is_some() || crate::team::busy(id);
                while all().any(still) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let removed = sessions::remove(&session.id);
                let kids: Vec<&String> = kids.iter().filter(|kid| sessions::remove(kid)).collect();
                for kid in &kids {
                    mind::emit(kid, "", CHANGED, json!({ "what": "gone", "by": self.name }));
                }
                Ok(json!({ "removed": removed, "kids": kids }))
            }
            // 子 Agent（team.rs）：在跑的、它们的运行记录；停掉、追加指示
            "agents.list" => {
                let session = params.get("session").and_then(Value::as_str);
                if session.is_some_and(|session| !self.owns(session)) {
                    return Err((protocol::NOT_PERMITTED, "没有权限：只能看自己名下会话的子 Agent".into()));
                }
                let last = params.get("last").and_then(Value::as_u64).map_or(usize::MAX, |last| last as usize);
                let agents = crate::team::list(session, last, held);
                Ok(Value::Array(agents.into_iter().filter(|agent| self.owns(agent["session"].as_str().unwrap_or(""))).collect()))
            }
            "agents.stop" | "agents.send" | "agents.dequeue" => {
                let id = params.get("id").and_then(Value::as_str).ok_or_else(|| invalid("要给 id"))?;
                let session = crate::team::session_of(id).ok_or((protocol::NO_SESSION, format!("没有子 Agent {id}")))?;
                if !self.owns(&session) {
                    return Err((protocol::NOT_PERMITTED, "没有权限：只能管自己名下会话的子 Agent".into()));
                }
                if method == "agents.stop" {
                    return Ok(json!({ "name": crate::team::stop(id) }));
                }
                if method == "agents.dequeue" {
                    let item = params.get("item").and_then(Value::as_str).ok_or_else(|| invalid("要给 item"))?;
                    return Ok(json!({ "removed": crate::team::dequeue(id, item) }));
                }
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| invalid("要给 text"))?;
                crate::team::send(id, text)
                    .map(|(name, item)| json!({ "name": name, "item": item }))
                    .map_err(|message| (protocol::INVALID_PARAMS, message))
            }
            // 会话改动（changes.rs）：改了哪些文件、改动、撤销
            "changes.list" | "changes.diff" | "changes.revert" => {
                let id = params.get("session").and_then(Value::as_str).ok_or_else(|| invalid("要给 session"))?;
                let session =
                    Session::find(id).filter(|session| self.owns(&session.id)).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
                let path = params.get("path").and_then(Value::as_str).filter(|path| !path.is_empty());
                match method {
                    "changes.list" => Ok(crate::changes::list(&session.id)),
                    "changes.diff" => crate::changes::diff(&session.id, path.ok_or_else(|| invalid("要给 path"))?)
                        .map_err(|message| (protocol::NO_SESSION, message)),
                    _ => Ok(crate::changes::revert(&session.id, path, params["force"] == true)),
                }
            }
            "initialize" => Err((protocol::INVALID_REQUEST, "握手由 EDITH 发起：等 EDITH 的 initialize，回话就行".into())),
            other => Err((protocol::METHOD_NOT_FOUND, format!("没有这个方法：{other}"))),
        }
    }

    /// sense / ask 的共同部分：会话、急缓、文字
    fn prepare(&self, params: &Value) -> Result<(String, String, Urgency, Vec<String>), Failure> {
        home::gone().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
        // 整个工作目录没了先说这个：会话可能已经跟着它到新目录去了，说「没有会话」看不懂
        mind::place(&home::workspace().to_string_lossy()).map_err(|message| (protocol::INTERNAL_ERROR, message))?;
        home::Model::load().map_err(|message| (protocol::NO_MODEL, message))?;
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| invalid("要给 text"))?;
        let urgency = match params.get("urgency").and_then(Value::as_str) {
            None => Urgency::Queue,
            Some(value) => Urgency::parse(value)
                .ok_or_else(|| invalid(format!("urgency 只能是 interrupt / interject / queue / note，不是 {value}")))?,
        };
        let session = match params.get("session").and_then(Value::as_str) {
            // 客人：没指明的、focus 都是它自己名下最近的会话（没有就新开）；指明的要是它名下的
            None | Some("focus") if !self.full() => {
                // 几句话并发进来（请求各开线程处理）时只建一段：找和建是一段
                let _guest = GUEST.lock().unwrap();
                match sessions::list().into_iter().find(|session| session.owner == self.name) {
                    Some(session) => session.id,
                    None => self.guest_session()?,
                }
            }
            Some("new") if !self.full() => self.guest_session()?,
            Some(id) if !self.full() => Session::find(id)
                .filter(|session| session.owner == self.name)
                .map(|session| session.id)
                .ok_or((protocol::NO_SESSION, format!("没有会话 {id}（权限不全的连接只能用自己名下的会话）")))?,
            None | Some("focus") => {
                let focus = mind::focus();
                if focus.is_empty() {
                    return Err((protocol::NO_SESSION, "还没有焦点会话：给 session，或先 sessions.create".into()));
                }
                focus
            }
            Some("new") => {
                let mut session = Session::new(&focus_cwd());
                session.save().map_err(|message| (protocol::INTERNAL_ERROR, message))?;
                session.id
            }
            Some(id) => Session::find(id).map(|session| session.id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?,
        };
        if let Some(cwd) = sessions::head_of(&session).map(|session| session.cwd.clone()) {
            mind::place(&cwd).map_err(|message| (protocol::INTERNAL_ERROR, message))?;
        }
        let (text, kept) = crate::secrets::take(text, crate::secrets::SAID);
        Ok((session, text, urgency, kept))
    }

    /// sessions.create 带着的第一句（first：同 sense；engine 也记成这段用的模型）：和建会话一次做完，断在哪都不会剩下一段空的。
    /// 断开了又来一遍的：说过了就不再说。回话里的 first 是这回交没交
    fn first_words(&self, session: &Session, params: &Value) -> Result<Value, Failure> {
        let mut reply = session.summary();
        if let Some(first) = params["first"].as_object() {
            let id = &session.id;
            // 先看在不在忙，再读存档：反过来的话，读完它正好说完了，会当成没说过
            let idle = !mind::busy(id) && mind::waiting_words(id).iter().all(Vec::is_empty);
            let fresh = idle && Session::load(id).is_none_or(|now| now.history.is_empty());
            if fresh {
                self.permitted("sense")?;
                if let Some(engine) = first.get("engine").filter(|_| self.full()) {
                    crate::desk::set_prefs(id, &json!({ "engine": engine })).map_err(invalid)?;
                }
                let mut first = first.clone();
                first.insert("session".into(), json!(id));
                if let Some(kept) = self.sense(&Value::Object(first))?.get("secrets") {
                    reply["secrets"] = kept.clone();
                }
            }
            reply["first"] = json!(fresh);
        }
        Ok(reply)
    }

    fn sense(&self, params: &Value) -> Result<Value, Failure> {
        let (session, text, urgency, kept) = self.prepare(params)?;
        let origin = self.origin(params);
        let at = params["at"].as_u64().map(|at| at as usize);
        // 分开和交话是一段：断开前的那遍还在做、又来一遍的，等它做完再看说没说过
        static PARTING: Mutex<()> = Mutex::new(());
        let _parting = at.map(|_| PARTING.lock().unwrap_or_else(|broken| broken.into_inner()));
        if let Some(at) = at.filter(|_| !mind::said(&session, &origin.once)) {
            if !self.full() {
                return Err((protocol::NOT_PERMITTED, "没有权限：只有全权的连接能改了重发".into()));
            }
            self.part(&session, at)?;
        }
        let (disposition, turn) = mind::submit(&session, &text, origin, urgency, None).map_err(submit_failure)?;
        let mut reply = json!({ "session": session, "disposition": disposition.name(), "turn": turn });
        if at.is_some() {
            reply["branches"] = Session::load(&session).map(|session| crate::desk::branches(&session)).unwrap_or_default();
        }
        // 话里贴着密钥：收进密钥库了，告诉界面叫什么
        if !kept.is_empty() {
            reply["secrets"] = json!(kept);
        }
        Ok(reply)
    }

    /// 改一条重发之前：从第 at 条分开，原来的存成另一支。分开了、话没来得及交就断了的又来一遍：已经截到那儿了，不再分
    fn part(&self, id: &str, at: usize) -> Result<(), Failure> {
        if mind::busy(id) {
            return Err((protocol::INVALID_REQUEST, "这段会话在干活：先停下".into()));
        }
        let mut session = Session::load(id).ok_or((protocol::NO_SESSION, format!("没有会话 {id}")))?;
        if session.history.len() != at {
            crate::desk::branch(&mut session, at).map_err(invalid)?;
            self.tell("sessions.branch", &json!({ "id": id }), &Value::Null);
        }
        Ok(())
    }

    fn ask(&self, params: &Value) -> Result<Value, Failure> {
        let (session, text, urgency, _) = self.prepare(params)?;
        if urgency == Urgency::Note {
            return Err(invalid("ask 要等回答：urgency 不能是 note（只记下用 sense）"));
        }
        let turn = mind::new_turn_id();
        self.asked.lock().unwrap().insert(turn.clone());
        let outcome = mind::ask(&session, &text, self.origin(params), urgency, Some(turn.clone()));
        let (disposition, actual, done) = match outcome {
            Ok(outcome) => outcome,
            Err(message) => {
                self.asked.lock().unwrap().remove(&turn);
                return Err(submit_failure(message));
            }
        };
        if let Some(actual) = actual.as_ref().filter(|actual| **actual != turn) {
            // 补充进了正在干的那一轮：那轮的事件也推给它
            self.asked.lock().unwrap().insert(actual.clone());
        }
        self.asked.lock().unwrap().remove(&turn);
        if disposition == Disposition::Interjected {
            // 等的那一轮结束后它的事件不用再推
            if let Some(actual) = &actual {
                self.asked.lock().unwrap().remove(actual);
            }
        }
        Ok(json!({
            "session": session,
            "turn": actual,
            "disposition": disposition.name(),
            "answer": done["answer"],
            "stopped": done["stopped"],
            "error": done["error"],
        }))
    }

    fn handle_notification(&self, method: &str, params: &Value) {
        if !self.ready {
            log_line(&self.name, &format!("握手前的通知不理：{method}"));
            return;
        }
        match method {
            "sense" => {
                if let Err((_, message)) = self.permitted("sense").and_then(|_| self.sense(params)) {
                    log_line(&self.name, &format!("sense 没交上：{message}"));
                }
            }
            "act.progress" => {
                let call = params.get("call").and_then(Value::as_str).unwrap_or("");
                let Some((session, turn)) = self.acting.lock().unwrap().get(call).cloned() else { return };
                let mut text = params.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(fraction) = params.get("fraction").and_then(Value::as_f64) {
                    text = format!("{text}（{:.0}%）", (fraction * 100.0).clamp(0.0, 100.0));
                }
                mind::emit(&session, &turn, "notice", json!({ "text": format!("能力「{}」：{}", self.name, text.trim()), "call": call }));
            }
            // 动作变了（Friday 的脚本工具加了、改了）：换一份，下一段请求就按新的给模型
            "capability.update" => {
                if let Some(actions) = params.get("actions") {
                    let actions = parse_actions(Some(actions));
                    log_line(&self.name, &format!("动作换成了 {} 个", actions.len()));
                    *self.actions.write().unwrap() = actions;
                }
            }
            "log" => {
                let level = params.get("level").and_then(Value::as_str).unwrap_or("info");
                log_line(&self.name, &format!("[{level}] {}", params.get("text").and_then(Value::as_str).unwrap_or("")));
            }
            _ => log_line(&self.name, &format!("不认识的通知：{method}")),
        }
    }

    /// 让它做一个动作
    fn act(&self, action: &Value, arguments: &Map<String, Value>, context: &Context, cancel: &AtomicBool) -> Outcome {
        let name = action.get("name").and_then(Value::as_str).unwrap_or("");
        let timeout = action.get("timeoutSeconds").and_then(Value::as_u64).unwrap_or(DEFAULT_ACTION_TIMEOUT);
        let call = format!("c{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        self.acting.lock().unwrap().insert(call.clone(), (context.session.clone(), context.turn.clone()));
        // agent：子 Agent 调的（它的 id；主智能体的是 null）
        let agent = context.me.as_ref().map(|me| me.id.clone());
        let params = json!({ "call": call, "action": name, "arguments": arguments, "session": context.session, "turn": context.turn, "agent": agent });
        let outcome = self.request("act", params, Duration::from_secs(timeout), Some(cancel));
        self.acting.lock().unwrap().remove(&call);
        match outcome {
            Ok(result) => {
                let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let mut text = match result.get("text") {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                // 图片（截图等）：本机文件的跟在工具结果后面交给能看图的模型（同自带工具的截图），也写一行路径
                for item in result.get("media").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(path) = item.get("path").or(item.get("url")).and_then(Value::as_str) {
                        text.push_str(&format!("\n文件：{path}"));
                        let image = item.get("mime").and_then(Value::as_str).is_some_and(|mime| mime.starts_with("image/"));
                        if image && item.get("path").is_some() && Path::new(path).is_file() {
                            crate::tools::note_image(path);
                        }
                        // 网页的截图是它自己看的，一步一张，不往对话里放
                        if !name.contains("browser") {
                            crate::tools::note_media(path);
                        }
                    }
                }
                let text = if text.trim().is_empty() {
                    "（完成，没有内容）".to_string()
                } else {
                    friday_core::tool_files::truncate(&text)
                };
                Outcome { ok, text }
            }
            Err(error) => {
                let code = error.get("code").and_then(Value::as_i64);
                if code == Some(protocol::CANCELLED) {
                    self.notify("act.cancel", json!({ "call": call }));
                }
                if code == Some(protocol::BUSY) {
                    // 共享设备被别的大脑占着：告诉模型是谁、怎么办
                    let holder = error["data"]["holder"]["workspace"].as_str().unwrap_or("另一个目录");
                    return Outcome {
                        ok: false,
                        text: format!(
                            "能力「{}」设备忙：正被 {holder} 的大脑占着（{}）。等它用完再试，或者先做别的、换个办法。",
                            self.name,
                            error_text(&error)
                        ),
                    };
                }
                Outcome { ok: false, text: format!("能力「{}」：{}", self.name, error_text(&error)) }
            }
        }
    }

    /// 让它断开：发 shutdown、关连接（大脑起的程序由 stop / stop_all 等它退、不退的结束）
    fn shutdown(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(id) = self.listener.lock().unwrap().take() {
            mind::unlisten(id);
        }
        self.notify("shutdown", json!({}));
        // 丢掉写的一头：整条连接关掉（SocketWriter 丢掉时关）
        *self.writer.lock().unwrap() = None;
    }

    /// 连接断了：摘掉它的动作和事件，等着的请求立刻失败；配置里有它、又不是大脑让它断的，过一会儿重起它的程序
    fn ended(self: Arc<Self>) {
        let was_alive = self.alive.swap(false, Ordering::Relaxed);
        if let Some(id) = self.listener.lock().unwrap().take() {
            mind::unlisten(id);
        }
        self.pending.lock().unwrap().clear();
        *self.writer.lock().unwrap() = None;
        let mut all = CAPABILITIES.write().unwrap();
        if all.get(&self.name).is_some_and(|current| Arc::ptr_eq(current, &self)) {
            all.remove(&self.name);
        }
        drop(all);
        crate::instance::refresh();
        if !was_alive || STOPPING.load(Ordering::Relaxed) {
            return;
        }
        log_line(&self.name, "断开了");
        if let Some(config) = enabled_config(&self.name)
            && restarts(&config)
        {
            let name = self.name.clone();
            std::thread::spawn(move || {
                // 它的程序还开着就先结束掉，再重起
                let child = LAUNCHED.lock().unwrap().remove(&name);
                if let Some(child) = child {
                    finish(vec![child]);
                }
                schedule_restart(name, Duration::from_secs(1));
            });
        }
    }
}

fn submit_failure(message: String) -> Failure {
    let code = if message.starts_with("没有会话") { protocol::NO_SESSION } else { protocol::INVALID_PARAMS };
    (code, message)
}

/// 新会话用焦点会话的工作目录；没有焦点（`run --idle` 起的）用大脑的工作目录——同不带 --idle 时开的那个焦点会话，
/// 相对路径的文件才找得到（以前退回家目录：attach 交的事在家目录里找不到文件，写的绝对路径也落到工作目录外面要批准）
fn focus_cwd() -> String {
    Session::load(&mind::focus()).map(|session| session.cwd).unwrap_or_else(|| home::workspace().to_string_lossy().into_owned())
}

fn native() -> Vec<Arc<Capability>> {
    CAPABILITIES.read().unwrap().values().cloned().collect()
}

/// tools.list 的回复
fn tools_listing() -> Value {
    let context = crate::brain::Context {
        session: String::new(),
        prefs: Default::default(),
        turn: String::new(),
        tools: permissions::Tools::All,
        origin: String::new(),
        cancel: None,
        me: None,
        instructions: String::new(),
        ..Default::default()
    };
    let entry = |spec: &Value, group: String| {
        let name = spec["function"]["name"].as_str().unwrap_or("").to_string();
        let read_only = is_read_only(&name) || crate::mcp::is_read_only(&name) || name == crate::memory::SEARCH;
        json!({ "name": name, "description": spec["function"]["description"], "group": group, "readOnly": read_only,
                "parameters": spec["function"]["parameters"] })
    };
    let mut tools: Vec<Value> = crate::tools::specs().iter().map(|spec| entry(spec, "builtin".into())).collect();
    tools.extend(crate::memory::specs().iter().map(|spec| entry(spec, "builtin".into())));
    tools.extend(crate::team::specs(&context).iter().map(|spec| entry(spec, "agents".into())));
    tools.extend(crate::between::specs(&context).iter().map(|spec| entry(spec, "sessions".into())));
    tools.extend(specs(&permissions::Tools::All, "").iter().map(|spec| entry(spec, "capability".into())));
    for (server, listed) in crate::mcp::known() {
        for tool in listed {
            tools.push(json!({ "name": crate::mcp::full_name(&server, &tool), "description": tool["description"],
                "group": format!("mcp:{server}"), "readOnly": crate::mcp::read_only(&tool) }));
        }
    }
    let skills: Vec<Value> = crate::skills::list()
        .iter()
        .map(|skill| json!({ "name": skill.name, "description": skill.description, "file": crate::tools::slash_path(&skill.file), "source": skill.source }))
        .collect();
    let servers: Map<String, Value> = crate::mcp::configs().into_iter().collect();
    json!({
        "tools": tools,
        "disabled": crate::home::disabled_tools(),
        "skills": skills,
        "skillsDirectory": crate::tools::slash_path(&home::dir().join("skills")),
        "mcp": { "edits": true, "trusts": true, "servers": servers, "unknown": crate::mcp::unknown(), "global": crate::tools::slash_path(&home::dir().join("mcp.json")) },
    })
}

/// 能力的动作交给模型的工具定义：名字「<能力名>__<动作名>」（tools：这一轮许可的）
pub fn specs(tools: &permissions::Tools, session: &str) -> Vec<Value> {
    specs_where(tools, session, false)
}

/// 2026-11-26 声明了 `always: true` 的动作（只给它 `sessions` 里那几段会话的，如 Friday 助手管会话的工具）：不按需加载，一直给——
/// 这些会话就是为了用它们开的，先 load_tools 取回要多占一轮工具调用（助手设置了每次最多调用工具几轮时，第一次用只剩一轮）
pub fn always_specs(tools: &permissions::Tools, session: &str) -> Vec<Value> {
    specs_where(tools, session, true)
}

/// 能给这段会话的动作的定义：always 为真只要一直给的，为假只要按需的
fn specs_where(tools: &permissions::Tools, session: &str, always: bool) -> Vec<Value> {
    let mut specs = Vec::new();
    for capability in native() {
        for action in &capability.actions() {
            let name = action["name"].as_str().unwrap_or("");
            if !tools.allows(&format!("{}{SEPARATOR}{name}", capability.name), read_only(action)) || !for_session(action, session) {
                continue;
            }
            // 一直给的只认限定了会话的（全局的能力动作仍按需：所有会话都会多出它们的定义）
            let given = action.get("always").and_then(Value::as_bool) == Some(true) && action.get("sessions").is_some_and(Value::is_array);
            if given != always {
                continue;
            }
            let description = action.get("description").and_then(Value::as_str).unwrap_or("");
            specs.push(json!({
                "type": "function",
                "function": {
                    "name": format!("{}{}{name}", capability.name, SEPARATOR).chars().take(64).collect::<String>(),
                    "description": format!("（能力「{}」）{description}", capability.name),
                    "parameters": action.get("parameters").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                },
            }));
        }
    }
    specs
}

/// 给提示词看的：接着哪些能力、能做什么、能感知什么。只看事件的（界面）不写：模型用不着，写了的话界面一开一关系统提示就变，
/// 前缀缓存整段作废
pub fn summary() -> String {
    native()
        .iter()
        .filter(|capability| !capability.senses.is_empty() || !capability.actions().is_empty())
        .map(|capability| {
            let list = capability.actions();
            let actions: Vec<&str> = list.iter().filter_map(|action| action["name"].as_str()).collect();
            let senses: Vec<&str> = capability.senses.iter().filter_map(|sense| sense.get("kind").and_then(Value::as_str)).collect();
            let title = capability.info.get("title").and_then(Value::as_str).map(|title| format!("（{title}）")).unwrap_or_default();
            let mut parts = Vec::new();
            if !actions.is_empty() {
                parts.push(format!("动作 {}", actions.join("、")));
            }
            if !senses.is_empty() {
                parts.push(format!("会主动传来 {}", senses.join("、")));
            }
            format!("- {}{title}：{}", capability.name, parts.join("；"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 动作给不给这段会话用：声明了 `sessions`（会话 id 的列表）的只给这几段（如 Friday 助手管会话的工具只给助手那段）
fn for_session(action: &Value, session: &str) -> bool {
    action.get("sessions").and_then(Value::as_array).is_none_or(|list| list.iter().any(|id| id.as_str() == Some(session)))
}

/// 动作说自己只读（不改东西）
fn read_only(action: &Value) -> bool {
    action.get("readOnly").and_then(Value::as_bool) == Some(true)
}

/// 这个工具名是能力的动作
pub fn is_action(full_name: &str) -> bool {
    let Some((name, rest)) = full_name.split_once(SEPARATOR) else { return false };
    let Some(capability) = CAPABILITIES.read().unwrap().get(name).cloned() else { return false };
    capability.actions().iter().any(|action| action["name"].as_str() == Some(rest))
}

// MARK: - 两个口子：模型地址、钩子

/// 现在有没有能力管这个模型地址
pub fn serves_model(base_url: &str) -> bool {
    native().iter().any(|capability| capability.serves(base_url))
}

/// 模型的真地址（model.endpoint）：`{baseURL, apiKey?, body?}`——body 并进请求体（如 Friday 本地模型的 x_friday）。
/// 能力可能要先拉起模型服务（下好的模型、friday-llm），最多等 3 分钟。
/// cwd、mode：这段会话的工作目录、这一轮的权限模式（Claude Code 那种自己干活的模型按它们在哪做、问不问）
pub fn model_endpoint(
    base_url: &str,
    model: &str,
    session: &str,
    agent: Option<&str>,
    cwd: &str,
    mode: Option<&str>,
) -> Result<Value, String> {
    let capability = native()
        .into_iter()
        .find(|capability| capability.serves(base_url))
        .ok_or_else(|| format!("模型地址 {base_url} 要由能力提供（Friday 的本地模型要 edith-friday 常驻的那份连着），现在没有能力管它"))?;
    capability
        .request(
            "model.endpoint",
            json!({ "baseURL": base_url, "model": model, "session": session, "agent": agent, "cwd": cwd, "mode": mode }),
            Duration::from_secs(180),
            None,
        )
        .map_err(|error| format!("「{}」给不出模型地址：{}", capability.name, error_text(&error)))
}

/// 钩子的结果（几个能力的合起来；同 Claude Code 的回法）
#[derive(Debug, Default)]
pub struct HookOutcome {
    /// PreToolUse：deny / ask / allow
    pub permission: Option<String>,
    /// 拦下 / 接着做（decision: block）
    pub block: bool,
    pub reason: String,
    /// 改过的参数
    pub input: Option<Map<String, Value>>,
    /// 补给模型的话
    pub context: Vec<String>,
    /// 能力替自己的动作说的批准要求（EDITH 加的 need，见 approval::need_from；第一个说了的算）
    pub need: Option<Value>,
}

/// 有没有能力管这个时机
pub fn has_hook(event: &str) -> bool {
    native().iter().any(|capability| capability.full() && capability.hooks.iter().any(|item| item == event))
}

/// 跑一个时机的钩子：管它的全权能力一个个问（`hook` 请求，payload 同 Claude Code 交给钩子命令的标准输入），有一个拦下就停
pub fn run_hook(event: &str, payload: Value) -> HookOutcome {
    let mut outcome = HookOutcome::default();
    let mut payload = payload;
    payload["hook_event_name"] = json!(event);
    for capability in native().into_iter().filter(|capability| capability.full() && capability.hooks.iter().any(|item| item == event)) {
        let reply = match capability.request("hook", payload.clone(), Duration::from_secs(660), None) {
            Ok(reply) => reply,
            Err(error) => {
                log_line(&capability.name, &format!("{event} 钩子没回上：{}", error_text(&error)));
                continue;
            }
        };
        let text = |key: &str| reply.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(context) = reply.get("additionalContext").and_then(Value::as_str).filter(|context| !context.trim().is_empty()) {
            outcome.context.push(context.to_string());
        }
        if outcome.need.is_none()
            && let Some(need) = reply.get("need").filter(|need| !need.is_null())
        {
            outcome.need = Some(need.clone());
        }
        if let Some(input) = reply.get("updatedInput").and_then(Value::as_object) {
            outcome.input = Some(input.clone());
            payload["tool_input"] = Value::Object(input.clone());
        }
        match reply.get("permissionDecision").and_then(Value::as_str) {
            Some("deny") => {
                outcome.permission = Some("deny".into());
                outcome.reason = text("permissionDecisionReason");
                return outcome;
            }
            Some("ask") => {
                outcome.permission = Some("ask".into());
                outcome.reason = text("permissionDecisionReason");
            }
            Some("allow") if outcome.permission.is_none() => outcome.permission = Some("allow".into()),
            _ => {}
        }
        if reply.get("decision").and_then(Value::as_str) == Some("block") {
            outcome.block = true;
            outcome.reason = text("reason");
            return outcome;
        }
    }
    outcome
}

/// 这个能力能批准（声明了 approves、是全权的）
pub fn can_approve(name: &str) -> bool {
    native().iter().any(|capability| capability.name == name && capability.approves && capability.full())
}

/// 这个能力能替用户答题（声明了 asks、是全权的）
pub fn can_answer(name: &str) -> bool {
    native().iter().any(|capability| capability.name == name && capability.asks && capability.full())
}

/// 这个能力会显示「接着做哪一块」
pub fn can_offer(name: &str) -> bool {
    native().iter().any(|capability| capability.name == name && capability.offers && capability.full())
}

/// 这个能力能让用户填密钥
pub fn can_fill(name: &str) -> bool {
    native().iter().any(|capability| capability.name == name && capability.fills && capability.full())
}

const FOREVER: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// 同一件事问几个连着的（几个客户端都显示），谁先答算谁的；其余的不再等、收一条 `<method>.cancel`（界面收掉）。
/// can：谁能答；等着的时候才连上来的也问（藏着没退的客户端也算连着，换一台打开的照样要能答）。
/// 不限时：问的是人，走开多久回来都还能答。elsewhere：别处先有了结果。没人能答、问着的都断了、停下了返回 None
fn first_answer<T>(
    can: impl Fn(&Capability) -> bool,
    method: &'static str,
    request: &Value,
    cancel: &AtomicBool,
    elsewhere: impl Fn() -> Option<T>,
    parse: impl Fn(&str, Result<Value, String>) -> T,
) -> Option<T> {
    // 已经停下了就不问（ask_once 问完一遍没答案会再问一遍）：不然这一问和收掉它的 cancel 抢着发，界面上留下作废的
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let settled = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::channel::<(String, Result<Value, Value>)>();
    let mut asked: Vec<Arc<Capability>> = Vec::new();
    let mut waiting = 0;
    let mut outcome = None;
    let since = Instant::now();
    while !cancel.load(Ordering::Relaxed) {
        for capability in native() {
            if !can(&capability) || asked.iter().any(|one| Arc::ptr_eq(one, &capability)) {
                continue;
            }
            asked.push(capability.clone());
            waiting += 1;
            let (request, sender, settled) = (request.clone(), sender.clone(), settled.clone());
            std::thread::spawn(move || {
                let reply = capability.request(method, request, FOREVER, Some(&settled));
                let _ = sender.send((capability.name.clone(), reply));
            });
        }
        if waiting == 0 {
            break;
        }
        outcome = elsewhere();
        if outcome.is_some() {
            break;
        }
        match receiver.recv_timeout(glance(since)) {
            Ok((name, Ok(result))) => {
                outcome = Some(parse(&name, Ok(result)));
                break;
            }
            // 问着问着断了（客户端关了）：等别的答；都断了当没人能答，等着的会改问下一个连上来的
            Ok((_, Err(error))) if error_text(&error) == GONE => waiting -= 1,
            Ok((name, Err(error))) => {
                outcome = Some(parse(&name, Err(error_text(&error))));
                break;
            }
            Err(_) => {}
        }
    }
    settled.store(true, Ordering::Relaxed);
    let done = json!({ "session": request["session"], "call": request["call"], "agent": request["agent"] });
    for capability in asked {
        capability.notify(&format!("{method}.cancel"), done.clone());
    }
    outcome
}

/// 等回话时隔多久看一眼「停了没有」：刚开始 0.1 秒，等久了 0.5 秒（等人批准可能等一夜，别一直醒着）
pub fn glance(since: Instant) -> Duration {
    Duration::from_millis(if since.elapsed().as_secs() < 5 { 100 } else { 500 })
}

/// 请能力批准（approve 请求）：问全部能批准的全权能力。elsewhere：别处替用户答了、改了权限不用问了
pub fn ask_approval(request: &Value, elsewhere: crate::approval::Elsewhere, cancel: &AtomicBool) -> Option<crate::approval::Decision> {
    use crate::approval::Decision;
    let can = |capability: &Capability| capability.approves && capability.full();
    first_answer(can, "approve", request, cancel, elsewhere, |name, reply| match reply {
        Ok(result) => Decision::parse(&result),
        Err(error) => Decision::Deny(format!("「{name}」没答上：{error}")),
    })
}

/// 请用户答题（question 请求）：问全部能答题的界面，回它答的（没答上的当跳过）；都断了、这时用户另外说了话返回 None
pub fn ask_question(request: &Value, cancel: &AtomicBool) -> Option<Value> {
    let can = |capability: &Capability| capability.asks && capability.full();
    let session = request["session"].as_str().unwrap_or("");
    let elsewhere = || crate::question::take_answer(request).map(Some).or_else(|| mind::spoke(session).then_some(None));
    first_answer(can, "question", request, cancel, elsewhere, |_, reply| Some(reply.unwrap_or_default())).flatten()
}

/// 请用户填一个密钥（secret 请求）：回 `{value}`，不给的空着
pub fn ask_secret(request: &Value, cancel: &AtomicBool) -> Option<Value> {
    let can = |capability: &Capability| capability.fills && capability.full();
    let (session, name) = (request["session"].as_str().unwrap_or(""), request["name"].as_str().unwrap_or(""));
    // 另外说了话，或者别处已经给了这个密钥（别的会话也在要、设置里加的）：不等了
    let elsewhere = || (mind::spoke(session) || crate::secrets::has(name)).then_some(None);
    first_answer(can, "secret", request, cancel, elsewhere, |_, reply| Some(reply.unwrap_or_default())).flatten()
}

/// 这个工具名是能力的只读动作
pub fn is_read_only(full_name: &str) -> bool {
    let Some((name, rest)) = full_name.split_once(SEPARATOR) else { return false };
    let Some(capability) = CAPABILITIES.read().unwrap().get(name).cloned() else { return false };
    capability.actions().iter().any(|action| action["name"].as_str() == Some(rest) && read_only(action))
}

/// 2026-11-26 哪个能力有这个动作（如 Friday 网关的 analyze_image）：给模型的工具名「<能力名>__<动作名>」，没有的 None。
/// 框架自己用（模型其实看不了图时先把图描述成文字，同 Friday 的 describeAttachments）
pub fn action_named(action: &str) -> Option<String> {
    native().into_iter().find_map(|capability| {
        capability
            .actions()
            .iter()
            .any(|listed| listed["name"].as_str() == Some(action))
            .then(|| format!("{}{SEPARATOR}{action}", capability.name).chars().take(64).collect())
    })
}

/// 调能力的动作（名字不是它们的返回 None）
pub fn call(full_name: &str, arguments: &Map<String, Value>, context: &Context, cancel: &AtomicBool) -> Option<Outcome> {
    let (name, rest) = full_name.split_once(SEPARATOR)?;
    let capability = CAPABILITIES.read().unwrap().get(name).cloned()?;
    let action = capability.actions().into_iter().find(|action| {
        action["name"].as_str().is_some_and(|action| action == rest || (full_name.chars().count() == 64 && action.starts_with(rest)))
    })?;
    if !for_session(&action, &context.session) {
        return Some(Outcome { ok: false, text: format!("「{full_name}」不给这段会话用") });
    }
    Some(capability.act(&action, arguments, context, cancel))
}

/// 一个能力现在的样子（命令行 edith capabilities 列出来的）
pub fn describe(name: &str) -> Option<Value> {
    let capability = CAPABILITIES.read().unwrap().get(name).cloned()?;
    Some(json!({
        "name": capability.name,
        "info": capability.info,
        "senses": capability.senses,
        "actions": capability.actions().iter().map(|action| action["name"].clone()).collect::<Vec<_>>(),
        "receives": capability.receives,
        "grant": capability.grant.to_json(),
    }))
}

/// 各个能力对外开的入口（登记进 instances/）：[{capability, kind, url, …}]
pub fn endpoints() -> Vec<Value> {
    let mut all = Vec::new();
    for capability in native() {
        for endpoint in &capability.endpoints {
            let mut entry = endpoint.clone();
            if entry.is_object() {
                entry["capability"] = json!(capability.name);
                all.push(entry);
            }
        }
    }
    all
}

/// 接着的能力名（登记用）
/// 连着的、不是按配置起的连接有几条（Friday 客户端、attach、中转进来的远程设备……）：run --linger 按它算闲着没有
pub fn visitors() -> usize {
    let launched = LAUNCHED.lock().unwrap();
    native().iter().filter(|capability| !launched.contains_key(&capability.name) && !capability.resident).count()
}

pub fn names() -> Vec<String> {
    native().iter().map(|capability| capability.name.clone()).collect()
}
