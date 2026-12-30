//! edith attach --stdio：给界面用的一头——标准输入 / 输出接到这个目录的大脑上，原样转发能力协议（docs/CAPABILITY-PROTOCOL.md）。
//! 本机起一个子进程、远程 `ssh 主机 edith attach --stdio 目录`，说的话一样：令牌在这里报，不出这台机器。
//! 大脑没在跑就起一个（同 edith-friday 网关起的：run --idle --linger，脱离这个进程），所以界面关了、SSH 断了照常干活，
//! Friday 和别的界面连的也是同一个。
//! 界面要看另一个目录时说一句 attach，这头换接那里的大脑，不用断开重来：一次 SSH 登录要来回十来趟，有的服务器还限制登录得多快。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(windows)]
use crate::desktop;
use crate::{carry, home, instance};

/// 没人连着、没在干活这么久，起的大脑就自己退（同网关的默认）
const LINGER_SECONDS: u64 = 1800;

/// 接上大脑之前先说的一句：能换目录；换的时候再说一次，后面的就是新那个大脑说的了
const HERE: &str = r#"{"jsonrpc":"2.0","method":"here","params":{"moves":true}}"#;

pub fn run(linger: Option<u64>) -> Result<(), String> {
    let linger = linger.unwrap_or(LINGER_SECONDS);
    let (brains, reached) = channel::<TcpStream>();
    let (asks, asked) = channel::<String>();
    std::thread::spawn(move || {
        let mut from = BufReader::with_capacity(64 * 1024, std::io::stdin().lock());
        // 上一个留到接上下一个：马上关掉的话，刚送过去、它还没读的会丢
        let mut last = None;
        for brain in reached {
            let to = forward(&mut from, &brain).ok().flatten();
            let goes_on = to.is_some_and(|dir| asks.send(dir).is_ok());
            // 换目录，或者界面那头关了：说一声没有了，大脑读完关掉，下面的读随之结束。Windows 上两头一起关，
            // 它还在往这边说的话整条连接就作废，刚送过去、它没来得及读的也丢；两秒还没关的（卡住了）才两头都关
            let _ = brain.shutdown(Shutdown::Write);
            if let Ok(brain) = brain.try_clone() {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    let _ = brain.shutdown(Shutdown::Both);
                });
            }
            last = Some(brain);
            if !goes_on {
                break;
            }
        }
        drop(last);
    });
    let say = |line: &str| writeln!(std::io::stdout(), "{line}").and_then(|_| std::io::stdout().flush());
    let mut moved = false;
    loop {
        let stream = reach(linger)?;
        if !moved {
            let _ = say(HERE);
        }
        let _ = brains.send(stream.try_clone().map_err(|error| error.to_string())?);
        let _ = pump(stream, std::io::stdout().lock());
        // 不是要换目录断的：界面关了，或者大脑走了
        let Ok(dir) = asked.try_recv() else { return Ok(()) };
        moved = true;
        // 上一个可能正说到一半
        let _ = say("").and_then(|_| say(HERE));
        let real = carry::place(&dir);
        if !real.is_dir() {
            return Err(format!("目录不存在：{dir}"));
        }
        home::change_workspace(home::workspace_of(&real));
    }
}

/// 接上这个目录的大脑，没在跑就起一个
fn reach(linger: u64) -> Result<TcpStream, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    // 大脑一接上就先开口。还没开口就断的是正在退出：等它走了再找一个（这头还什么都没送过去）
    loop {
        let stream = instance::connect(&find_or_start(linger)?);
        match stream {
            Ok(stream) if matches!(stream.peek(&mut [0]), Ok(1..)) => return Ok(stream),
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Ok(_) => return Err("这个目录的大脑正在退出，过一会儿再来".into()),
            Err(error) => return Err(error),
        }
    }
}

/// 要换目录的那一行：{"jsonrpc":"2.0","method":"attach","params":{"dir":"…"}}
fn asks_to_move(line: &[u8]) -> Option<String> {
    let message = line.windows(8).any(|word| word == b"\"attach\"").then(|| serde_json::from_slice::<Value>(line).ok())??;
    (message["method"] == "attach" && message.get("id").is_none()).then(|| message["params"]["dir"].as_str().map(str::to_string))?
}

