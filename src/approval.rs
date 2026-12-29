//! 审批（同 Claude Code 的「要不要让它做」）：改东西、往外发东西、碰敏感的东西之前问一声。
//!
//! 要批准的：
//! - 写文件、改文件、跑命令；能力的动作、MCP 的工具（没说自己只读的）；
//! - 读工作目录外的、或敏感的文件（`~/.ssh`、`.env`、密钥、`~/.edith` 等）——「只读」也能把这些带出去；
//! - 打开新网站（fetch_url；同一个会话里批过的网站不再问）——网址本身就能把数据带出去；
//! - 访问本机 / 内网地址（防 SSRF）：权限不全的连接交来的那一轮直接不许；选了完全权限的不问，跳转过去的也照开。
//!
//! 谁来批：这一轮是终端里打的，问终端；是能力交来的、它声明了 `approves` 又是全权的，问它；不然问终端或别的能批准的全权能力
//! （`edith attach` 接上来的终端就是一个）。权限不全的连接（中转的远程设备）自己不能批自己的。没人能批就不做。
//!
//! 不问：`--auto`（或环境变量 `EDITH_PERMISSION_MODE=auto`、`~/.edith/config.json` 的 `permissions.mode: "auto"`）；
//! `permissions.allow` 里的规则；这个会话里答过「都行」的（记在会话的设置里，重启了也算）。
//! 问着的时候改了这些、改选了权限，照新的不用问了的就不等了，直接做（钩子一定要问的除外）。
//! `permissions.deny` 的规则什么时候都挡。
//! 规则写法：`工具名` 或 `工具名(目标)`，目标末尾 `*` 按前缀：`run_shell(git status*)`、`fetch_url(github.com)`、`write_file`（见 rule.rs）。
//! 只认全局的 config.json：项目里的配置不能替你放开权限。

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::brain::Context;
use crate::permissions::Tools;
use crate::rule::{READS, Rule, WRITES};
use crate::{home, rule};

/// 命令行接上来跑的（edith attach "…"，多半是脚本在等它退出）：没有能批准的界面连着时最多等多久。别的不限时，人走开多久回来都还能点（同 Friday）。
/// EDITH_APPROVER_PATIENCE（秒）只给测试用
static ALONE: LazyLock<Duration> = LazyLock::new(|| {
    let seconds = std::env::var("EDITH_APPROVER_PATIENCE").ok().and_then(|seconds| seconds.parse().ok());
    Duration::from_secs(seconds.unwrap_or(600))
});

/// 2026-11-25 正在等批准的（键 waiting_key）→ 别处替用户答的决定（approvals.resolve：Friday 助手按设置自己批、用户在聊天工具里点了批准）。
/// 等着的那件（ask）和问审批人的循环（capabilities::ask_approval）都看它，谁先到算谁的；问着的 Friday 客户端照样收 approve.cancel
static ANSWERED: LazyLock<Mutex<HashMap<String, Option<Decision>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 一件待批准的键：会话 / 工具调用 / 子 Agent（主智能体的为空）
pub fn waiting_key(session: &str, call: &str, agent: &str) -> String {
    format!("{session}/{call}/{agent}")
}

fn request_key(request: &Value) -> String {
    waiting_key(request["session"].as_str().unwrap_or(""), request["call"].as_str().unwrap_or(""), request["agent"].as_str().unwrap_or(""))
}

/// 别处替用户答一件正在等的（approvals.resolve）：答上了回 true；没在等（答过了、没这件）回 false
pub fn resolve(session: &str, call: &str, agent: &str, decision: Decision) -> bool {
    match ANSWERED.lock().unwrap().get_mut(&waiting_key(session, call, agent)) {
        Some(answer) if answer.is_none() => {
            *answer = Some(decision);
            true
        }
        _ => false,
    }
}

/// 大脑刚起来，停在这件上的一轮（agent：派出去的子智能体）马上接着问（on）：还没问出来就答了的先收着。没问出来就结束了的划掉
pub fn expect(session: &str, call: &str, agent: &str, on: bool) {
    let mut answered = ANSWERED.lock().unwrap();
    let key = waiting_key(session, call, agent);
    if on {
        answered.entry(key).or_default();
    } else {
        answered.remove(&key);
    }
}

/// 这件有没有被别处答了（拿走），或者用户没点、另外说了话。子智能体等着的不看：那句是跟主智能体说的
pub fn take_answer(request: &Value) -> Option<Decision> {
    let answered = ANSWERED.lock().unwrap().get_mut(&request_key(request))?.take();
    answered.or_else(|| spoke(request).then_some(Decision::Instead))
}

fn spoke(request: &Value) -> bool {
    request["agent"].is_null() && crate::mind::spoke(request["session"].as_str().unwrap_or(""))
}

/// 一直开着的大脑（edith run）：没人能批时不马上不做，等能批准的连上来（Friday 客户端断了又连上、换一台设备打开）
static WAIT_FOR_APPROVER: AtomicBool = AtomicBool::new(false);

pub fn wait_for_approver() {
    WAIT_FOR_APPROVER.store(true, Ordering::Relaxed);
}

