//! 共用的工具从 integemjack/edith.tools 下载（edith tools）：各个工具各自发版，固定的 index Release 上的 index.json 列出每个工具
//! 最新的版本、每个平台的包（地址、SHA-256）。
//! 装在 `~/.edith/tools/<工具>/`（程序在里面），`~/.edith/tools/installed.json` 记装了哪个版本。
//! 能力配置里的命令是个光秃秃的名字时（`edith-connect`），先找装好的工具，再找 PATH；都没有、而 index.json 里有，就当场下载。
//! `EDITH_TOOLS_INDEX` 可以换索引（网址或本地文件；包的地址也可以是本地路径，测试用）。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::Digest;

use crate::home;

const INDEX: &str = "https://github.com/integemjack/edith.tools/releases/download/index/index.json";

/// edith 自己的包在哪（`EDITH_RELEASES` 可以换：网址或本地目录，里面有 SHA256SUMS 和各个包）
const RELEASES: &str = "https://github.com/integemjack/edith/releases/latest/download";

const VERSIONS: &str = ".versions";

/// 一个工具在索引里的版本（各个工具各自发版：tools.<工具>.version；以前所有工具一个版本，在顶上的 version）
fn version_of(index: &Value, tool: &Value) -> String {
    tool["version"].as_str().or_else(|| index["version"].as_str()).unwrap_or("").to_string()
}

/// 这个程序编给哪个平台（和 edith.tools 的包名一样）
pub fn platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64",
        ("macos", "x86_64") => "macos-x64",
        ("windows", "x86_64") => "windows-x64",
        ("windows", "x86") => "windows-x86",
        ("windows", "aarch64") => "windows-arm64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "x86") => "linux-x86",
        ("linux", "aarch64") => "linux-arm64",
        ("linux", "arm") if cfg!(target_feature = "v7") => "linux-armv7",
        ("linux", "arm") => "linux-armv6",
        ("linux", "riscv64") => "linux-riscv64",
        ("linux", "loongarch64") => "linux-loong64",
        ("linux", "powerpc64") => "linux-ppc64le",
        ("linux", "s390x") => "linux-s390x",
        _ => "unknown",
    }
}

fn tools_dir() -> PathBuf {
    home::dir().join("tools")
}

fn executable(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn installed_path(name: &str) -> PathBuf {
    tools_dir().join(name).join(executable(name))
}

fn installed() -> Value {
    home::read_json(&tools_dir().join("installed.json")).unwrap_or_else(|| json!({}))
}

/// PATH 里有没有这个程序
fn in_path(command: &str) -> bool {
    find_in_path(command).is_some()
}

/// PATH 里这个程序的完整路径
pub fn find_in_path(command: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into());
        std::iter::once(command.to_string())
            .chain(extensions.split(';').map(|extension| format!("{command}{}", extension.to_lowercase())))
            .collect()
    } else {
        vec![command.to_string()]
    };
    std::env::split_paths(&paths).find_map(|dir| names.iter().map(|name| dir.join(name)).find(|path| path.is_file()))
}

/// 和 edith 放在一起的（Friday 客户端装的）
fn beside(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.canonicalize().unwrap_or(exe).parent()?.join(executable(name))).filter(|path| path.is_file())
}

/// Friday 客户端把装了哪个版本记在旁边的 `.versions`（每行「名字 版本」）；没记的（自己编的）是空的
fn noted(program: &Path, name: &str) -> String {
    let notes = std::fs::read_to_string(program.with_file_name(VERSIONS)).unwrap_or_default();
    notes.lines().find_map(|line| line.trim().strip_prefix(name)?.strip_prefix(' ')).unwrap_or("").trim().to_string()
}

fn note(program: &Path, name: &str, version: &str) -> Result<(), String> {
    let file = program.with_file_name(VERSIONS);
    let old = std::fs::read_to_string(&file).unwrap_or_default();
    let others = old.lines().map(str::trim).filter(|line| line.split(' ').next() != Some(name) && !line.is_empty());
    let new: String = others.map(|line| format!("{line}\n")).chain([format!("{name} {version}\n")]).collect();
    std::fs::write(&file, new).map_err(|error| format!("记不下装了哪个版本：{error}"))
}

/// 管得着的那份在哪、是哪个版本：记了版本的旁边那份先用着，就换它；没有就是 `~/.edith/tools` 里的（没装过版本是空的）
fn ours(name: &str) -> (PathBuf, String) {
    if let Some(path) = beside(name) {
        let version = noted(&path, name);
        if !version.is_empty() {
            return (path, version);
        }
    }
    (installed_path(name), installed()[name]["version"].as_str().unwrap_or("").to_string())
}

