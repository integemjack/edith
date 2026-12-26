//! 数据和配置（同 Claude Code 的做法）：
//! - 全局 `~/.edith`（`EDITH_HOME` 换地方）：模型、提示词、全局配置、在跑的大脑登记（instances/）、下载的工具（tools/）；
//! - 每个工作目录的**数据**也在全局：`~/.edith/projects/<工作目录的路径，不是字母数字的换成 ->-<路径哈希前 8 位>/`（会话 sessions/、日志 logs/），
//!   项目目录里不放会话——同一个目录开几个大脑各写各的会话文件，worktree 删了对话也不丢；
//! - 项目目录 `<工作目录>/.edith` 只放**配置**：`*.json` 提交进仓库大家共用，`*.local.json` 只给自己（不提交）。

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, PoisonError, RwLock};

use serde_json::{Value, json};

/// 发布时是标签（工作流用 EDITH_VERSION 编进来），自己编的是工程里写的
pub const VERSION: &str = match option_env!("EDITH_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// 用户的家目录（Unix 的 HOME、Windows 的 USERPROFILE）
pub fn user_home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// 全局数据目录
/// 数据根：EDITH_HOME；没指时 ~/.edith——它的 storage.json 里换过位置（Friday 设置 › 文件存放位置，edith-friday 搬的）就用换过的
pub fn dir() -> PathBuf {
    match std::env::var_os("EDITH_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let default = user_home().join(".edith");
            let root = read_json(&default.join("storage.json"))
                .and_then(|pointer| pointer.get("root").and_then(Value::as_str).map(|root| root.trim().to_string()))
                .filter(|root| !root.is_empty());
            root.map(PathBuf::from).unwrap_or(default)
        }
    }
}

/// 起来时：edith-friday 正在搬数据（默认位置有 storage.moving，写着它的进程号），等它搬完再开始——现在写进去的搬不走；
/// 搬过的地方找不到了（外置盘没插）说清楚，不在那里另建一份空的
pub fn settle() -> Result<(), String> {
    if std::env::var_os("EDITH_HOME").is_some_and(|dir| !dir.is_empty()) {
        return Ok(());
    }
    let marker = user_home().join(".edith").join("storage.moving");
    let moving = || read_json(&marker).and_then(|value| value["pid"].as_i64()).is_some_and(running);
    if moving() {
        eprintln!("（正在搬数据，等它搬完…）");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1800);
        while moving() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    let root = dir();
    if root != user_home().join(".edith") && !root.is_dir() {
        return Err(format!("数据放在 {}，现在找不到它（盘没接上？）", root.display()));
    }
    Ok(())
}