/// 这儿交来的活，大脑没了再起来还接着等吗：终端里打的那个人跟着大脑一起走了
pub fn lasts(origin: &str) -> bool {
    WAIT_FOR_APPROVER.load(Ordering::Relaxed) && !origin.starts_with("terminal")
}

/// 问着的时候隔一会儿看一眼：不用问他了没有
pub type Elsewhere<'a> = &'a dyn Fn() -> Option<Decision>;

/// 怎么答的
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// 这次行
    Allow,
    /// 这个会话里同类的都行
    Always,
    /// 不行（原因交给模型）
    Deny(String),
    /// 没点，另外说了话：先不做，那句马上塞进这一轮
    Instead,
}

impl Decision {
    /// 回给大脑的（approve 的回话）
    pub fn to_json(&self) -> Value {
        match self {
            Decision::Allow => json!({ "decision": "allow" }),
            Decision::Always => json!({ "decision": "always" }),
            Decision::Deny(reason) => json!({ "decision": "deny", "reason": reason }),
            Decision::Instead => json!({ "decision": "deny" }),
        }
    }

    pub fn parse(value: &Value) -> Decision {
        let reason = value["reason"].as_str().unwrap_or("").to_string();
        match value["decision"].as_str() {
            Some("allow") => Decision::Allow,
            Some("always") => Decision::Always,
            _ => Decision::Deny(reason),
        }
    }

    /// 终端里打的：y 这次、a 都行、别的不行（n 后面可以接原因）
    pub fn from_line(line: &str) -> Decision {
        let line = line.trim();
        let lower = line.to_lowercase();
        if matches!(lower.as_str(), "y" | "yes" | "是" | "行" | "好") {
            Decision::Allow
        } else if matches!(lower.as_str(), "a" | "always" | "都行") {
            Decision::Always
        } else {
            let reason = line.trim_start_matches(['n', 'N']).trim().to_string();
            Decision::Deny(reason)
        }
    }
}

/// 一件要批准的事
#[derive(Debug, Clone)]
pub struct Need {
    pub tool: String,
    /// 目标（命令、路径、网站、动作）
    pub target: String,
    /// 给人看的一句
    pub summary: String,
    /// 答「都行」时记下的规则
    always: Rule,
    /// 访问本机 / 内网
    pub private_network: bool,
    /// 读敏感的文件（什么权限模式都问）
    pub sensitive: bool,
    /// 自动模式下也问（能力说的：Friday 浏览器里点付款 / 登录、往密码框和卡号输入）
    pub stop: bool,
}

impl Need {
    /// 敏感的：整个目录放开过的也还要问
    fn guarded(&self) -> bool {
        self.sensitive || WRITES.contains(&self.tool.as_str()) && sensitive(Path::new(&self.target))
    }
}

/// 调用工具前的钩子（能力管的 PreToolUse）对这次调用的意见
#[derive(Debug, Default)]
pub struct Verdict {
    /// permissionDecision：allow 免确认、ask 一定问（deny 在调用前就拦下了）
    pub permission: Option<String>,
    pub reason: String,
    /// 能力替自己的动作说的批准要求（钩子回复的 need）：Some(None) = 不用批准，Some(Some(..)) = 照它问
    pub need: Option<Option<Need>>,
}

/// 钩子回复里的 need（EDITH 加的，Claude Code 没有）：false = 不用批准；{target, summary, rule, privateNetwork, sensitive, stop}
pub fn need_from(name: &str, value: &Value) -> Option<Option<Need>> {
    if value.as_bool() == Some(false) {
        return Some(None);
    }
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let flag = |key: &str| object.get(key).and_then(Value::as_bool).unwrap_or(false);
    let target = text("target");
    let summary = if text("summary").is_empty() { format!("{name}：{target}") } else { text("summary") };
    Some(Some(Need {
        tool: name.to_string(),
        always: Rule::parse(if text("rule").is_empty() { name } else { object["rule"].as_str().unwrap() }),
        target,
        summary,
        private_network: flag("privateNetwork"),
        sensitive: flag("sensitive"),
        stop: flag("stop"),
    }))
}

/// 0 按配置、1 问、2 不问（--auto）
static MODE: AtomicU8 = AtomicU8::new(0);
/// 会话里答过「都行」、没往设置里记的：客人的、藏起来的会话（用户看不到，也就收不回），写不进去的
static SESSION_RULES: LazyLock<Mutex<HashMap<String, Vec<Rule>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn set_auto(auto: bool) {
    MODE.store(if auto { 2 } else { 1 }, Ordering::Relaxed);
}

fn settings() -> Value {
    home::read_json(&home::dir().join("config.json")).map(|config| config["permissions"].clone()).unwrap_or(Value::Null)
}

fn auto() -> bool {
    match MODE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => std::env::var("EDITH_PERMISSION_MODE").ok().as_deref() == Some("auto") || settings()["mode"].as_str() == Some("auto"),
    }
}