/// 装着的工具：和 edith 放在一起的 → 装好的 → PATH 里的
fn find(name: &str) -> Option<PathBuf> {
    beside(name).or_else(|| Some(installed_path(name)).filter(|path| path.is_file())).or_else(|| find_in_path(name))
}

/// edith tools run：接着跑它（标准输入输出、退出码都是它的），它起大脑用的就是这个 edith
pub fn run(name: &str, arguments: &[String]) -> Result<(), String> {
    let program = find(name).ok_or_else(|| format!("没装 {name}：edith tools install {name}"))?;
    let mut command = std::process::Command::new(&program);
    command.args(arguments);
    if let Ok(exe) = std::env::current_exe() {
        command.env("EDITH_BIN", exe);
    }
    #[cfg(unix)]
    let failed = std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(not(unix))]
    let failed = match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    };
    Err(format!("跑不了 {}：{failed}", program.display()))
}

/// 一个工具程序的完整路径：旁边的、装好的、PATH 里的；都没有、edith.tools 里有就下载（同 resolve，但一定回能直接打开的路径）
pub fn locate(command: &str) -> Result<PathBuf, String> {
    if let Some(path) = find(command) {
        return Ok(path);
    }
    install(command)?;
    Ok(installed_path(command))
}

/// 能力配置里的命令 → 要起的程序：带路径的原样；名字：装好的工具 → PATH → 从 edith.tools 下载
pub fn resolve(command: &str) -> Result<PathBuf, String> {
    if command.contains('/') || command.contains('\\') {
        return Ok(PathBuf::from(command));
    }
    let tool = installed_path(command);
    if tool.is_file() {
        return Ok(tool);
    }
    if in_path(command) {
        return Ok(PathBuf::from(command));
    }
    // 本机没有：edith.tools 里有就下载
    match index() {
        Ok(index) if index["tools"].get(command).is_some() => {
            eprintln!("\x1b[2m（本机没有 {command}：从 edith.tools 下载）\x1b[0m");
            install_from(&index, command)?;
            Ok(installed_path(command))
        }
        _ => Ok(PathBuf::from(command)),
    }
}

/// 读索引（EDITH_TOOLS_INDEX 换地方）
pub fn index() -> Result<Value, String> {
    let location = std::env::var("EDITH_TOOLS_INDEX").ok().filter(|location| !location.is_empty()).unwrap_or_else(|| INDEX.into());
    let bytes = fetch(&location)?;
    serde_json::from_slice(&bytes).map_err(|error| format!("索引不是 JSON（{location}）：{error}"))
}

/// 网址或本地路径（file:// 也行）的全部内容
fn fetch(location: &str) -> Result<Vec<u8>, String> {
    if !location.starts_with("http://") && !location.starts_with("https://") {
        let path = location.strip_prefix("file://").unwrap_or(location);
        return std::fs::read(path).map_err(|error| format!("读不了 {path}：{error}"));
    }
    download(location, QUIET)
}

/// 多久一个字节都没来就算卡住了，换一条连接接着下
const QUIET: Duration = Duration::from_secs(30);