/// 一行行转给大脑；要换目录的那行不转，停下来回是哪个目录。界面关了回 None
fn forward(from: &mut impl BufRead, mut to: impl Write) -> std::io::Result<Option<String>> {
    // 要换目录的那行不长：只看这么多，长的（附件）读到多少转多少
    const SHORT: u64 = 8 * 1024;
    loop {
        let mut line = Vec::new();
        from.by_ref().take(SHORT).read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(None);
        }
        if let Some(dir) = asks_to_move(&line) {
            return Ok(Some(dir));
        }
        to.write_all(&line)?;
        let mut whole = line.ends_with(b"\n");
        while !whole {
            let some = from.fill_buf()?;
            let end = some.iter().position(|byte| *byte == b'\n');
            let size = end.map_or(some.len(), |at| at + 1);
            if size == 0 {
                return Ok(None);
            }
            to.write_all(&some[..size])?;
            from.consume(size);
            whole = end.is_some();
        }
    }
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
    // 换过目录的，一个桥起过几个大脑：各写各的
    static STARTED: AtomicUsize = AtomicUsize::new(0);
    let log = logs.join(format!("brain-{}-{}.log", std::process::id(), STARTED.fetch_add(1, Ordering::Relaxed)));
    let mut brain = spawn(&workspace, linger, &log)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        // 先看它退了没有：看到已经有一个（instance::only_one）才退的，那一个这时候肯定登记好了
        let ended = brain.ended();
        if let Some(entry) = running() {
            // 桥一直开着：它退了要有人收，不然留一个僵尸进程
            #[allow(irrefutable_let_patterns)]
            if let Started::Here(mut child) = brain {
                std::thread::spawn(move || child.wait());
            }
            return Ok(entry);
        }
        if let Some(status) = ended {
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

/// macOS 的分配器用完大块自己攥着不还（发过几十张图以后攥着四五百兆），设成 0 就还；别的系统不认，没有影响
pub const NO_HOARD: &str = "MallocLargeCache";

/// 起好的那个
enum Started {
    Here(Child),
    /// 起到桌面里去了（desktop.rs）
    #[cfg(windows)]
    There(desktop::Far),
}

impl Started {
    /// 退了：怎么退的
    fn ended(&mut self) -> Option<String> {
        match self {
            Started::Here(child) => child.try_wait().ok().flatten().map(|status| status.to_string()),
            #[cfg(windows)]
            Started::There(far) => far.ended().then(String::new),
        }
    }
}

/// 起一个大脑进程，脱离这个进程（和这次 SSH）
fn spawn(workspace: &Path, linger: u64, log: &Path) -> Result<Started, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    // 它自己找会找到外面的仓库去的（main.rs：子目录自己名下有会话）：明说就是这个目录
    let exact = home::find_workspace(workspace) != workspace;
    let linger = linger.to_string();
    let words: Vec<&str> = ["run"].into_iter().chain(exact.then_some(".")).chain(["--idle", "--linger", &linger]).collect();
    #[cfg(windows)]
    if let Some(user) = desktop::elsewhere() {
        let order = desktop::Order::new(program.clone(), words.iter().map(|word| word.to_string()).collect(), workspace.into(), log.into());
        match order.send(&user) {
            Ok(far) => return Ok(Started::There(far)),
            Err(why) => eprintln!("（没能起到桌面里，就地起：{why}）"),
        }
    }
    let output = std::fs::File::create(log).map_err(|error| format!("写不了 {}：{error}", log.display()))?;
    let mut command = Command::new(program);
    command
        .args(words)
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
    return desktop::apart(&mut command).map(Started::Here).map_err(|error| format!("起不了大脑：{error}"));
    #[cfg(unix)]
    friday_core::launch::spawn(&mut command).map(Started::Here).map_err(|error| format!("起不了大脑：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_only_at_the_line_that_asks_to_move() {
        let long = format!(r#"{{"id":2,"method":"files.put","params":{{"data":"{}"}}}}"#, "长".repeat(20_000));
        let talks = format!(
            "{}\n{long}\n{}\n",
            r#"{"id":1,"method":"sense","params":{"text":"\"attach\" 是什么"}}"#, r#"{"id":3,"method":"attach","params":{"dir":"/x"}}"#
        );
        let all = format!("{talks}{}\n后面的", r#"{"jsonrpc":"2.0","method":"attach","params":{"dir":"~/书 房"}}"#);
        // 一次只给几个字节的也一样
        for size in [7, 64 * 1024] {
            let (mut from, mut to) = (BufReader::with_capacity(size, all.as_bytes()), Vec::new());
            assert_eq!(forward(&mut from, &mut to).unwrap().as_deref(), Some("~/书 房"));
            assert_eq!(String::from_utf8(to).unwrap(), talks);
            let mut rest = Vec::new();
            assert_eq!(forward(&mut from, &mut rest).unwrap(), None);
            assert_eq!(rest, "后面的".as_bytes());
        }
    }
}