fn rules(kind: &str) -> Vec<String> {
    settings()[kind].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn denied(need: &Need) -> Option<String> {
    rules("deny").into_iter().find(|rule| Rule::parse(rule).denies(&need.tool, &need.target))
}

fn allowed(need: &Need) -> bool {
    rules("allow").iter().any(|rule| Rule::parse(rule).allows(&need.tool, &need.target))
}

/// 会话里答过「都行」的里有管这件的
fn said_so(session: &str, need: &Need) -> bool {
    let kept = SESSION_RULES.lock().unwrap().get(session).cloned().unwrap_or_default();
    kept.iter().chain(&crate::desk::allowed(session)).any(|rule| rule.covers(&need.tool, &need.target, need.guarded()))
}

/// 答了「都行」：记下。正等着的同类看到了自己放行（news）
fn remember(context: &Context, rule: &Rule) {
    let session = context.session.as_str();
    let shown = context.tools == Tools::All && crate::sessions::owner_of(session).is_empty();
    if shown && crate::desk::allow(session, rule).is_ok() {
        crate::mind::changed(session, "prefs");
    } else {
        SESSION_RULES.lock().unwrap().entry(session.to_string()).or_default().push(rule.clone());
    }
}

/// 管要不要问的那些现在什么样：会话上选的（friday.json）、设置（config.json）、没往设置里记的「都行」
type Rules = ([Option<(std::time::SystemTime, u64)>; 2], usize);

/// 上回看过以后变了没有（seen 记着上回的）。刚写过的文件不算看过：有的盘一秒里写两回，修改时间是一样的
fn news(session: &str, seen: &Cell<Option<Rules>>) -> bool {
    let files = ["friday.json", "config.json"].map(|name| {
        let file = std::fs::metadata(home::dir().join(name)).ok()?;
        Some((file.modified().ok()?, file.len()))
    });
    let settled = files.iter().flatten().all(|(at, _)| at.elapsed().is_ok_and(|age| age > Duration::from_secs(2)));
    let kept = SESSION_RULES.lock().unwrap().get(session).map_or(0, Vec::len);
    let now = settled.then_some((files, kept));
    seen.replace(now) != now || now.is_none()
}

pub fn expand_home(text: &str) -> String {
    match text.strip_prefix("~/") {
        Some(rest) => crate::tools::slash_path(&home::user_home().join(rest)),
        None => text.to_string(),
    }
}

// MARK: - 要不要批准

/// 敏感的：密钥、凭据、EDITH 自己的数据（主令牌、模型的 apiKey）。链接指过去的也算
pub fn sensitive(path: &Path) -> bool {
    secret(path, crate::tools::slash_path)
        || rule::real(path).is_some_and(|there| secret(Path::new(&there), |root| rule::real(root).unwrap_or_default()))
}

/// written：path 是哪种写法（照字面的、真正在哪的），拿来比的目录也用哪种
fn secret(path: &Path, written: impl Fn(&Path) -> String) -> bool {
    let text = crate::tools::slash_path(path);
    let under = |root: &Path| {
        let root = written(root);
        !root.is_empty() && (text == root || text.starts_with(&format!("{root}/")))
    };
    let edith = home::dir();
    // 技能、插件是装来给它看的
    let open = || under(&edith.join("skills")) || crate::plugins::enabled().iter().any(|plugin| under(&plugin.dir));
    if under(&edith) && !open() {
        return true;
    }
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        matches!(
            name.as_str(),
            ".ssh"
                | ".gnupg"
                | ".aws"
                | ".azure"
                | ".kube"
                | ".netrc"
                | ".git-credentials"
                | ".npmrc"
                | ".pypirc"
                | ".docker"
                | "keychains"
        ) || name == ".env"
            || name.starts_with(".env.")
            || name.starts_with("id_rsa")
            || name.starts_with("id_ed25519")
            || name.starts_with("id_ecdsa")
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name.ends_with(".p12")
            || name == "credentials"
            || name == "login data"
            || name == "cookies"
    })
}

/// 读的时候不用问的地方：工作目录、这个会话的目录、用户给它另外加的（dirs）、临时目录、permissions.additionalDirectories
fn inside_roots(path: &Path, cwd: &Path, dirs: &[String]) -> bool {
    // 技能的文件夹也算：use_skill 读了之后要用里面的脚本、参考资料
    let mut roots = vec![home::workspace(), cwd.to_path_buf(), std::env::temp_dir()];
    roots.extend(crate::skills::dirs());
    roots.extend(dirs.iter().map(PathBuf::from));
    roots.extend(rules("additionalDirectories").iter().map(|dir| PathBuf::from(expand_home(dir))));
    roots.iter().any(|root| inside(path, root))
}

fn inside(path: &Path, root: &Path) -> bool {
    let (Some(path), Some(root)) = (rule::real(path), rule::real(root)) else { return false };
    path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

/// 网址的主机、端口
fn host_of(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let default = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once(']')?;
        return Some((host.to_string(), port.trim_start_matches(':').parse().unwrap_or(default)));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_lowercase(), port.parse().unwrap_or(default))),
        None => Some((authority.to_lowercase(), default)),
    }
}

