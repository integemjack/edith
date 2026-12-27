//! Windows：SSH 进来的程序在 0 号会话里，那里没有桌面——在那儿起的大脑开不了窗口、看不到连着的网络盘、用不了存着的 git 密码，
//! 和坐在那台电脑前面打开的不一样；谁先起的，两头就都用着谁的。所以这个用户在那台登录着时，就起到他的桌面里去
//! （用完就删的计划任务，不冒窗口）：远程连过去的、在那台自己打开的，用的是同一个、一样的大脑。没人登录时照旧就地起。
//! 就地起的也要脱离这次 SSH，见 `apart`。edith-friday 起大脑、起常驻那份也用这里的（edith --to-desktop）。

use std::io::Write;
use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 等那边把它起来
const PATIENCE: Duration = Duration::from_secs(8);

/// 要起的：写在一个文件里交过去，不用管引号
#[derive(Serialize, Deserialize)]
pub struct Order {
    program: PathBuf,
    args: Vec<String>,
    dir: PathBuf,
    /// 它说的话写到哪（空的就扔掉）
    #[serde(default)]
    log: Option<PathBuf>,
    /// 桌面那边没有的环境变量
    #[serde(default)]
    env: Vec<(String, String)>,
}

/// 起到别处去的那个
pub struct Far(OwnedHandle);

#[repr(C)]
struct Session {
    id: u32,
    station: *mut u16,
    state: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(process: u32, session: *mut u32) -> i32;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> RawHandle;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
}

#[link(name = "wtsapi32")]
unsafe extern "system" {
    fn WTSEnumerateSessionsW(server: RawHandle, reserved: u32, version: u32, sessions: *mut *mut Session, count: *mut u32) -> i32;
    fn WTSQuerySessionInformationW(server: RawHandle, session: u32, class: i32, text: *mut *mut u16, bytes: *mut u32) -> i32;
    fn WTSFreeMemory(memory: *mut std::ffi::c_void);
}

#[link(name = "secur32")]
unsafe extern "system" {
    fn GetUserNameExW(format: i32, name: *mut u16, length: *mut u32) -> u8;
}

/// 我是谁：电脑（域）名\用户名。SSH 里的 USERDOMAIN 不准
fn me() -> Option<String> {
    const SAM_COMPATIBLE: i32 = 2;
    let (mut name, mut length) = ([0u16; 512], 512);
    (unsafe { GetUserNameExW(SAM_COMPATIBLE, name.as_mut_ptr(), &mut length) } != 0)
        .then(|| String::from_utf16_lossy(&name[..length as usize]))
}

fn asked(session: u32, class: i32) -> String {
    let (mut text, mut bytes) = (std::ptr::null_mut(), 0);
    if unsafe { WTSQuerySessionInformationW(std::ptr::null_mut(), session, class, &mut text, &mut bytes) } == 0 {
        return String::new();
    }
    let said = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, (bytes as usize / 2).saturating_sub(1)) });
    unsafe { WTSFreeMemory(text.cast()) };
    said
}

/// 这里没有桌面，而我在这台上登录着（远程桌面断开着的也算）：回我的名字
pub fn elsewhere() -> Option<String> {
    const USER: i32 = 5;
    const DOMAIN: i32 = 7;
    let mut mine = 1;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut mine) } == 0 || mine != 0 {
        return None;
    }
    let me = me()?;
    let (mut sessions, mut count) = (std::ptr::null_mut(), 0);
    if unsafe { WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut sessions, &mut count) } == 0 {
        return None;
    }
    let ids: Vec<u32> =
        unsafe { std::slice::from_raw_parts(sessions, count as usize) }.iter().map(|session| session.id).filter(|id| *id != 0).collect();
    unsafe { WTSFreeMemory(sessions.cast()) };
    ids.into_iter().any(|id| format!("{}\\{}", asked(id, DOMAIN), asked(id, USER)).eq_ignore_ascii_case(&me)).then_some(me)
}