/// 数据目录这次运行里见过、现在没了（放它的盘被拔掉）：说清楚。这时什么都不往原处写——另建一份空的，盘接回来还可能挂不回老地方
pub fn gone() -> Result<(), String> {
    static SEEN: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
    let root = dir();
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let known = seen.as_ref() == Some(&root);
    if root.is_dir() {
        if !known {
            *seen = Some(root);
        }
    } else if known {
        return Err(format!("放对话和设置的地方找不到了：{}（盘没接上？）。接回来再发一次就接着来", root.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn running(pid: i64) -> bool {
    pid > 0 && unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn running(pid: i64) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
}

static WORKSPACE: RwLock<Option<PathBuf>> = RwLock::new(None);
static STDIN_TERMINAL: OnceLock<bool> = OnceLock::new();

/// 标准输入是不是终端（起来时看一次就记住）：Windows 上同一个句柄的同步读写排队，有线程在读标准输入时
/// 再问 is_terminal（它会查句柄的文件名认 msys 终端）会一直等着
pub fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal;
    *STDIN_TERMINAL.get_or_init(|| std::io::stdin().is_terminal())
}

/// 定下这次的工作目录（启动时一次，后来的不算）
pub fn set_workspace(dir: PathBuf) {
    WORKSPACE.write().unwrap_or_else(PoisonError::into_inner).get_or_insert(dir);
}

/// 换到另一个工作目录（只有 attach --stdio 会：它自己不干活，bridge.rs）
pub fn change_workspace(dir: PathBuf) {
    *WORKSPACE.write().unwrap_or_else(PoisonError::into_inner) = Some(dir);
}

/// 工作目录：这个大脑管的那个目录（没定过是当前目录）
pub fn workspace() -> PathBuf {
    let known = WORKSPACE.read().unwrap_or_else(PoisonError::into_inner).clone();
    known.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 项目这一层的配置：`<工作目录>/.edith`
pub fn workspace_data() -> PathBuf {
    workspace().join(".edith")
}

/// 这个工作目录的数据（会话、日志）：`~/.edith/projects/<可读的名字>-<哈希>`。
/// 可读的名字：路径里不是字母数字的换成 -（中文等字母照留），太长的留后面 60 个字；
/// 哈希：完整路径的 SHA-256 前 8 位——只换字符会撞（`/x/项目 一` 和 `/x/项目-一`、`a/b-c` 和 `a/b/c`）
/// `edith -w` 开的 worktree（`<仓库>/.edith/worktrees/<编号>`）的数据记在仓库那里：回到仓库 -c、edith sessions 都找得到，
/// worktree 删了对话也还在
pub fn project_dir() -> PathBuf {
    dir().join("projects").join(project_key(&data_workspace()))
}

/// 这个目录自己名下有没有会话
fn has_sessions(workspace: &Path) -> bool {
    let place = dir().join("projects").join(project_key(workspace)).join("sessions");
    std::fs::read_dir(place).is_ok_and(|mut all| all.next().is_some())
}

/// 界面点名的这个目录归哪个大脑：往上找（同 edith-friday），给的是子目录时接的还是 Friday 用的那个，不另起一个。
/// 子目录自己名下有会话（在终端里写明了它聊的、后来外面才建了仓库）的就接它自己的，不然桌面上列着、点了却没有
pub fn workspace_of(dir: &Path) -> PathBuf {
    if has_sessions(dir) { dir.to_path_buf() } else { find_workspace(dir) }
}

/// 数据算在哪个目录名下：edith 开的 worktree 算它的仓库，别的就是工作目录
pub fn data_workspace() -> PathBuf {
    let workspace = workspace();
    let worktrees = workspace.parent();
    let edith = worktrees.and_then(Path::parent);
    match (worktrees, edith, edith.and_then(Path::parent)) {
        (Some(worktrees), Some(edith), Some(repository))
            if worktrees.file_name().is_some_and(|name| name == "worktrees") && edith.file_name().is_some_and(|name| name == ".edith") =>
        {
            repository.to_path_buf()
        }
        _ => workspace,
    }
}

pub fn project_key(workspace: &Path) -> String {
    use sha2::Digest;
    let path = workspace.to_string_lossy().into_owned();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path).to_string();
    let readable: Vec<char> = path.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    let readable: String = readable[readable.len().saturating_sub(60)..].iter().collect();
    let digest = sha2::Sha256::digest(path.as_bytes());
    let hash: String = digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{hash}", readable.trim_matches('-'))
}

/// 从 start 往上找工作目录：先碰到有 .edith/ 的目录就是它（全局数据目录那个不算，家目录的 `~/.edith` 也不算——那是默认的全局数据目录，
/// 不说明家目录是个项目；EDITH_HOME 换到别处时它照样在）；碰到 git 仓库的根（有 .git，
/// git worktree 的根是个 .git 文件）就停在那里——每个 worktree 自成一个工作目录，不会找到外面主仓库的 .edith；
/// 都没有用 start 本身
pub fn find_workspace(start: &Path) -> PathBuf {
    let global = std::fs::canonicalize(dir()).unwrap_or_else(|_| dir());
    let user = std::fs::canonicalize(user_home()).unwrap_or_else(|_| user_home());
    let mut current = Some(start);
    while let Some(candidate) = current {
        let data = candidate.join(".edith");
        let is_home = std::fs::canonicalize(candidate).is_ok_and(|real| real == user);
        if data.is_dir() && !is_home && std::fs::canonicalize(&data).unwrap_or(data) != global {
            return candidate.to_path_buf();
        }
        if candidate.join(".git").exists() {
            return candidate.to_path_buf();
        }
        current = candidate.parent();
    }
    start.to_path_buf()
}

/// 工作目录写给别人看的样子（登记、握手）：Windows 上不带 \\?\。edith-friday 找大脑、起大脑时拿的锁都照这个写法，
/// 两边写的不一样就找不到，会在同一个目录再起一个
pub fn workspace_name(workspace: &Path) -> String {
    crate::tools::strip_verbatim(workspace).to_string_lossy().into_owned()
}

/// 一个工作目录的键（登记、锁的文件名用）：完整路径的 SHA-256 前 16 位
pub fn workspace_key(workspace: &Path) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(workspace_name(workspace).as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// 读写不成的原因：常碰到的说人话
pub fn why(error: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match error.kind() {
        StorageFull | QuotaExceeded => "磁盘满了".into(),
        PermissionDenied => "没有权限".into(),
        ReadOnlyFilesystem => "那个盘是只读的".into(),
        _ => error.to_string(),
    }
}

/// 文件在、但不是 JSON（多半是手改漏了个逗号）：说清在第几行
pub fn broken(path: &Path) -> Option<String> {
    let text = std::fs::read(path).ok()?;
    let error = serde_json::from_slice::<Value>(&text).err()?;
    Some(format!("{} 读不懂：第 {} 行附近不是正确的 JSON（多了、少了逗号或引号？）", path.display(), error.line()))
}

/// 做一件事，里面崩了（程序的毛病）也要有个交代：等着结果的不能一直等
pub fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|cause| {
        let said = cause.downcast_ref::<String>().map(String::as_str).or(cause.downcast_ref::<&str>().copied()).unwrap_or("");
        format!("EDITH 自己出了错：{said}")
    })
}

/// 写只有自己能读的（令牌）：先建好空的、收紧权限，再写内容
pub fn write_private(path: &Path, value: &Value) -> Result<(), String> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let failed = |error: std::io::Error| format!("写不了 {}：{}", path.display(), why(&error));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let done = options.open(&temp).and_then(|mut file| {
        std::io::Write::write_all(&mut file, format!("{value:#}\n").as_bytes())?;
        std::fs::rename(&temp, path)
    });
    done.inspect_err(|_| drop(std::fs::remove_file(&temp))).map_err(failed)
}

/// 先写临时文件再换名（写到一半退出不留半份）
pub fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    if path.starts_with(dir()) {
        gone()?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("建不了 {}：{}", parent.display(), why(&error)))?;
    }
    friday_core::writer::write_now(path, text.as_bytes()).map_err(|error| format!("写不了 {}：{}", path.display(), why(&error)))
}

