//! edith attach --stdio：给界面用的一头——标准输入 / 输出接到这个目录的大脑上，原样转发能力协议（docs/CAPABILITY-PROTOCOL.md）。
//! 本机起一个子进程、远程 `ssh 主机 edith attach --stdio 目录`，说的话一样：令牌在这里报，不出这台机器。
//! 大脑没在跑就起一个（同 edith-friday 网关起的：run --idle --linger，脱离这个进程），所以界面关了、SSH 断了照常干活，
//! Friday 和别的界面连的也是同一个。

use std::io::{Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::{home, instance};

/// 没人连着、没在干活这么久，起的大脑就自己退（同网关的默认）
const LINGER_SECONDS: u64 = 1800;

pub fn run(linger: Option<u64>) -> Result<(), String> {
    let linger = linger.unwrap_or(LINGER_SECONDS);
    let deadline = Instant::now() + Duration::from_secs(15);
    // 大脑一接上就先开口。还没开口就断的是正在退出：等它走了再找一个（这头还什么都没送过去）
    let stream = loop {
        let stream = instance::connect(&find_or_start(linger)?);
        match stream {
            Ok(stream) if matches!(stream.peek(&mut [0]), Ok(1..)) => break stream,
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Ok(_) => return Err("这个目录的大脑正在退出，过一会儿再来".into()),
            Err(error) => return Err(error),
        }
    };
    let reading = stream.try_clone().map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        let _ = pump(std::io::stdin().lock(), &stream);
        // 界面那头关了：断开大脑，下面的读随之结束
        let _ = stream.shutdown(Shutdown::Both);
    });
    let _ = pump(reading, std::io::stdout().lock());
    Ok(())
}

/// 读到多少转多少，马上送出去
fn pump(mut from: impl Read, mut to: impl Write) -> std::io::Result<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&buffer[..read])?;
        to.flush()?;
    }
}

fn running() -> Option<Value> {
    instance::running_in(&home::workspace()).into_iter().next()
}

fn find_or_start(linger: u64) -> Result<Value, String> {
    if let Some(entry) = running() {
        return Ok(entry);
    }
    // 几个界面同时打开时只起一个：排队拿锁，拿到了再看一眼（进程没了锁自己放开）
    let lock = instance::start_lock()?;
    lock.lock().map_err(|error| format!("拿不到起大脑的锁：{error}"))?;
    if let Some(entry) = running() {
        return Ok(entry);
    }
    let workspace = home::workspace();
    let logs = home::dir().join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let log = logs.join(format!("brain-{}.log", std::process::id()));
    let mut child = spawn(&workspace, linger, &log)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(entry) = running() {
            return Ok(entry);
        }
        if let Ok(Some(status)) = child.try_wait() {
            let said = std::fs::read_to_string(&log).unwrap_or_default();
            let reason = said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("").trim_start_matches("edith：");
            // 它自己说清了的（「edith：」开头）就这一句，别的才要去翻日志
            if said.lines().rev().find(|line| !line.trim().is_empty()).is_some_and(|line| line.starts_with("edith：")) {
                return Err(format!("大脑起不来：{reason}"));
            }
            return Err(format!("{} 里的大脑起来就退了（{status}）：{reason}（日志在 {}）", workspace.display(), log.display()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("{} 里的大脑 30 秒内没起来（日志在 {}）", workspace.display(), log.display()))
}

/// Windows 上子进程会把能继承的句柄全拿走：大脑拿着这个进程的标准输入 / 输出，这头断了界面（SSH）也看不到结束，一直等到大脑退
#[cfg(windows)]
fn keep_own_pipes() {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for handle in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// macOS 的分配器用完大块自己攥着不还（发过几十张图以后攥着四五百兆），设成 0 就还；别的系统不认，没有影响
pub const NO_HOARD: &str = "MallocLargeCache";

/// 起一个大脑进程，脱离这个进程（和这次 SSH）
fn spawn(workspace: &Path, linger: u64, log: &Path) -> Result<Child, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let output = std::fs::File::create(log).map_err(|error| format!("写不了 {}：{error}", log.display()))?;
    let mut command = Command::new(program);
    // 它自己找会找到外面的仓库去的（main.rs：子目录自己名下有会话）：明说就是这个目录
    let exact = home::find_workspace(workspace) != workspace;
    command
        .arg("run")
        .args(exact.then_some("."))
        .args(["--idle", "--linger", &linger.to_string()])
        .current_dir(workspace)
        .env(NO_HOARD, "0")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|error| error.to_string())?)
        .stderr(output);
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        keep_own_pipes();
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // 作业不许脱离（有的 SSH 服务这样）：退回不脱离
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = command.spawn() {
            return Ok(child);
        }
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().map_err(|error| format!("起不了大脑：{error}"))
}