/// 下整个文件。断了、卡住了（连接还开着，就是不来东西）从断的地方接着下；一连几次一点都没下到才算下不了
fn download(url: &str, quiet: Duration) -> Result<Vec<u8>, String> {
    let (mut bytes, mut misses) = (Vec::new(), 0);
    loop {
        let before = bytes.len();
        let why = match piece(url, &mut bytes, quiet) {
            Ok(()) => return Ok(bytes),
            Err((why, true)) => why,
            Err((why, false)) => return Err(why),
        };
        misses = if bytes.len() > before { 0 } else { misses + 1 };
        if misses == 3 {
            return Err(why);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// 从已经有的后面接着下一段；没下完的：为什么、再试有没有用
fn piece(url: &str, bytes: &mut Vec<u8>, quiet: Duration) -> Result<(), (String, bool)> {
    let (tx, rx) = sync_channel(16);
    let (location, had) = (url.to_string(), bytes.len());
    // 卡住的读不出来也停不下：另起一个线程读，不等它了就丢下
    std::thread::spawn(move || {
        let mut request = crate::http::agent().get(&location);
        if had > 0 {
            request = request.header("Range", format!("bytes={had}-"));
        }
        let mut response = match request.call() {
            Ok(response) => response,
            Err(error) => return drop(tx.send(Err((format!("下载不了 {location}：{error}"), true)))),
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return drop(tx.send(Err((format!("下载 {location}：HTTP {status}"), status >= 500))));
        }
        // 不认从哪接着的：从头给
        let _ = tx.send(Ok(Got::Start(status == 206)));
        let (mut reader, mut buffer) = (response.body_mut().as_reader(), vec![0; 64 << 10]);
        loop {
            let sent = match reader.read(&mut buffer) {
                Ok(0) => return drop(tx.send(Ok(Got::End))),
                Ok(n) => tx.send(Ok(Got::Some(buffer[..n].to_vec()))),
                Err(error) => return drop(tx.send(Err((format!("下载 {location} 断了：{error}"), true)))),
            };
            if sent.is_err() {
                return;
            }
        }
    });
    loop {
        match rx.recv_timeout(quiet) {
            Ok(Ok(Got::Start(on))) => bytes.truncate(if on { had } else { 0 }),
            Ok(Ok(Got::Some(more))) => bytes.extend(more),
            Ok(Ok(Got::End)) => return Ok(()),
            Ok(Err(why)) => return Err(why),
            Err(_) => return Err((format!("下载 {url} 卡住了：{} 秒没有动静", quiet.as_secs()), true)),
        }
    }
}

enum Got {
    /// 是不是接着前面的
    Start(bool),
    Some(Vec<u8>),
    End,
}

/// 装（或更新）一个工具：下这个平台的包、核对 SHA-256、解开、换上
pub fn install(name: &str) -> Result<String, String> {
    install_from(&index()?, name)
}

/// 装过的、有新版的才装，回装上的版本；不是 edith tools、Friday 客户端装的不碰。`edith` 是它自己
pub fn update(name: &str) -> Result<Option<String>, String> {
    let current = ours(name).1;
    if current.is_empty() {
        return Ok(None);
    }
    if name == "edith" {
        return renew(&current);
    }
    let index = index()?;
    if index["tools"].get(name).is_none_or(|tool| version_of(&index, tool) == current) {
        return Ok(None);
    }
    install_from(&index, name).map(Some)
}

/// 自己有新版就换上：正在跑的大脑看到文件换了，闲下来自己让位（main.rs）
fn renew(current: &str) -> Result<Option<String>, String> {
    let releases = std::env::var("EDITH_RELEASES").ok().filter(|place| !place.is_empty()).unwrap_or_else(|| RELEASES.into());
    let sums = String::from_utf8_lossy(&fetch(&format!("{releases}/SHA256SUMS"))?).into_owned();
    let (sha256, file, version) = package(&sums, platform()).ok_or(format!("最新那版没有这个平台（{}）的包", platform()))?;
    if !newer(version, current) {
        return Ok(None);
    }
    put("edith", version, file, &fetch(&format!("{releases}/{file}"))?, Some(sha256))?;
    Ok(Some(version.to_string()))
}

/// SHA256SUMS 里这个平台的那个包：（校验值，文件名，版本）
fn package<'a>(sums: &'a str, platform: &str) -> Option<(&'a str, &'a str, &'a str)> {
    sums.lines().find_map(|line| {
        let (sha256, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        let stem = file.strip_suffix(".tar.gz").or_else(|| file.strip_suffix(".zip"))?;
        let version = stem.strip_prefix("edith-")?.strip_suffix(platform)?.strip_suffix('-')?;
        numbers(version).map(|_| (sha256, file, version))
    })
}

fn numbers(version: &str) -> Option<Vec<u64>> {
    version.strip_prefix('v')?.split('.').map(|part| part.parse().ok()).collect()
}

/// 记着的不像版本号的不换
fn newer(version: &str, current: &str) -> bool {
    numbers(version).zip(numbers(current)).is_some_and(|(version, current)| version > current)
}

fn install_from(index: &Value, name: &str) -> Result<String, String> {
    let tool = index["tools"].get(name).ok_or(format!("edith.tools 里没有 {name}（edith tools 看有哪些）"))?;
    let asset = tool["assets"].get(platform()).ok_or(format!("{name} 没有这个平台（{}）的包", platform()))?;
    let url = asset["url"].as_str().ok_or("索引里没有包的地址")?;
    let file = asset["file"].as_str().map(str::to_string).unwrap_or_else(|| url.rsplit('/').next().unwrap_or("tool").to_string());
    let version = version_of(index, tool);
    put(name, &version, &file, &fetch(url)?, asset["sha256"].as_str())?;
    Ok(version)
}

/// 这台是哪个平台的、管得着的那份是哪个版本（没有的、没记版本的是空的）
pub fn have(name: &str) -> String {
    format!("{} {}", platform(), ours(name).1)
}

/// 包别人下好了送过来（标准输入）：连着远程的客户端在它那边下，这台上不了 GitHub、下得慢都不要紧
pub fn take(name: &str, version: &str, sha256: &str) -> Result<(), String> {
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') || version.split_whitespace().count() != 1 {
        return Err(format!("不认识：{name} {version}"));
    }
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes).map_err(|error| format!("没收全：{error}"))?;
    put(name, version, &format!("{name}.pack"), &bytes, Some(sha256))
}

/// 核对、解开、换上、记下版本
fn put(name: &str, version: &str, file: &str, bytes: &[u8], sha256: Option<&str>) -> Result<(), String> {
    let digest: String = sha2::Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    if sha256.is_some_and(|wanted| !wanted.eq_ignore_ascii_case(&digest)) {
        return Err(format!("{name} 的包校验不对（下载不完整或被改过）"));
    }
    // 解到它旁边的临时目录，再换上
    let destination = ours(name).0;
    let staging = destination.with_file_name(format!(".staging-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let done = unpack(&staging, file, bytes, name).and_then(|program| {
        // 换上一个跑不起来的大脑，就再没有谁能换回来
        if name == "edith" {
            runs(&program)?;
        }
        swap(&program, &destination)
    });
    let _ = std::fs::remove_dir_all(&staging);
    done.map_err(|error| format!("装不上 {name}：{error}"))?;
    if destination != installed_path(name) {
        return note(&destination, name, version);
    }
    let mut record = installed();
    record[name] = json!({ "version": version, "platform": platform(), "installed": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false) });
    home::write_json(&tools_dir().join("installed.json"), &record)
}