/// 改几个进程都在写的文件时拿着（密钥库、模型配置、记忆、friday.json：各目录的大脑、edith-friday 网关都读回来、改、整个写回去），
/// 不然两边同时改，后写的会把先写的盖掉。同一个线程里可以套着拿。网关用的是同一个文件：~/.edith/.writing
pub struct Hold;

thread_local! {
    static HELD: std::cell::RefCell<(usize, Option<std::fs::File>)> = const { std::cell::RefCell::new((0, None)) };
}

pub fn hold() -> Hold {
    HELD.with_borrow_mut(|(depth, file)| {
        *depth += 1;
        if *depth > 1 {
            return;
        }
        if gone().is_err() {
            return;
        }
        let _ = std::fs::create_dir_all(dir());
        // 只追加打开的在 Windows 上锁不住：要带 read
        let Ok(lock) = std::fs::OpenOptions::new().create(true).read(true).append(true).open(dir().join(".writing")) else { return };
        // 拿着的都是写个小文件的工夫；真有卡住的，等够了照样写，不能一起卡住
        for _ in 0..1000 {
            match lock.try_lock() {
                Ok(()) => {
                    *file = Some(lock);
                    break;
                }
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });
    Hold
}

impl Drop for Hold {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|(depth, file)| {
            *depth -= 1;
            if *depth == 0 {
                *file = None;
            }
        });
    }
}

