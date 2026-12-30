//! 在跑的大脑实例（按目录工作：`edith .`；目录不加锁——要并行又互不干扰就用 git worktree 各开一个目录）：
//! - 本机接入：127.0.0.1 上随机端口，连上来先报令牌（`auth`），令牌定了是谁、能做什么（permissions.rs）：
//!   登记里的主令牌给本用户自己开的程序（终端 `edith attach`、桌面端……），配置里的能力各有专用令牌；
//!   之后讲能力协议，一条连接就是一个能力（capabilities::accept）；
//! - 登记：`~/.edith/instances/<目录的键>-<进程号>.json`：哪个目录、哪个进程、接入地址和令牌、接着哪些能力、
//!   能力对外开的入口（WebSocket 地址等）。只有本用户能读；进程没了的登记在列出时清掉。

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::{capabilities, home};

/// 接入地址和令牌（serve 之后才有）
static SERVING: Mutex<Option<(String, String)>> = Mutex::new(None);

/// 门：关了没有、正在进来（还没握完手，不算连着）的有几个
static DOOR: Mutex<(bool, usize)> = Mutex::new((false, 0));

/// 没人连着、要走了：把门关上，之后来的不开口就断（bridge.rs 会再起一个）。正好有人在进来、刚进来的就不走，回 false
pub fn close_if_alone() -> bool {
    {
        let mut door = DOOR.lock().unwrap();
        if door.1 > 0 {
            return false;
        }
        door.0 = true;
    }
    let alone = capabilities::visitors() == 0;
    DOOR.lock().unwrap().0 = alone;
    alone
}

/// 这个大脑的 id：工作目录的键（同一个目录重启后不变，能力拿它认出是同一个大脑）
pub fn brain_id() -> String {
    home::workspace_key(&home::workspace())
}

fn registry_dir() -> PathBuf {
    home::dir().join("instances")
}

fn registry_path() -> PathBuf {
    registry_dir().join(format!("{}-{}.json", brain_id(), std::process::id()))
}

/// 大脑套接字的地址和令牌（开了之后才有）：起能力的程序时交给它（EDITH_ACCESS / EDITH_ACCESS_TOKEN）
pub fn access() -> Option<(String, String)> {
    SERVING.lock().unwrap().clone()
}

/// 开本机接入、写登记
pub fn serve() -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| format!("开不了本机接入：{error}"))?;
    let address = listener.local_addr().map_err(|error| error.to_string())?.to_string();
    let token = uuid::Uuid::new_v4().simple().to_string();
    *SERVING.lock().unwrap() = Some((address, token.clone()));
    refresh();
    // 登记被别人清掉（旧版本的大脑一次没连上就清）：还在跑就补回去，不然谁也找不到这个大脑
    std::thread::spawn(|| {
        while access().is_some() {
            if !registry_path().exists() {
                refresh();
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let token = token.clone();
            std::thread::spawn(move || accept(stream, &token));
        }
    });
    Ok(())
}

/// 连进来的一条：第一行要是 auth（令牌认得出），之后交给 capabilities::accept 握手
fn accept(stream: TcpStream, token: &str) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(reading) = stream.try_clone() else { return };
    let mut reader = BufReader::new(reading);
    let mut line = String::new();
    let authority = (reader.read_line(&mut line).is_ok())
        .then(|| serde_json::from_str::<Value>(&line).ok())
        .flatten()
        .filter(|message| message["method"] == "auth")
        .and_then(|message| {
            let params = &message["params"];
            crate::permissions::identify(params["token"].as_str().unwrap_or(""), token, params["as"].as_str())
        });
    let Some(authority) = authority else {
        let refusal =
            crate::protocol::error(&Value::Null, crate::protocol::INVALID_REQUEST, "先发 auth（令牌在 ~/.edith/instances/ 的登记里）");
        let _ = writeln!(&stream, "{refusal}");
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    // 在读的那个副本上取消：Windows 上超时是各副本自己的，只在 stream 上取消的话，对方安静 10 秒就被当成断了
    let _ = reader.get_ref().set_read_timeout(None);
    let _ = stream.set_read_timeout(None);
    {
        let mut door = DOOR.lock().unwrap();
        if door.0 {
            return;
        }
        door.1 += 1;
    }
    let result = capabilities::accept(Box::new(reader), Box::new(SocketWriter(stream)), authority);
    DOOR.lock().unwrap().1 -= 1;
    if let Err(error) = result {
        eprintln!("\x1b[33m连进来的没握上手：{error}\x1b[0m");
    }
}

/// 写的一头：丢掉时把整条连接关掉（读的那头随之读到结束）
pub struct SocketWriter(pub TcpStream);

impl Write for SocketWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for SocketWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// 一次只有一个在写登记：临时文件是同一个名字，两个一起写，换上去的可能是刚清空的——别人看着像没有大脑，会再起一个
static WRITING: Mutex<()> = Mutex::new(());

/// 重写登记（能力接上、断开时调）
pub fn refresh() {
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((address, token)) = SERVING.lock().unwrap().clone() else { return };
    let entry = json!({
        "id": brain_id(),
        "workspace": home::workspace_name(&home::workspace()),
        "pid": std::process::id(),
        "version": home::VERSION,
        "address": address,
        "token": token,
        "started": started(),
        "capabilities": capabilities::names(),
        "endpoints": capabilities::endpoints(),
    });
    if home::gone().is_err() {
        return;
    }
    let dir = registry_dir();
    let _ = std::fs::create_dir_all(&dir);
    restrict(&dir, 0o700);
    let path = registry_path();
    if home::write_json(&path, &entry).is_ok() {
        restrict(&path, 0o600);
    }
}