/// 包解到这个目录里，回里面的程序
fn unpack(staging: &Path, file: &str, bytes: &[u8], name: &str) -> Result<PathBuf, String> {
    let archive = staging.join(file);
    std::fs::write(&archive, bytes).map_err(|error| error.to_string())?;
    extract(&archive, staging).map_err(|why| format!("解不开 {file}：{why}"))?;
    // edith 自己的包里还有一层目录
    let inner = file.strip_suffix(".tar.gz").or_else(|| file.strip_suffix(".zip")).unwrap_or(file);
    let places = [staging.join(executable(name)), staging.join(inner).join(executable(name))];
    let program = places.into_iter().find(|path| path.is_file()).ok_or(format!("{file} 里没有 {}", executable(name)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755));
    }
    Ok(program)
}

fn runs(program: &Path) -> Result<(), String> {
    let output = friday_core::launch::output(std::process::Command::new(program).arg("--version")).map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("新的跑不起来：{}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(())
}

/// 换上新的。Windows 上正在跑的程序不能覆盖，先挪开（下次换时再删）；换不上就挪回来
fn swap(program: &Path, destination: &Path) -> Result<(), String> {
    let name = destination.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let olds = [format!("{name}.old-"), ".old-".to_string()];
    for entry in destination.parent().and_then(|dir| std::fs::read_dir(dir).ok()).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if olds.iter().any(|old| file.starts_with(old)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let old = destination.with_file_name(format!("{name}.old-{}", std::process::id()));
    let moved = cfg!(windows) && std::fs::rename(destination, &old).is_ok();
    let done = std::fs::rename(program, destination).map_err(|error| error.to_string());
    if moved && done.is_err() {
        let _ = std::fs::rename(&old, destination);
    }
    let _ = std::fs::remove_file(&old);
    done
}

/// tar.gz / zip 都交给系统的 tar（macOS、Linux 自带；Windows 10 起的 tar.exe 也认 zip）
fn extract(archive: &Path, into: &Path) -> Result<(), String> {
    let mut tar = std::process::Command::new("tar");
    if cfg!(windows) {
        // 它的 tar 打不开系统语言写不出的路径（英文系统上的中文用户名）：到里面去解，包从标准输入给
        let archive = std::fs::File::open(archive).map_err(|error| error.to_string())?;
        tar.args(["-xf", "-"]).current_dir(into).stdin(archive);
    } else {
        tar.arg("-xf").arg(archive).arg("-C").arg(into);
    }
    let output = friday_core::launch::output(&mut tar).map_err(|error| format!("跑不了 tar：{error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(())
}

/// 去掉一个装了的工具
pub fn remove(name: &str) -> bool {
    let removed = std::fs::remove_dir_all(tools_dir().join(name)).is_ok();
    let mut record = installed();
    if let Some(object) = record.as_object_mut()
        && object.remove(name).is_some()
    {
        let _ = home::write_json(&tools_dir().join("installed.json"), &record);
        return true;
    }
    removed
}

/// edith tools：可装的和装了的
pub fn list() -> Result<Vec<(String, String, String, String)>, String> {
    let record = installed();
    let index = index();
    let mut rows = Vec::new();
    if let Ok(index) = &index {
        for (name, tool) in index["tools"].as_object().into_iter().flatten() {
            let available =
                if tool["assets"].get(platform()).is_some() { version_of(index, tool) } else { "（这个平台没有）".into() };
            let current = ours(name).1;
            rows.push((name.clone(), current, available, tool["description"].as_str().unwrap_or("").to_string()));
        }
    }
    for (name, entry) in record.as_object().into_iter().flatten() {
        if !rows.iter().any(|row| &row.0 == name) {
            rows.push((name.clone(), entry["version"].as_str().unwrap_or("").to_string(), String::new(), String::new()));
        }
    }
    if rows.is_empty()
        && let Err(error) = index
    {
        return Err(error);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 装在中文目录里（Windows 自带的 tar 认不得系统语言以外的字）
    #[test]
    fn unpacks_into_any_folder() {
        let root = std::env::temp_dir().join(format!("edith-解包-{}", std::process::id()));
        let into = root.join("家");
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(root.join("a.txt"), "在").unwrap();
        let made = std::process::Command::new("tar").args(["-czf", "p.tar.gz", "a.txt"]).current_dir(&root).status();
        assert!(made.unwrap().success());
        std::fs::rename(root.join("p.tar.gz"), root.join("包.tar.gz")).unwrap();
        extract(&root.join("包.tar.gz"), &into).unwrap();
        assert_eq!(std::fs::read_to_string(into.join("a.txt")).unwrap(), "在");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 假的下载站：每来一条连接照着答一次；body 之后 hang 的不关，就那么挂着。回地址、各次要的从哪开始
    fn site(all: Vec<(&'static str, &'static str, bool)>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.zip", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for (head, body, hang) in all {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
                let range = lines.by_ref().take_while(|line| !line.is_empty()).filter(|line| line.to_lowercase().starts_with("range:"));
                let _ = tx.send(range.collect::<String>().to_lowercase());
                if !head.is_empty() {
                    let _ = stream.write_all(format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n{body}").as_bytes());
                }
                if hang {
                    open.push(stream);
                }
            }
            std::thread::sleep(Duration::from_secs(20));
        });
        (url, rx)
    }

    #[test]
    fn finds_its_own_package() {
        let sums =
            "AA  SHA256SUMS\nb1  edith-v0.1.9-linux-x64.tar.gz\nb2 *edith-v0.1.9-windows-x64.zip\nb3  edith-latest-linux-x86.tar.gz\n";
        assert_eq!(package(sums, "linux-x64"), Some(("b1", "edith-v0.1.9-linux-x64.tar.gz", "v0.1.9")));
        assert_eq!(package(sums, "windows-x64"), Some(("b2", "edith-v0.1.9-windows-x64.zip", "v0.1.9")));
        assert_eq!((package(sums, "linux-x86"), package(sums, "x64")), (None, None));
        assert!(newer("v0.1.10", "v0.1.9") && !newer("v0.1.9", "v0.1.9") && !newer("v0.1.9", "v0.2.0") && !newer("v0.2.0", "自己编的"));
    }

    #[test]
    fn goes_on_after_a_stall() {
        let quiet = Duration::from_millis(400);
        let get = |all| {
            let (url, asked) = site(all);
            (download(&url, quiet), asked.try_iter().collect::<Vec<_>>())
        };
        // 下到一半不动了、断了、连上了什么都不说：从有的后面接着要
        let half = ("200 OK\r\nContent-Length: 6", "ab", true);
        let (done, asked) = get(vec![
            half,
            ("", "", true),
            ("206 Partial Content\r\nContent-Length: 4", "cd", false),
            ("206 Partial Content\r\nContent-Length: 2", "ef", false),
        ]);
        assert_eq!(
            (done.as_deref(), asked),
            (Ok(&b"abcdef"[..]), ["", "range: bytes=2-", "range: bytes=2-", "range: bytes=4-"].map(String::from).to_vec())
        );
        // 不认的从头给：不重
        assert_eq!(get(vec![half, ("200 OK\r\nContent-Length: 6", "abcdef", false)]).0.as_deref(), Ok(&b"abcdef"[..]));
        // 没有这个文件：不再试；一直没动静：三次就算了
        let (done, asked) = get(vec![("404 Not Found\r\nContent-Length: 0", "", false)]);
        assert!(done.unwrap_err().contains("404") && asked.len() == 1);
        let (done, asked) = get(vec![("", "", true), ("", "", true), ("", "", true)]);
        assert!(done.unwrap_err().contains("卡住了") && asked.len() == 3);
    }
}