/// 本机、内网、链路本地（云的元数据 169.254.169.254）……
pub fn private_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1])
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| private_address(&IpAddr::V4(v4)))
        }
    }
}

/// 这个网址指向本机 / 内网（主机名解析出来的任何一个地址是就算；解析不了不算）
pub fn private_url(url: &str) -> bool {
    let Some((host, port)) = host_of(url) else { return false };
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return true;
    }
    (host.as_str(), port).to_socket_addrs().map(|mut addresses| addresses.any(|address| private_address(&address.ip()))).unwrap_or(false)
}

fn text(arguments: &Map<String, Value>, key: &str) -> String {
    arguments.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() > limit { format!("{}…", text.chars().take(limit).collect::<String>()) } else { text.to_string() }
}

/// 这个工具调用要不要批准；要的话是什么事
pub fn classify(name: &str, arguments: &Map<String, Value>, cwd: &Path, dirs: &[String]) -> Option<Need> {
    let need = |target: String, summary: String, always: Rule| Need {
        tool: name.to_string(),
        target,
        summary,
        always,
        private_network: false,
        sensitive: false,
        stop: false,
    };
    let path = |key: &str| crate::tools::resolve(arguments.get(key).and_then(Value::as_str).unwrap_or("."), cwd);
    if READS.contains(&name) {
        let target = path("path");
        let shown = crate::tools::slash_path(&target);
        if sensitive(&target) {
            return Some(Need {
                sensitive: true, ..need(shown.clone(), format!("读敏感的文件 / 目录：{shown}"), Rule::new(name, &shown))
            });
        }
        if !inside_roots(&target, cwd, dirs) {
            let folder = if target.is_dir() { shown.clone() } else { target.parent().map(crate::tools::slash_path).unwrap_or_default() };
            return Some(need(shown.clone(), format!("读工作目录外的：{shown}"), Rule::within(name, &folder)));
        }
        return None;
    }
    match name {
        "write_file" | "edit_file" => {
            let target = path("path");
            let shown = crate::tools::slash_path(&target);
            let verb = if name == "write_file" { "写文件" } else { "改文件" };
            // 都行：项目里、加进来的目录里的都行；别处的、敏感的只是这一个
            let roots = [home::workspace(), cwd.to_path_buf()].into_iter().chain(dirs.iter().map(PathBuf::from));
            let root = roots.filter(|_| !sensitive(&target)).find(|root| inside(&target, root));
            let always = root.map_or_else(|| Rule::new(name, &shown), |root| Rule::within(name, &crate::tools::slash_path(&root)));
            Some(need(shown.clone(), format!("{verb}：{shown}"), always))
        }
        "run_shell" => {
            let command = text(arguments, "command");
            Some(need(
                command.clone(),
                format!("跑命令：{}（在 {}）", clip(&command, 300), crate::tools::strip_verbatim(cwd).display()),
                Rule::new(name, &command),
            ))
        }
        "fetch_url" => {
            let url = text(arguments, "url");
            let host = host_of(&url).map(|(host, _)| host).unwrap_or_default();
            let mut need = need(host.clone(), format!("打开网页：{}", clip(&url, 300)), Rule::new(name, &host));
            if private_url(&url) {
                need.private_network = true;
                need.summary = format!("访问本机 / 内网地址：{}", clip(&url, 300));
            }
            Some(need)
        }
        _ => {
            let shown = clip(&Value::Object(arguments.clone()).to_string(), 300);
            if crate::capabilities::is_action(name) && !crate::capabilities::is_read_only(name) {
                return Some(need(name.to_string(), format!("能力的动作 {name}：{shown}"), Rule::new(name, "")));
            }
            if crate::mcp::is_tool(name) && !crate::mcp::is_read_only(name) && !crate::mcp::auto_approved(name) {
                return Some(need(name.to_string(), format!("MCP 工具 {name}：{shown}"), Rule::new(name, "")));
            }
            None
        }
    }
}

/// Friday 选的权限模式（只有全权的连接带得来）放不放行：完全 = 都不问；自动 = 删除类、改系统的才问（同 Friday 的 approvalFor）；
/// 计划、没选照 EDITH 的规则问
/// 能力说了要停下来问的（Friday 浏览器里点付款 / 登录、往密码框和卡号输入，同 Friday 的 stopFor）自动模式下也问
fn mode_allows(name: &str, arguments: &Map<String, Value>, mode: Option<&str>, stop: bool) -> bool {
    let command = arguments.get("command").and_then(Value::as_str);
    let path = arguments.get("path").and_then(Value::as_str);
    match mode {
        Some("full") => true,
        Some("auto") => {
            !friday_core::approval::is_destructive(name, command, cfg!(windows))
                && !(home::stops("system") && friday_core::approval::is_system_change(name, command, path))
                && !stop
        }
        _ => false,
    }
}