/// 改成只有自己能读（里面有密钥的）
pub fn only_mine(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o600));
    }
}

/// 大脑用的模型（OpenAI 兼容接口）
#[derive(Debug, Clone)]
pub struct Model {
    /// config.json 的 engines 里的 id（顶层的是 desk::TOP）、显示的名字
    pub id: String,
    pub title: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// none / toggle / effort / thinkingType（== Friday 的 ThinkingSupport；不写按地址推断）
    pub thinking: String,
    pub enable_thinking: bool,
    pub temperature: f64,
    pub supports_vision: bool,
    /// 2026-11-26 能不能看图定了没有（visionChecked 是「接口地址|模型名」或手动设过）：没定的第一次带图发出去、接口收了，
    /// 在后台发一张小图核对一次（vision.rs）
    pub vision_settled: bool,
    /// 额外请求参数（JSON 对象的文本，盖掉同名的）
    pub extra_body: String,
    /// 用户填的上下文上限（limits.rs）；没填是 0
    pub context_tokens: i64,
    /// 一开始同时发几个请求（gate.rs）；没填是 4
    pub max_concurrency: Option<i64>,
    /// 密钥在密钥库里的名字（engines 里的 apiKeySecret；顶层的模型是空）：顺手记的服务用量按「地址|密钥名」记（usage.rs）
    pub secret_name: String,
    /// 是替哪个顶上的（那个额度用完了，standin.rs）
    pub stands_for: Option<String>,
}