fn started() -> String {
    static STARTED: OnceLock<String> = OnceLock::new();
    STARTED.get_or_init(|| chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)).clone()
}

#[cfg(unix)]
fn restrict(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_: &std::path::Path, _: u32) {}

/// 退出前：删登记
pub fn release() {
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    DOOR.lock().unwrap().0 = true;
    if SERVING.lock().unwrap().take().is_some() {
        let _ = std::fs::remove_file(registry_path());
    }
}

/// 起这个目录的大脑时拿的锁（bridge.rs）：几个界面同时打开也只起一个
pub fn start_lock() -> Result<std::fs::File, String> {
    lock_file("lock")
}

/// 界面、网关起的大脑（--idle）登记之前拿的锁：已经有一个的就不开了。起它的那头在它登记之前就断了的话，
/// 上面那把锁跟着放开，紧跟着来的又会起一个——两个窗口接到两个大脑上，谁也看不到谁在做什么。拿着它直到登记好
pub fn only_one() -> Result<std::fs::File, String> {
    let lock = lock_file("only")?;
    lock.lock().map_err(|error| format!("拿不到起大脑的锁：{error}"))?;
    match running_in(&home::workspace()).first() {
        Some(entry) => Err(format!("这个目录已经有一个大脑在跑了（进程 {}）", entry["pid"])),
        None => Ok(lock),
    }
}

fn lock_file(kind: &str) -> Result<std::fs::File, String> {
    let dir = registry_dir();
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    restrict(&dir, 0o700);
    let path = dir.join(format!("{}.{kind}", brain_id()));
    std::fs::File::create(&path).map_err(|error| format!("开不了 {}：{error}", path.display()))
}

/// 登记的那个还活着（接入地址连得上）
fn alive(entry: &Value) -> bool {
    let Some(address) = entry["address"].as_str().and_then(|address| address.parse().ok()) else { return false };
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

/// 登记的那个进程没了
#[cfg(unix)]
fn gone(entry: &Value) -> bool {
    let Some(pid) = entry["pid"].as_i64().filter(|pid| *pid > 0) else { return true };
    unsafe { libc::kill(pid as i32, 0) != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

/// 登记的那个进程没了：再连一次还连不上
#[cfg(not(unix))]
fn gone(entry: &Value) -> bool {
    !alive(entry)
}

/// 在 workspace 这个目录跑着的大脑（新起的在前）
pub fn running_in(workspace: &std::path::Path) -> Vec<Value> {
    let wanted = home::workspace_name(workspace);
    let mut found: Vec<Value> = list().into_iter().filter(|entry| entry["workspace"].as_str() == Some(wanted.as_str())).collect();
    found.sort_by(|a, b| b["started"].as_str().cmp(&a["started"].as_str()));
    found
}

/// 这台机器上在跑的大脑（顺便清掉进程已经没了的登记）。旧版在 Windows 上登记的目录带 \\?\，这里一律去掉
pub fn list() -> Vec<Value> {
    let mut running = Vec::new();
    for entry in std::fs::read_dir(registry_dir()).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        // 一时读不到、忙得没连上的不删：删了活着的，补回来之前别人会在同一个目录再起一个大脑
        // macOS 上正好在换上新的那份时，偶尔说没有这个文件（约十万次一次），再读就有了
        match home::read_json(&path).or_else(|| home::read_json(&path)) {
            Some(mut value) if alive(&value) => {
                value["workspace"] = json!(home::workspace_name(value["workspace"].as_str().unwrap_or("").as_ref()));
                running.push(value);
            }
            Some(value) if gone(&value) => {
                let _ = std::fs::remove_file(&path);
            }
            _ => {}
        }
    }
    running.sort_by(|a, b| a["workspace"].as_str().cmp(&b["workspace"].as_str()));
    running
}

/// 连到一个在跑的大脑的本机接入（报好令牌）
pub fn connect(entry: &Value) -> Result<TcpStream, String> {
    let address = entry["address"].as_str().ok_or("登记里没有接入地址")?;
    let mut stream = TcpStream::connect(address).map_err(|error| format!("连不上 {address}：{error}"))?;
    let _ = stream.set_nodelay(true);
    let auth = json!({ "jsonrpc": "2.0", "method": "auth", "params": { "token": entry["token"] } });
    stream.write_all(format!("{auth}\n").as_bytes()).map_err(|error| error.to_string())?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_is_whole_while_several_connect() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-instance-{}", std::process::id()));
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        *SERVING.lock().unwrap() = Some(("127.0.0.1:9".into(), "t".into()));
        refresh();
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4).map(|_| scope.spawn(|| (0..100).for_each(|_| refresh()))).collect();
            while writers.iter().any(|writer| !writer.is_finished()) {
                // Windows 上正在换名时可能读不到，读到了就得是整份；macOS 上偶尔要再读一次
                let read = || std::fs::read_to_string(registry_path());
                let text = read().or_else(|_| read());
                assert!(cfg!(windows) || text.is_ok(), "{text:?}");
                let whole = |text: &String| serde_json::from_str::<Value>(text).is_ok();
                assert!(text.as_ref().map_or(true, whole), "只写了一半：{text:?}");
            }
        });
        release();
        assert!(!registry_path().exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