/// 不用问人就能做（命令正文里的 !`命令` 先跑不先跑）：没有 deny 规则拦着，而且模式放行、规则放开或者命令自己放开了
pub fn free(name: &str, arguments: &Map<String, Value>, cwd: &Path, mode: Option<&str>, grants: &[crate::commands::Grant]) -> bool {
    let Some(need) = classify(name, arguments, cwd, &[]) else { return true };
    !need.sensitive
        && !need.private_network
        && denied(&need).is_none()
        && (auto()
            || mode_allows(name, arguments, mode, need.stop)
            || allowed(&need)
            || grants.iter().any(|grant| grant.allows(name, &need.target, cwd)))
}

/// 照现在选的权限、规则，不用问就能做的：里面是许不许访问本机 / 内网
fn open(need: &Need, arguments: &Map<String, Value>, cwd: &Path, context: &Context, guest: bool) -> Option<bool> {
    if auto() {
        return Some(!guest);
    }
    // 完全权限的，本机 / 内网也照开（跳转过去的也是）；敏感的文件照样问
    let mode = context.mode();
    let full = mode.as_deref() == Some("full");
    if !guest && (full || !need.private_network) && !need.sensitive && mode_allows(&need.tool, arguments, mode.as_deref(), need.stop) {
        return Some(full);
    }
    // 用户这一轮打的命令（allowed-tools）放开了的
    let granted = || context.grants.iter().any(|grant| grant.allows(&need.tool, &need.target, cwd));
    if !guest && !need.sensitive && !need.private_network && granted() {
        return Some(false);
    }
    (allowed(need) || said_so(&context.session, need)).then_some(!guest && need.private_network)
}

/// 用工具之前：要批准的去问；不许做返回原因（交给模型）。Ok 里是许不许访问本机 / 内网（fetch_url 每一跳都看）
pub fn check(
    call: &str,
    name: &str,
    arguments: &Map<String, Value>,
    cwd: &Path,
    context: &Context,
    cancel: &AtomicBool,
    verdict: &Verdict,
) -> Result<bool, String> {
    let guest = context.tools != Tools::All;
    let forced = verdict.permission.as_deref() == Some("ask");
    let mut need = match &verdict.need {
        Some(given) => given.clone(),
        None => classify(name, arguments, cwd, &context.dirs()),
    };
    // 钩子要确认、本来不用批准的：照样问一声
    if forced && need.is_none() {
        let shown = clip(&Value::Object(arguments.clone()).to_string(), 300);
        need = Some(Need {
            tool: name.to_string(),
            target: name.to_string(),
            summary: format!("用 {name}：{shown}"),
            always: Rule::new(name, ""),
            private_network: false,
            sensitive: false,
            stop: false,
        });
    }
    // 主人的这一轮：问过、批了的（或 --auto）可以访问本机 / 内网；客人的从来不行
    let Some(mut need) = need else { return Ok(!guest && auto()) };
    if need.private_network && guest {
        return Err(format!("不许：{}（权限不全的连接交来的这一轮不能访问本机 / 内网）", need.summary));
    }
    if let Some(rule) = denied(&need) {
        return Err(format!("不许：{}（~/.edith/config.json 的 permissions.deny：{rule}）", need.summary));
    }
    // 钩子说免确认（同 Claude Code：deny 规则照样拦）
    if verdict.permission.as_deref() == Some("allow") {
        return Ok(!guest && need.private_network);
    }
    if forced && !verdict.reason.is_empty() {
        need.summary = format!("{}（钩子：{}）", need.summary, verdict.reason);
    }
    if !forced && let Some(near) = open(&need, arguments, cwd, context, guest) {
        return Ok(near);
    }
    let request = json!({
        "session": context.session,
        "turn": context.turn,
        "tool": need.tool,
        "target": need.target,
        "summary": need.summary,
        // 答「都行」放开的是什么
        "always": need.always.words(),
        "arguments": arguments,
        "origin": context.origin,
        // 是哪一个工具调用（同 tool 事件的 id：界面按它把确认按钮放在那张工具卡片上）
        "call": call,
        // 子 Agent 要做的：是哪一个（它的运行记录里的那张卡片）
        "agent": context.me.as_ref().map(|me| me.id.clone()),
        // 藏起来的会话是谁的（助手自己的是 #assistant）：只列普通会话的界面不用摆出来，由它的主人去问
        "owner": crate::sessions::owner_of(&context.session),
    });
    // 等批准的这件事推给看事件的能力（Friday 助手的状态板标「等确认」）；答了、没人答再推一条结束
    let about = |key: &str, value: Value| {
        let mut data = json!({ "call": call, "tool": need.tool, "summary": need.summary, "agent": request["agent"], "waiting": false });
        data[key] = value;
        data
    };
    let approval = |key: &str, value: Value| crate::mind::emit(&context.session, &context.turn, "approval", about(key, value));
    // 他说的话还没看到：先看那句，不拿可能已经过时的事去问
    if !guest && spoke(&request) {
        return Err(instead(&need.summary));
    }
    approval("waiting", json!(true));
    let held = context.hold(json!({ "type": "approval", "data": about("waiting", json!(true)) }));
    // 等着时别处替他答了；或者改选了权限、放开了规则，照新的不用问了
    let (seen, near) = (Cell::new(None), Cell::new(need.private_network));
    let elsewhere = || {
        take_answer(&request).or_else(|| {
            let look = !forced && news(&context.session, &seen) && denied(&need).is_none();
            near.set(look.then(|| open(&need, arguments, cwd, context, guest)).flatten()?);
            Some(Decision::Allow)
        })
    };
    let asked =
        ask(&request, &elsewhere, &context.origin, guest, cancel).or_else(|| (!guest && spoke(&request)).then_some(Decision::Instead));
    drop(held);
    match &asked {
        None => approval("waiting", json!(false)),
        Some(Decision::Instead) => approval("instead", json!(true)),
        Some(decision) => approval("approved", json!(!matches!(decision, Decision::Deny(_)))),
    }
    let decision = asked.ok_or_else(|| {
        format!(
            "没做：{}——要批准，可是没人能批（不在终端里，也没有能批准的能力）。让用户在终端里跑、用 edith --auto，或在 ~/.edith/config.json 的 permissions.allow 里放开",
            need.summary
        )
    })?;
    match decision {
        Decision::Allow => Ok(near.get()),
        Decision::Always => {
            remember(context, &need.always);
            Ok(need.private_network)
        }
        Decision::Deny(reason) => {
            let reason = if reason.is_empty() { String::new() } else { format!("，用户说：{reason}") };
            Err(format!("用户没批准：{}{reason}。别换个办法硬做，按用户的意思来（不清楚就问）", need.summary))
        }
        Decision::Instead => Err(instead(&need.summary)),
    }
}

