//! 端到端测试共用：假模型、单独的目录、跑 edith
#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

/// 一张真的图（1×1）：坏图大脑不发给模型
#[allow(dead_code)]
pub const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde\x00\x00\x00\x0c\x49\x44\x41\x54\x78\x9c\x63\xf8\xcf\xc0\x00\x00\x03\x01\x01\x00\xc9\xfe\x92\xef\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

pub fn python() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

pub fn fake(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fake").join(name)
}

/// 起假模型，读它挑的端口；测试结束时结束它，和用着它的大脑（自己起的脱离了测试进程，手上还有活的会一直等模型回来）
pub struct FakeModel {
    child: Child,
    pub port: u16,
    /// 用着它的大脑的 EDITH_HOME
    home: Option<PathBuf>,
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        self.cut();
        for entry in self.home.iter().flat_map(|home| registry(home)) {
            kill(&entry["pid"]);
        }
    }
}

/// log 放在 EDITH_HOME 里
pub fn fake_model(log: &Path) -> FakeModel {
    let mut model = fake_server("model.py", &["0", &log.to_string_lossy()]);
    model.home = log.parent().map(Path::to_path_buf);
    model
}

/// 拷一份马上要跑的程序。不自己写：写着的那一刻别的测试正好起了个进程，那个进程也拿着它，Linux 上就说「正被占用」跑不了
pub fn copy_program(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    let (from, to) = (from.as_ref(), to.as_ref());
    if cfg!(unix) {
        assert!(Command::new("cp").args([from, to]).status().unwrap().success());
    } else {
        std::fs::copy(from, to).unwrap();
    }
}

/// 在跑的大脑的登记
pub fn registry(home: &Path) -> Vec<serde_json::Value> {
    std::fs::read_dir(home.join("instances"))
        .into_iter()
        .flatten()
        .flatten()
        // 登记先写临时文件再改名：只认 .json
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
        .filter_map(|entry| serde_json::from_str(&std::fs::read_to_string(entry.path()).ok()?).ok())
        .collect()
}

/// 登记的这个大脑还在（没了的、号给了别的程序的不算）
pub fn alive(pid: &serde_json::Value) -> bool {
    let pid = pid.to_string();
    if cfg!(windows) {
        let filter = format!("PID eq {pid}");
        let said = Command::new("tasklist").args(["/NH", "/FI", "IMAGENAME eq edith.exe", "/FI", &filter]).output().unwrap();
        return String::from_utf8_lossy(&said.stdout).contains(&pid);
    }
    let said = Command::new("ps").args(["-o", "comm=", "-p", &pid]).output().unwrap();
    Path::new(String::from_utf8_lossy(&said.stdout).trim()).ends_with("edith")
}

/// 直接杀掉它，不给它收尾；本来就没了的回 false
pub fn kill(pid: &serde_json::Value) -> bool {
    let id = pid.to_string();
    let (program, how) = if cfg!(windows) { ("taskkill", ["/F", "/PID", &id]) } else { ("kill", ["-s", "KILL", &id]) };
    alive(pid) && Command::new(program).args(how).output().unwrap().status.success()
}

impl FakeModel {
    /// 断网：它没了，端口也没人听
    pub fn cut(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// 又通了：还在那个端口上
    pub fn back(&mut self, log: &Path) {
        let mut again = fake_server("model.py", &[&self.port.to_string(), &log.to_string_lossy()]);
        std::mem::swap(&mut self.child, &mut again.child);
    }
}

/// 起一个自己挑端口、打出来的假服务
pub fn fake_server(script: &str, arguments: &[&str]) -> FakeModel {
    let mut child = Command::new(python())
        .arg("-u")
        .arg(fake(script))
        .args(arguments)
        .stdout(Stdio::piped())
        .spawn()
        .expect("起不了假模型（要 python3）");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    FakeModel { port: line.trim().parse().expect("假模型没打出端口"), child, home: None }
}

/// 以前跑的留下的同名目录（一小时以前的）收掉：每跑一遍都留一批，攒几个星期就是十几 GB
fn sweep(prefix: &str) {
    for entry in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name.strip_prefix(prefix).is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()));
        let age = entry.metadata().and_then(|meta| meta.modified()).ok().and_then(|at| at.elapsed().ok());
        if ours && age.is_some_and(|age| age.as_secs() > 3600) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// 一次测试的目录：work（工作目录）、home（EDITH_HOME）
pub fn scratch(name: &str) -> (PathBuf, PathBuf) {
    sweep(&format!("edith-smoke-{name}-"));
    let root = std::env::temp_dir().join(format!("edith-smoke-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (work, home) = (root.join("work"), root.join("home"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    (work, home)
}

/// edith 命令（指向假模型、单独的 EDITH_HOME）
pub fn command(home: &Path, port: u16, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_edith"));
    command
        .args(args)
        .current_dir(cwd)
        .env("EDITH_HOME", home)
        .env("EDITH_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
        .env("EDITH_MODEL", "fake")
        .env("EDITH_API_KEY", "none")
        .env("NO_PROXY", "127.0.0.1,localhost")
        // 测试默认不问（审批另有测试：env_remove 掉它）
        .env("EDITH_PERMISSION_MODE", "auto")
        .stdin(Stdio::null());
    command
}

pub fn edith(home: &Path, port: u16, cwd: &Path, args: &[&str]) -> Output {
    command(home, port, cwd, args).output().unwrap()
}

/// 这个工作目录的数据在 EDITH_HOME 下的哪（同 home::project_key：可读的名字 + 路径哈希前 8 位）
pub fn project_dir(home: &Path, workspace: &Path) -> PathBuf {
    use sha2::Digest;
    let path = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf()).to_string_lossy().into_owned();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path).to_string();
    let readable: Vec<char> = path.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    let readable: String = readable[readable.len().saturating_sub(60)..].iter().collect();
    let hash: String = sha2::Sha256::digest(path.as_bytes()).iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    home.join("projects").join(format!("{}-{hash}", readable.trim_matches('-')))
}

/// 读一个会话文件（只追加的 .jsonl，同 sessions.rs 放一遍）：{id, cwd, owner?（不是空才有）, title, history}
pub fn read_session(path: &Path) -> serde_json::Value {
    use serde_json::{Value, json};
    let mut session = json!({ "history": [] });
    for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        match entry["type"].as_str() {
            Some("meta") => {
                session["id"] = entry["id"].clone();
                if let Some(cwd) = entry["cwd"].as_str() {
                    session["cwd"] = json!(cwd);
                }
                match entry["owner"].as_str() {
                    Some(owner) if !owner.is_empty() => session["owner"] = json!(owner),
                    Some(_) => {
                        session.as_object_mut().unwrap().remove("owner");
                    }
                    None => {}
                }
            }
            Some("message") => session["history"].as_array_mut().unwrap().push(entry["message"].clone()),
            Some("reset") => session["history"] = json!([]),
            Some("title") => session["title"] = entry["title"].clone(),
            _ => {}
        }
    }
    session
}

/// 这个工作目录的全部会话
pub fn read_sessions(home: &Path, workspace: &Path) -> Vec<serde_json::Value> {
    std::fs::read_dir(project_dir(home, workspace).join("sessions"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| read_session(&entry.path()))
        .collect()
}

/// 这个工作目录有几个会话文件
pub fn session_files(home: &Path, workspace: &Path) -> usize {
    std::fs::read_dir(project_dir(home, workspace).join("sessions")).map(|entries| entries.count()).unwrap_or(0)
}

pub fn text(output: &Output) -> String {
    format!("{}\n--- stderr ---\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}