/// 设置里关掉的工具（config.json 的 `disabledTools`，Friday 的 设置 › 工具 经网关改它）
pub fn disabled_tools() -> Vec<String> {
    read_json(&dir().join("config.json"))
        .and_then(|config| config.get("disabledTools").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// 用户另写的系统提示（config.json 的 `systemPrompt`，Friday 的 设置 › 智能体）：接在 EDITH 自己的后面
pub fn extra_prompt() -> String {
    read_json(&dir().join("config.json"))
        .and_then(|config| config.get("systemPrompt").and_then(Value::as_str).map(str::trim).map(str::to_string))
        .unwrap_or_default()
}

/// 遇到就停下来交给用户的几类（config.json 的 `userStopsOff` 记着不用停的，Friday 的 设置 › 智能体「这些事停下来交给我」）：键、写进提示词的话、设置里显示的
const USER_STOPS: [(&str, &str, &str); 7] = [
    ("money", "要花钱（付费、充值）", "花钱（付费、充值）"),
    ("account", "要注册或登录账号", "注册、登录账号"),
    ("secret", "要用户提供密钥", "要你提供密钥"),
    ("authorization", "这段对话里还没给过的授权", "这段对话里还没给过的授权"),
    ("decision", "必须由用户拍板的取舍", "要你拍板的取舍"),
    ("handsOn", "只有用户亲手才能验证的（真实的键盘和输入法、拖动窗口、肉眼看效果）", "只有你亲手才能验证的"),
    ("system", "往系统目录装软件、写文件或改系统设置", "往系统目录装软件、改系统设置"),
];

/// 这一类要不要停下来交给用户（没设过的都要）
pub fn stops(key: &str) -> bool {
    !stops_off().iter().any(|off| off == key)
}

fn stops_off() -> Vec<String> {
    let config = read_json(&dir().join("config.json")).unwrap_or_default();
    config["userStopsOff"].as_array().into_iter().flatten().filter_map(|key| key.as_str().map(str::to_string)).collect()
}

/// 设置里那几行：键、显示的、现在停不停
pub fn stop_list() -> Vec<(&'static str, &'static str, bool)> {
    USER_STOPS.iter().map(|(key, _, title)| (*key, *title, stops(key))).collect()
}

/// 要停下来的几类（用「、」连起来写进交付检查、验收提示）；不用停的几类说明一句（没有是空的）
pub fn stop_words() -> (String, String) {
    let off = stops_off();
    let (no, yes): (Vec<_>, Vec<_>) = USER_STOPS.iter().partition(|(key, ..)| off.iter().any(|one| one == key));
    let join = |items: Vec<&(&str, &str, &str)>| items.iter().map(|(_, words, _)| *words).collect::<Vec<_>>().join("、");
    let note = match no.is_empty() {
        true => String::new(),
        false => friday_core::prompts::text("stops.off-note", &[("items".to_string(), join(no))].into_iter().collect(), None),
    };
    (join(yes), note)
}

/// 密钥库：`~/.edith/secrets.json`（{名字: 值}，只有自己能读）。config.json 的 engines 按名字引用（apiKeySecret），值不出这台
pub fn secrets_path() -> PathBuf {
    dir().join("secrets.json")
}

/// 一个密钥的值：密钥库里的，没有看同名的环境变量
pub fn secret(name: &str) -> Option<String> {
    read_json(&secrets_path())
        .and_then(|all| all.get(name).and_then(Value::as_str).map(str::to_string))
        .or_else(|| std::env::var(name).ok())
        .filter(|value| !value.is_empty())
}

impl Model {
    /// 默认的模型（见 load_engine）
    pub fn load() -> Result<Model, String> {
        Model::load_engine(None)
    }

    /// 用哪个模型：engine 是 config.json 的 `engines` 里的 id（格式同 Friday 的 EngineConfig：id、baseURL、model、apiKeySecret、
    /// supportsVision、thinking、extraBody……，密钥按名字在 secrets.json 里）；没给时用 `defaultEngine`，再没有（或设了环境变量
    /// EDITH_MODEL）用顶层的 baseURL / apiKey / model，环境变量 EDITH_BASE_URL / EDITH_API_KEY / EDITH_MODEL 盖掉同名的
    pub fn load_engine(engine: Option<&str>) -> Result<Model, String> {
        let path = dir().join("config.json");
        if let Some(broken) = broken(&path) {
            return Err(broken);
        }
        let config = read_json(&path).unwrap_or_else(|| json!({}));
        let overridden = std::env::var("EDITH_MODEL").is_ok_and(|value| !value.is_empty());
        let default = config.get("defaultEngine").and_then(Value::as_str).filter(|_| !overridden);
        let engines = config.get("engines").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        // 关掉的就当没有
        let find = |id: &str| engines.iter().find(|entry| entry["id"] == id && entry["disabled"] != true);
        // 选的删了、关了就用默认的，默认的也没了用顶层的，再没有就列表里头一个：同模型菜单上显示的（desk::models、客户端）
        let top = overridden || config.get("model").and_then(Value::as_str).is_some_and(|model| !model.is_empty());
        let wanted = [engine, default].into_iter().flatten().find(|id| find(id).is_some() || top && *id == crate::desk::TOP);
        let usable = |entry: &&Value| {
            let base = entry["baseURL"].as_str().unwrap_or("");
            entry["disabled"] != true && (base.starts_with("http") || crate::capabilities::serves_model(base))
        };
        if let Some(entry) = wanted.map_or_else(|| engines.iter().filter(|_| !top).find(usable), find) {
            return Model::from_engine(&config, entry.clone());
        }
        let text = |key: &str, variable: &str| {
            std::env::var(variable)
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| config.get(key).and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default()
        };
        let base_url = text("baseURL", "EDITH_BASE_URL").trim_end_matches('/').to_string();
        let model = text("model", "EDITH_MODEL");
        if base_url.is_empty() || model.is_empty() {
            return Err(format!(
                "还不知道用哪个模型：在 {} 里写 {{\"baseURL\": \"https://…/v1\", \"apiKey\": \"…\", \"model\": \"…\"}}，\
                 或设环境变量 EDITH_BASE_URL、EDITH_API_KEY、EDITH_MODEL",
                path.display()
            ));
        }
        let thinking = config
            .get("thinking")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| friday_core::engines::inferred_thinking(&base_url, false).to_string());
        let (supports_vision, vision_settled) = top_vision(&config, &base_url, &model);
        Ok(Model {
            api_key: text("apiKey", "EDITH_API_KEY"),
            thinking,
            enable_thinking: config.get("enableThinking").and_then(Value::as_bool).unwrap_or(false),
            temperature: config.get("temperature").and_then(Value::as_f64).unwrap_or(0.7),
            supports_vision,
            vision_settled,
            extra_body: config
                .get("extraBody")
                .map(|extra| if extra.is_string() { extra.as_str().unwrap().to_string() } else { extra.to_string() })
                .unwrap_or_default(),
            context_tokens: config["contextTokens"].as_i64().unwrap_or(0),
            max_concurrency: config["maxConcurrency"].as_i64(),
            base_url,
            id: crate::desk::TOP.to_string(),
            title: model.clone(),
            model,
            secret_name: String::new(),
            stands_for: None,
        })
    }

    fn from_engine(config: &Value, entry: Value) -> Result<Model, String> {
        let engine = friday_core::engines::normalize(vec![entry]).pop().ok_or("config.json 的 engines 里有一项读不了")?;
        let secret_name = engine.api_key_secret.trim().to_string();
        let api_key = if secret_name.is_empty() || secret_name.eq_ignore_ascii_case("none") {
            String::new()
        } else {
            match secret(&secret_name) {
                Some(key) => key,
                None => broken(&secrets_path()).map_or(Ok(String::new()), Err)?,
            }
        };
        Ok(Model {
            title: if engine.title.is_empty() { engine.model.clone() } else { engine.title.clone() },
            id: engine.id.clone(),
            base_url: engine.base_url.trim_end_matches('/').to_string(),
            api_key,
            thinking: engine
                .thinking
                .clone()
                .unwrap_or_else(|| friday_core::engines::inferred_thinking(&engine.base_url, engine.sends_enable_thinking).to_string()),
            enable_thinking: config.get("enableThinking").and_then(Value::as_bool).unwrap_or(false),
            temperature: config.get("temperature").and_then(Value::as_f64).unwrap_or(0.7),
            supports_vision: engine.supports_vision,
            vision_settled: engine.vision_settled(),
            extra_body: engine.extra_body.clone(),
            context_tokens: engine.extra.get("contextTokens").and_then(Value::as_i64).unwrap_or(0),
            max_concurrency: engine.max_concurrency,
            model: engine.model,
            secret_name,
            stands_for: None,
        })
    }

    /// 记「不接受的参数」、上下文上限用的键
    pub fn engine_id(&self) -> String {
        engine_id(&self.base_url, &self.model)
    }
}

pub fn engine_id(base_url: &str, model: &str) -> String {
    format!("edith|{base_url}|{model}")
}

/// 2026-11-26 顶层那个模型能不能看图：和 engines 里的一样按 friday-core 的规则（同 Friday 的 EngineConfig::applyingVisionDefault）——
/// 确认过（visionChecked 是「接口地址|模型名」）或手动设过（「manual|接口地址|模型名」）的照 supportsVision，没定的在线模型先当能看，
/// 第一次带图发出去时确认（接口拒收、核对出看不了就记看不了，见 remember_vision）；本地大模型（power://）按 supportsVision。
/// 返回（能不能看，定了没有）
fn top_vision(config: &Value, base_url: &str, model: &str) -> (bool, bool) {
    let entry = json!({
        "baseURL": base_url,
        "model": model,
        "supportsVision": config.get("supportsVision").and_then(Value::as_bool).unwrap_or(false),
        "visionChecked": config.get("visionChecked").and_then(Value::as_str).unwrap_or(""),
    });
    friday_core::engines::normalize(vec![entry]).pop().map_or((false, false), |engine| (engine.supports_vision, engine.vision_settled()))
}

/// 2026-11-26 确认了这个模型能不能看图：接口说不收图（chat_request::refused 的 `vision: false`）、后台核对读没读出图里的数字
/// （vision.rs），在 config.json 里记下（同 Friday 的 VisionProbes：supportsVision、visionChecked「接口地址|模型名」，之后读进来就定了）。
/// engines 里接口地址、模型名对得上的都记；顶层那个（环境变量盖掉的按盖掉后的）对得上也记。返回记了几处
pub fn remember_vision(base_url: &str, model: &str, sees: bool) -> Result<usize, String> {
    let path = dir().join("config.json");
    let mut config = read_json(&path).unwrap_or_else(|| json!({}));
    if !config.is_object() {
        config = json!({});
    }
    let text = |key: &str, variable: &str| {
        std::env::var(variable)
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| config.get(key).and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default()
    };
    let top = (text("baseURL", "EDITH_BASE_URL").trim_end_matches('/').to_string(), text("model", "EDITH_MODEL"));
    let marked = mark_vision(&mut config, base_url, model, &top, sees);
    if marked > 0 {
        // 里面可能有密钥（顶层的 apiKey）：换名后照原来的权限（edith-friday 写的是只有自己能读）
        let permissions = std::fs::metadata(&path).ok().map(|meta| meta.permissions());
        write_json(&path, &config)?;
        match permissions {
            Some(permissions) => {
                let _ = std::fs::set_permissions(&path, permissions);
            }
            #[cfg(unix)]
            None => {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            #[cfg(not(unix))]
            None => {}
        }
    }
    Ok(marked)
}

/// remember_vision 改 config.json 的那部分：top 是顶层那个模型的（接口地址、模型名），环境变量盖掉的按盖掉后的
fn mark_vision(config: &mut Value, base_url: &str, model: &str, top: &(String, String), sees: bool) -> usize {
    let mut marked = 0;
    for entry in config.get_mut("engines").and_then(Value::as_array_mut).into_iter().flatten() {
        let raw = entry.get("baseURL").and_then(Value::as_str).unwrap_or("").to_string();
        if raw.trim_end_matches('/') != base_url || entry.get("model").and_then(Value::as_str) != Some(model) {
            continue;
        }
        entry["supportsVision"] = json!(sees);
        entry["visionChecked"] = json!(format!("{raw}|{model}"));
        marked += 1;
    }
    if top.0 == base_url && top.1 == model {
        config["supportsVision"] = json!(sees);
        config["visionChecked"] = json!(format!("{base_url}|{model}"));
        marked += 1;
    }
    marked
}

/// 单元测试在一个进程里，EDITH_HOME 是整个进程的：要用自己的家目录的排队（panic 了的不挡后面的）
#[cfg(test)]
pub fn own_home() -> std::sync::MutexGuard<'static, ()> {
    static HOME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    HOME.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Windows 上一个目录有带、不带 \\?\ 两种写法：登记和锁按一种算，不然 edith-friday 找不到这个大脑，在同一个目录再起一个
    #[test]
    fn one_directory_is_one_brain() {
        let key = |path: &str| super::workspace_key(Path::new(path));
        assert_eq!(super::workspace_name(Path::new(r"\\?\D:\小店")), r"D:\小店");
        assert_eq!(key(r"\\?\D:\小店"), key(r"D:\小店"));
        assert_ne!(key(r"D:\小店"), key(r"D:\店"));
        assert_eq!(super::workspace_name(Path::new(r"\\?\UNC\主机\共享")), r"\\?\UNC\主机\共享");
    }

    /// 2026-11-26 没定的在线模型先当能看，接口拒收、核对出看不了后记成看不了（engines 里对得上的、顶层那个），之后读进来就是看不了
    #[test]
    fn vision_defaults_and_refusals() {
        use serde_json::json;
        let top = |config: &serde_json::Value| super::top_vision(config, "https://x/v1", "m");
        assert_eq!(top(&json!({})), (true, false));
        assert_eq!(top(&json!({ "supportsVision": false })), (true, false), "没确认过的 false 不算定了");
        assert_eq!(top(&json!({ "supportsVision": false, "visionChecked": "manual|https://x/v1|m" })), (false, true));
        assert_eq!(top(&json!({ "supportsVision": true, "visionChecked": "https://x/v1|m" })), (true, true));
        assert_eq!(top(&json!({ "supportsVision": false, "visionChecked": "https://x/v1|old" })), (true, false), "换了模型名的重新当没定");
        assert!(!super::top_vision(&json!({}), "power://llm", "q").0, "本地大模型按 supportsVision");

        let mut config = json!({ "baseURL": "https://other/v1", "model": "m", "engines": [
            { "id": "a", "baseURL": "https://x/v1/", "model": "m" },
            { "id": "b", "baseURL": "https://x/v1", "model": "n", "supportsVision": true },
        ] });
        assert_eq!(super::mark_vision(&mut config, "https://x/v1", "m", &("https://other/v1".into(), "m".into()), false), 1);
        assert_eq!(config["engines"][0]["supportsVision"], json!(false));
        assert_eq!(config["engines"][0]["visionChecked"], json!("https://x/v1/|m"));
        assert_eq!(config["engines"][1]["supportsVision"], json!(true));
        assert!(config.get("visionChecked").is_none());
        let engine = friday_core::engines::normalize(vec![config["engines"][0].clone()]).pop().unwrap();
        assert!(!engine.supports_vision && engine.vision_settled());
        // 顶层那个（环境变量盖掉的按盖掉后的）
        assert_eq!(
            super::mark_vision(&mut config, "http://127.0.0.1:9/v1", "fake", &("http://127.0.0.1:9/v1".into(), "fake".into()), false),
            1
        );
        assert_eq!(super::top_vision(&config, "http://127.0.0.1:9/v1", "fake"), (false, true));
        // 核对出能看的记能看、定了
        assert_eq!(super::mark_vision(&mut config, "https://x/v1", "n", &("https://other/v1".into(), "m".into()), true), 1);
        let engine = friday_core::engines::normalize(vec![config["engines"][1].clone()]).pop().unwrap();
        assert!(engine.supports_vision && engine.vision_settled());
    }

    #[test]
    fn stops_follow_the_settings() {
        let _home = super::own_home();
        // 换到临时的家：不碰用户自己的 ~/.edith
        let home = std::env::temp_dir().join(format!("edith-stops-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        let path = home.join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let (all, note) = super::stop_words();
        assert!(all.starts_with("要花钱") && all.contains("、要用户提供密钥、") && note.is_empty() && super::stops("system"));
        std::fs::write(&path, r#"{ "userStopsOff": ["account", "system"] }"#).unwrap();
        let (left, note) = super::stop_words();
        assert!(!left.contains("登录账号") && !super::stops("system") && super::stops("money"));
        assert!(note.contains("：要注册或登录账号、往系统目录装软件、写文件或改系统设置——"), "{note}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn project_keys_do_not_collide() {
        let a = super::project_key(Path::new("/Users/x/项目一"));
        let b = super::project_key(Path::new("/Users/x/项目二"));
        assert!(a.starts_with("Users-x-项目一-") && a != b, "{a} {b}");
        assert_ne!(super::project_key(Path::new("/a/b-c")), super::project_key(Path::new("/a/b/c")));
        assert_eq!(super::project_key(Path::new("/a/b")), super::project_key(Path::new("/a/b")));
        let long = super::project_key(Path::new(&format!("/{}", "长".repeat(200))));
        assert!(long.chars().count() <= 60 + 9, "{long}");
    }
}