fn instead(summary: &str) -> String {
    format!("用户没批准，先说了别的（就在后面），所以没做：{summary}。按那句来；看完还是该做这一步的，照样再做一次，会再问他")
}

/// 问谁（见 ask_once）；一直开着的大脑没人能批时等一个连上来（问着的断了也接着等），等到这一轮被停下；命令行里跑的只等 ALONE
fn ask(request: &Value, elsewhere: Elsewhere, origin: &str, guest: bool, cancel: &AtomicBool) -> Option<Decision> {
    // 等着时别处能替用户答（approvals.resolve）；客人的不行（客人不能替自己放开审批）
    let key = request_key(request);
    if !guest {
        ANSWERED.lock().unwrap().entry(key.clone()).or_default();
    }
    let decision = ask_waiting(request, elsewhere, origin, guest, cancel);
    ANSWERED.lock().unwrap().remove(&key);
    decision
}

fn ask_waiting(request: &Value, elsewhere: Elsewhere, origin: &str, guest: bool, cancel: &AtomicBool) -> Option<Decision> {
    let from_terminal = origin.starts_with("terminal");
    let mut alone = Instant::now();
    let mut told = false;
    loop {
        if let Some(decision) = elsewhere() {
            return Some(decision);
        }
        let asked = Instant::now();
        if let Some(decision) = ask_once(request, elsewhere, origin, guest, cancel) {
            return Some(decision);
        }
        if let Some(decision) = elsewhere() {
            return Some(decision);
        }
        // 刚才有人能批、断了：从这会儿算起
        if asked.elapsed().as_secs() > 0 {
            alone = Instant::now();
        }
        if !WAIT_FOR_APPROVER.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) || from_terminal && alone.elapsed() >= *ALONE {
            return None;
        }
        if from_terminal && !told {
            told = true;
            let (session, turn) = (request["session"].as_str().unwrap_or(""), request["turn"].as_str().unwrap_or(""));
            let summary = request["summary"].as_str().unwrap_or("");
            crate::mind::emit(
                session,
                turn,
                "notice",
                json!({ "text": format!("要批准（{summary}），等能批准的界面连上来（最多 {} 分钟）", ALONE.as_secs() / 60) }),
            );
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 问一次：这一轮的来源能批就问它；不然终端；不然别的能批准的全权能力。都没有（或问着的断了）返回 None
fn ask_once(request: &Value, elsewhere: Elsewhere, origin: &str, guest: bool, cancel: &AtomicBool) -> Option<Decision> {
    if origin.is_empty() && terminal_ready() {
        return terminal(request, elsewhere, cancel);
    }
    // 交话的能力能批：问全部能批准的（同一台的几个 Friday 客户端都显示待确认，谁先答算谁的）
    if !guest
        && !origin.is_empty()
        && crate::capabilities::can_approve(origin)
        && let Some(decision) = crate::capabilities::ask_approval(request, elsewhere, cancel)
    {
        return Some(decision);
    }
    if terminal_ready() {
        return terminal(request, elsewhere, cancel);
    }
    // 别的能批准的全权能力（客人自己不能批自己的）
    crate::capabilities::ask_approval(request, elsewhere, cancel)
}

// MARK: - 终端里批

/// 这个进程的终端能批（stdin、stderr 都是终端时 main 打开）
static TERMINAL: AtomicBool = AtomicBool::new(false);
/// 等终端答的那一件（一次只问一件）
static PENDING: Mutex<Option<Sender<Decision>>> = Mutex::new(None);
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub fn enable_terminal() {
    TERMINAL.store(true, Ordering::Relaxed);
}

fn terminal_ready() -> bool {
    TERMINAL.load(Ordering::Relaxed)
}

/// 终端打的一行：交给在等的那一件；没在等返回 false
pub fn answer_terminal(line: &str) -> bool {
    match PENDING.lock().unwrap().take() {
        Some(sender) => {
            let _ = sender.send(Decision::from_line(line));
            true
        }
        None => false,
    }
}

pub fn prompt_text(summary: &str) -> String {
    format!("\x1b[33m要批准吗：{summary}\x1b[0m\n  y 这次行 · a 这个会话里同类的都行 · n 不行（n 后面可以写原因）> ")
}

fn terminal(request: &Value, elsewhere: Elsewhere, cancel: &AtomicBool) -> Option<Decision> {
    let _turn = ONE_AT_A_TIME.lock().unwrap();
    let (sender, receiver) = mpsc::channel();
    *PENDING.lock().unwrap() = Some(sender);
    eprint!("\n{}", prompt_text(request["summary"].as_str().unwrap_or("")));
    let _ = std::io::stderr().flush();
    let asked = Instant::now();
    loop {
        match receiver.recv_timeout(crate::capabilities::glance(asked)) {
            Ok(decision) => return Some(decision),
            Err(RecvTimeoutError::Disconnected) => return Some(Decision::Deny(String::new())),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if cancel.load(Ordering::Relaxed) {
            PENDING.lock().unwrap().take();
            eprintln!();
            return Some(Decision::Deny("没等到回答".into()));
        }
        // 别的界面里答了、说了话，改了权限
        if let Some(decision) = elsewhere() {
            PENDING.lock().unwrap().take();
            eprintln!();
            return Some(decision);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answered_elsewhere_only_while_waiting() {
        // approvals.resolve：只有正在等的那件能被别处答；答过一次就不能再答；等着的拿走这个决定
        let request = json!({ "session": "s-resolve", "call": "call_1", "agent": null });
        assert!(!resolve("s-resolve", "call_1", "", Decision::Allow), "没在等");
        ANSWERED.lock().unwrap().insert(request_key(&request), None);
        assert!(resolve("s-resolve", "call_1", "", Decision::Deny("先别删".into())));
        assert!(!resolve("s-resolve", "call_1", "", Decision::Allow), "已经答过了");
        assert!(!resolve("s-resolve", "call_2", "", Decision::Allow), "不是这件");
        assert_eq!(take_answer(&request), Some(Decision::Deny("先别删".into())));
        assert_eq!(take_answer(&request), None);
        ANSWERED.lock().unwrap().remove(&request_key(&request));
    }

    #[test]
    fn directories_added_to_the_session_need_no_asking() {
        let (cwd, dirs) = (Path::new("/没有的/甲"), ["/没有的/乙".to_string()]);
        let asks = |path: &str, dirs: &[String]| {
            let arguments = json!({ "path": path });
            classify("read_file", arguments.as_object().unwrap(), cwd, dirs).is_some()
        };
        assert_eq!((asks("/没有的/甲/a", &[]), asks("/没有的/乙/a", &[]), asks("/没有的/乙/a", &dirs)), (false, true, false));
        // 名字开头一样的别的目录不算；里面敏感的照样问
        assert_eq!((asks("/没有的/乙二/a", &dirs), asks("/没有的/乙/.env", &dirs)), (true, true));
    }

    #[test]
    fn addresses_and_answers() {
        assert!(private_url("http://127.0.0.1:8080/x") && private_url("http://[::1]/") && private_url("http://169.254.169.254/latest"));
        assert!(private_url("http://localhost/") && private_url("http://10.1.2.3/") && private_url("http://192.168.20.239:22/"));
        assert!(!private_url("https://93.184.216.34/"));
        assert!(
            sensitive(Path::new("/Users/x/.ssh/id_rsa"))
                && sensitive(Path::new("/w/.env.local"))
                && !sensitive(Path::new("/w/src/main.rs"))
        );
        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!("edith-sensitive-{}", std::process::id()));
            std::fs::create_dir_all(dir.join(".ssh")).unwrap();
            let link = |name: &str, to: &Path| {
                let at = dir.join(name);
                let _ = std::fs::remove_file(&at);
                std::os::unix::fs::symlink(to, &at).unwrap();
                sensitive(&at)
            };
            std::fs::write(dir.join(".env"), "x").unwrap();
            std::fs::write(dir.join("a.txt"), "x").unwrap();
            assert!(link("笔记", &dir.join(".env")) && link("钥匙", &dir.join(".ssh")) && !link("别的", &dir.join("a.txt")));
            std::fs::remove_dir_all(&dir).unwrap();
        }
        assert_eq!(Decision::from_line("n 别删"), Decision::Deny("别删".into()));
        assert_eq!(Decision::from_line("a"), Decision::Always);
    }

    #[test]
    fn friday_permission_modes() {
        // 停不停要读设置：别的测试正换着家目录，排队用自己的
        let _home = crate::home::own_home();
        unsafe { std::env::set_var("EDITH_HOME", std::env::temp_dir().join(format!("edith-modes-{}", std::process::id()))) };
        let arguments = |value: Value| value.as_object().unwrap().clone();
        let write = arguments(json!({ "path": "a.txt", "content": "x" }));
        let remove = arguments(json!({ "command": "rm -rf build" }));
        let list = arguments(json!({ "command": "ls" }));
        let system = arguments(json!({ "path": "/etc/hosts", "content": "x" }));
        // 完全：都不问；自动：删除类、往系统目录写的才问；计划、没选：照 EDITH 的规则
        assert!(mode_allows("run_shell", &remove, Some("full"), false));
        assert!(mode_allows("write_file", &write, Some("auto"), false) && mode_allows("run_shell", &list, Some("auto"), false));
        assert!(!mode_allows("run_shell", &remove, Some("auto"), false) && !mode_allows("write_file", &system, Some("auto"), false));
        assert!(!mode_allows("write_file", &write, Some("plan"), false) && !mode_allows("write_file", &write, None, false));
        // 能力说要停下来问的：自动模式也问、完全不问
        assert!(
            !mode_allows("friday__browser_act", &list, Some("auto"), true) && mode_allows("friday__browser_act", &list, Some("full"), true)
        );
    }

    /// 网址照选的权限来：完全的什么地址都不问，跳到内网的也照开；别的模式本机 / 内网要问，客人的、deny 拦着的照旧不行
    #[test]
    fn addresses_follow_the_mode() {
        let _home = crate::home::own_home();
        let home = std::env::temp_dir().join(format!("edith-addresses-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.json"), json!({ "permissions": { "mode": "ask", "deny": ["fetch_url(10.0.0.9)"] } }).to_string())
            .unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        // 没人能批、已经让停了：要问的当场就是没做
        let go = |mode: &str, name: &str, arguments: Value, tools: Tools, need: Option<Value>| {
            let context =
                Context { prefs: crate::brain::Prefs { mode: Some(mode.into()), ..Default::default() }, tools, ..Default::default() };
            let verdict = Verdict { need: need.and_then(|need| need_from(name, &need)), ..Default::default() };
            check("call_1", name, arguments.as_object().unwrap(), Path::new("."), &context, &AtomicBool::new(true), &verdict)
        };
        let open = |mode: &str, url: &str| go(mode, "fetch_url", json!({ "url": url }), Tools::All, None);
        let (near, far) = ("http://127.0.0.1:1/", "https://93.184.216.34/");
        assert_eq!((open("full", near), open("full", far)), (Ok(true), Ok(true)));
        assert_eq!(open("auto", far), Ok(false));
        assert!(open("auto", near).unwrap_err().contains("访问本机 / 内网地址") && open("plan", far).is_err());
        assert!(open("full", "http://10.0.0.9/").unwrap_err().contains("permissions.deny"));
        assert!(go("full", "fetch_url", json!({ "url": near }), Tools::Read, None).unwrap_err().contains("权限不全"));
        assert!(go("full", "fetch_url", json!({ "url": far }), Tools::Read, None).is_err(), "客人的照样问");
        // 浏览器里打开的一样；敏感的文件完全的也问
        let need = Some(json!({ "target": "localhost", "summary": "在浏览器里打开本机地址", "privateNetwork": true }));
        let browse = |mode: &str| go(mode, "friday__browser_navigate", json!({ "url": near }), Tools::All, need.clone());
        assert!(browse("full").is_ok() && browse("auto").is_err());
        assert!(go("full", "read_file", json!({ "path": home.join(".env") }), Tools::All, None).is_err());
        let _ = std::fs::remove_dir_all(home);
    }

    /// 等着时改了设置：看得出来；没改的过一会儿就不再重新判
    #[test]
    fn notices_changed_rules() {
        let _home = crate::home::own_home();
        let home = std::env::temp_dir().join(format!("edith-news-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        let seen = Cell::new(None);
        assert!(news("s-news", &seen) && !news("s-news", &seen), "还没有设置：看一回就够");
        SESSION_RULES.lock().unwrap().insert("s-news".into(), vec![Rule::new("run_shell", "ls")]);
        assert!(news("s-news", &seen) && !news("s-news", &seen), "没往设置里记的「都行」");
        let file = home.join("friday.json");
        let write = |age: u64| {
            std::fs::write(&file, "{}").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        write(60);
        assert!(news("s-news", &seen) && !news("s-news", &seen));
        // 刚写过的接着看：同一秒里可能又改
        write(0);
        assert!(news("s-news", &seen) && news("s-news", &seen));
        SESSION_RULES.lock().unwrap().remove("s-news");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn hook_needs() {
        // 能力替自己的动作说的批准要求：false 不用批准；对象照它问（按网站记「都行」）
        assert!(matches!(need_from("friday__browser_read", &json!(false)), Some(None)));
        let need = need_from(
            "friday__browser_navigate",
            &json!({ "target": "localhost", "summary": "在浏览器里打开本机地址", "rule": "friday__browser_navigate(localhost)", "privateNetwork": true }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(need.always, Rule::new("friday__browser_navigate", "localhost"));
        assert!(need.private_network && !need.stop);
        assert!(need_from("x", &json!(1)).is_none());
    }
}