/// 子进程会把能继承的句柄全拿走：sshd、cmd 一路传下来的管道也在里面。大脑拿着它们，这头断了 SSH 也一直等到大脑退才算完
fn keep_own_handles() {
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for handle in (4..0x10000usize).step_by(4) {
        unsafe { SetHandleInformation(handle as RawHandle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// 就地起，脱离这个进程（和这次 SSH）
pub fn apart(command: &mut Command) -> std::io::Result<Child> {
    // 自己有一个不露面的控制台，它跑 git 这些时接着用。DETACHED_PROCESS 是一个都没有：每跑一次就冒一个黑窗口
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    keep_own_handles();
    // 作业不许脱离（有的 SSH 服务这样）：退回不脱离
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    command.spawn().or_else(|_| command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).spawn())
}

impl Order {
    pub fn new(program: PathBuf, args: Vec<String>, dir: PathBuf, log: PathBuf) -> Order {
        // 自己的设置带过去；连大脑用的令牌不写进文件
        let ours = |name: &str| (name.starts_with("EDITH_") || name.starts_with("FRIDAY_")) && !name.starts_with("EDITH_ACCESS");
        Order { program, args, dir, log: Some(log), env: std::env::vars().filter(|(name, _)| ours(name)).collect() }
    }

    /// 起到 user 的桌面里去
    pub fn send(&self, user: &str) -> Result<Far, String> {
        let file = std::env::temp_dir().join(format!("edith-order-{}.json", uuid::Uuid::new_v4().simple()));
        let (task, answer) = (file.with_extension("xml"), file.with_extension("pid"));
        let done = self.deliver(user, &file, &task, &answer);
        for left in [&file, &task, &answer] {
            let _ = std::fs::remove_file(left);
        }
        done
    }

    fn deliver(&self, user: &str, file: &Path, task: &Path, answer: &Path) -> Result<Far, String> {
        let wrote = |error: std::io::Error| format!("写不了 {}：{error}", file.display());
        std::fs::write(file, serde_json::to_vec(self).map_err(|error| error.to_string())?).map_err(wrote)?;
        let me = std::env::current_exe().map_err(|error| error.to_string())?;
        let text = plan(user, &me, file);
        std::fs::write(task, text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>()).map_err(wrote)?;
        let name = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let task = task.to_string_lossy();
        schtasks(&["/create", "/tn", &name, "/xml", &task, "/f"])?;
        let ran = schtasks(&["/run", "/tn", &name]);
        // 删掉的是计划，跑起来的照跑
        let _ = schtasks(&["/delete", "/tn", &name, "/f"]);
        ran?;
        let mut deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(process) = std::fs::read_to_string(answer).ok().and_then(|text| text.trim().parse::<u32>().ok()) {
                const SYNCHRONIZE: u32 = 0x0010_0000;
                let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, process) };
                return if handle.is_null() {
                    Err("起来就退了".into())
                } else {
                    Ok(Far(unsafe { OwnedHandle::from_raw_handle(handle) }))
                };
            }
            if Instant::now() > deadline {
                // 收回来；已经被接走的再等一会儿，不然会起两个
                if std::fs::remove_file(file).is_ok() || deadline.elapsed() > PATIENCE {
                    return Err("桌面那边没动静".into());
                }
                deadline = Instant::now() + PATIENCE;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Far {
    pub fn ended(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == 0 }
    }
}

fn schtasks(args: &[&str]) -> Result<(), String> {
    let program = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("System32\\schtasks.exe");
    let output = Command::new(program).args(args).stdin(Stdio::null()).output().map_err(|error| error.to_string())?;
    if output.status.success() { Ok(()) } else { Err(crate::charset::output(&output.stderr)) }
}

/// 计划任务长什么样：在这个用户登录着的桌面里、照平常的权限和优先级跑，跑多久都行
fn plan(user: &str, program: &Path, order: &Path) -> String {
    let safe = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let arguments = format!("--headless \"{}\" --arrive \"{}\"", program.display(), order.display());
    format!(
        "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\
<Principals><Principal id=\"A\"><UserId>{}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\
<Settings><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
<ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Hidden>true</Hidden><Priority>5</Priority></Settings>\
<Actions Context=\"A\"><Exec><Command>conhost.exe</Command><Arguments>{}</Arguments></Exec></Actions></Task>",
        safe(user),
        safe(&arguments)
    )
}

/// edith --arrive <文件>：到了桌面这边，把它起起来就走
/// edith --to-desktop <文件>：别的程序（edith-friday）要起的。起成了说一句 started，陪着它到它退；没有桌面可去、没起成的退出码 3
pub fn command(arguments: &[String]) -> Option<Result<(), String>> {
    let [what, file] = arguments else { return None };
    let file = Path::new(file);
    match what.as_str() {
        "--arrive" => Some(arrive(file)),
        "--to-desktop" => {
            let sent = elsewhere().ok_or("没有桌面可去".to_string()).and_then(|user| read(file)?.send(&user));
            match sent {
                Ok(far) => {
                    println!("started");
                    let _ = std::io::stdout().flush();
                    while !far.ended() {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Some(Ok(()))
                }
                Err(why) => {
                    eprintln!("edith：{why}");
                    std::process::exit(3)
                }
            }
        }
        _ => None,
    }
}

fn read(file: &Path) -> Result<Order, String> {
    let text = std::fs::read(file).map_err(|error| format!("读不了 {}：{error}", file.display()))?;
    serde_json::from_slice(&text).map_err(|error| error.to_string())
}

fn arrive(file: &Path) -> Result<(), String> {
    let order = read(file)?;
    // 删得掉才是我的：那头等不及收回去的，不再起
    std::fs::remove_file(file).map_err(|error| error.to_string())?;
    let mut command = Command::new(&order.program);
    command.args(&order.args).current_dir(&order.dir).envs(order.env).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(log) = order.log.as_ref().and_then(|log| std::fs::File::create(log).ok()) {
        command.stdout(log.try_clone().map_err(|error| error.to_string())?).stderr(log);
    }
    let child = apart(&mut command).map_err(|error| error.to_string())?;
    let (answer, part) = (file.with_extension("pid"), file.with_extension("part"));
    std::fs::write(&part, child.id().to_string()).and_then(|()| std::fs::rename(&part, &answer)).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_is_whole() {
        let text = plan("甲&乙\\我", Path::new(r"C:\a b\edith.exe"), Path::new(r"C:\t\o.json"));
        assert!(
            text.contains("<UserId>甲&amp;乙\\我</UserId>")
                && text.contains(r"--headless &quot;C:\a b\edith.exe&quot; --arrive &quot;C:\t\o.json&quot;"),
            "{text}"
        );
        assert!(me().is_some_and(|me| me.contains('\\')));
    }

    /// 接走、起来、报回进程号；收回去的不起
    #[test]
    fn arrives_once() {
        let file = std::env::temp_dir().join(format!("edith-order-test-{}.json", std::process::id()));
        let out = file.with_extension("txt");
        let order = Order {
            program: "cmd.exe".into(),
            args: vec!["/c".into(), "echo %EDITH_TRY%".into()],
            dir: std::env::temp_dir(),
            log: Some(out.clone()),
            env: vec![("EDITH_TRY".into(), "带过去了".into())],
        };
        std::fs::write(&file, serde_json::to_vec(&order).unwrap()).unwrap();
        arrive(&file).unwrap();
        assert!(std::fs::read_to_string(file.with_extension("pid")).unwrap().parse::<u32>().is_ok());
        assert!(arrive(&file).is_err());
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read(&out).unwrap_or_default().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!std::fs::read(&out).unwrap().is_empty());
        for left in [out, file.with_extension("pid")] {
            let _ = std::fs::remove_file(left);
        }
    }
}
