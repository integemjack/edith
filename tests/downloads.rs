//! edith tools：从（本地的假）edith.tools 索引下载工具——核对 SHA-256、解开、装上；能力要用的程序本机没有就自己下
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::process::Command;

use common::{edith, fake_model, scratch, text};
use serde_json::{Value, json};
use sha2::Digest;

const PLATFORMS: &[&str] = &[
    "macos-arm64",
    "macos-x64",
    "windows-x64",
    "windows-x86",
    "windows-arm64",
    "linux-x64",
    "linux-x86",
    "linux-arm64",
    "linux-armv7",
    "linux-armv6",
    "linux-riscv64",
    "linux-loong64",
    "linux-ppc64le",
    "linux-s390x",
];

/// 假的 edith.tools：一个工具 fake-tool（其实就是 edith 这个程序改个名），每个平台都指向同一个包
fn fake_index(root: &Path, corrupt: bool) -> std::path::PathBuf {
    let staging = root.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let exe = if cfg!(windows) { "fake-tool.exe" } else { "fake-tool" };
    std::fs::copy(env!("CARGO_BIN_EXE_edith"), staging.join(exe)).unwrap();
    let archive = root.join("fake-tool-v9.9.9.tar.gz");
    let status = Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(&staging).arg(exe).status().unwrap();
    assert!(status.success());
    let digest: String = sha2::Sha256::digest(std::fs::read(&archive).unwrap()).iter().map(|byte| format!("{byte:02x}")).collect();
    let asset = json!({ "file": "fake-tool-v9.9.9.tar.gz", "url": archive.to_string_lossy(), "sha256": if corrupt { "00".repeat(32) } else { digest } });
    let assets: serde_json::Map<String, Value> = PLATFORMS.iter().map(|platform| (platform.to_string(), asset.clone())).collect();
    let index = root.join(if corrupt { "bad-index.json" } else { "index.json" });
    std::fs::write(
        &index,
        // 各个工具各自发版：顶上的 version 是索引生成的时间，工具的版本在它自己下面
        json!({ "version": "2026-10-24T00:00:00Z", "tools": { "fake-tool": { "description": "假的工具", "version": "v9.9.9", "assets": assets } } })
            .to_string(),
    )
    .unwrap();
    index
}

fn with_index(home: &Path, port: u16, cwd: &Path, index: &Path, args: &[&str]) -> std::process::Output {
    common::command(home, port, cwd, args).env("EDITH_TOOLS_INDEX", index).output().unwrap()
}

#[test]
fn installs_checks_and_resolves_tools() {
    let (work, home) = scratch("downloads");
    let model = fake_model(&home.join("requests.jsonl"));
    let index = fake_index(&home, false);
    let listed = with_index(&home, model.port, &work, &index, &["tools"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("fake-tool  没装，可装 v9.9.9"), "{}", text(&listed));
    let installed = with_index(&home, model.port, &work, &index, &["tools", "install", "fake-tool"]);
    assert!(
        installed.status.success() && String::from_utf8_lossy(&installed.stdout).contains("装好了 fake-tool v9.9.9"),
        "{}",
        text(&installed)
    );
    let program = home.join("tools").join("fake-tool").join(if cfg!(windows) { "fake-tool.exe" } else { "fake-tool" });
    let version = Command::new(&program).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("edith "), "装上的程序跑不起来");
    // 目录里正好有个同名的，也还是命令
    std::fs::create_dir_all(work.join("tools")).unwrap();
    let listed = with_index(&home, model.port, &work, &index, &["tools"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("fake-tool  装了 v9.9.9"), "{}", text(&listed));
    // 更新：没新的、没装过的什么也不做；有新的才下
    let update = |name: &str| with_index(&home, model.port, &work, &index, &["tools", "update", name]);
    for name in ["fake-tool", "nope"] {
        let same = update(name);
        assert!(same.status.success() && same.stdout.is_empty(), "{}", text(&same));
    }
    let record = home.join("tools").join("installed.json");
    std::fs::write(&record, std::fs::read_to_string(&record).unwrap().replace("v9.9.9", "v9.9.8")).unwrap();
    assert!(String::from_utf8_lossy(&update("fake-tool").stdout).contains("装好了 fake-tool v9.9.9"));
    // 跑它：参数原样过去；没装的说没装
    let ran = with_index(&home, model.port, &work, &index, &["tools", "run", "fake-tool", "--version"]);
    assert!(String::from_utf8_lossy(&ran.stdout).starts_with("edith "), "{}", text(&ran));
    let missing = with_index(&home, model.port, &work, &index, &["tools", "run", "nope", "--attach"]);
    assert!(!missing.status.success() && String::from_utf8_lossy(&missing.stderr).contains("没装 nope"), "{}", text(&missing));
    // 校验不对：不装
    let bad = fake_index(&home.join("bad"), true);
    let refused = with_index(&home, model.port, &work, &bad, &["tools", "install", "fake-tool"]);
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("校验不对"), "{}", text(&refused));
    assert!(with_index(&home, model.port, &work, &index, &["tools", "remove", "fake-tool"]).status.success());
    assert!(!program.exists());
    // 能力要用 fake-tool、本机没有：自己下（它连不进来没关系，这里只看下没下）
    let output = with_index(&home, model.port, &work, &index, &["capabilities", "add", "x", "fake-tool", "--nope"]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stderr).contains("从 edith.tools 下载"), "{}", text(&output));
    assert!(program.exists(), "没自己下");
    let _ = edith;
}

/// Friday 客户端装的（和 edith 放在一起，版本记在 .versions）：就地换新，不另装一份；没记版本的不碰
#[test]
fn updates_the_one_beside_it() {
    let (work, home) = scratch("beside");
    let index = fake_index(&home, false);
    let name = |tool: &str| if cfg!(windows) { format!("{tool}.exe") } else { tool.to_string() };
    let bin = home.join("放在一起的");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_edith"), bin.join(name("edith"))).unwrap();
    let (tool, notes) = (bin.join(name("fake-tool")), bin.join(".versions"));
    std::fs::write(&tool, "旧的").unwrap();
    let edith = |args: &[&str]| {
        let mut command = Command::new(bin.join(name("edith")));
        let output = command.args(args).current_dir(&work).env("EDITH_HOME", &home).env("EDITH_TOOLS_INDEX", &index).output().unwrap();
        assert!(output.status.success(), "{}", text(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // 自己编的放在旁边，没记版本：不碰
    assert_eq!(edith(&["tools", "update", "fake-tool"]), "");
    // 名字开头一样的不是它
    std::fs::write(&notes, "edith v1.2.3\r\nfake-tool-x v9.9.9\r\nfake-tool v0.0.1\r\n").unwrap();
    std::fs::write(bin.join(format!("{}.old-7", name("fake-tool"))), "上回没删掉的").unwrap();
    assert!(edith(&["tools"]).contains("fake-tool  装了 v0.0.1，有新的 v9.9.9"));
    assert_eq!(std::fs::read(&tool).unwrap(), "旧的".as_bytes());
    assert!(edith(&["tools", "update", "fake-tool"]).contains("装好了 fake-tool v9.9.9"));
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "edith v1.2.3\nfake-tool-x v9.9.9\nfake-tool v9.9.9\n");
    assert!(edith(&["tools", "run", "fake-tool", "--version"]).starts_with("edith "));
    let mut left: Vec<String> = std::fs::read_dir(&bin).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    let mut wanted = [".versions".to_string(), name("edith"), name("fake-tool")];
    wanted.sort();
    assert_eq!(left, wanted);
    assert!(!home.join("tools").exists(), "另装了一份");
    assert_eq!(edith(&["tools", "update", "fake-tool"]), "");
    // 客户端下好了送过来：不看索引；收到的不对就不动
    std::fs::write(&notes, "fake-tool v0.0.1\n").unwrap();
    std::fs::write(&tool, "旧的").unwrap();
    assert_eq!(edith(&["tools", "have", "nope"]).trim_end().split(' ').count(), 1);
    let platform = edith(&["tools", "have", "fake-tool"]).trim_end().strip_suffix(" v0.0.1").unwrap().to_string();
    assert!(PLATFORMS.contains(&platform.as_str()), "{platform}");
    let archive = home.join("fake-tool-v9.9.9.tar.gz");
    let digest: String = sha2::Sha256::digest(std::fs::read(&archive).unwrap()).iter().map(|byte| format!("{byte:02x}")).collect();
    let give = |sha256: &str| {
        let mut command = Command::new(bin.join(name("edith")));
        command.args(["tools", "take", "fake-tool", "v9.9.7", sha256]).current_dir(&work).env("EDITH_HOME", &home);
        command.env("EDITH_TOOLS_INDEX", home.join("没有这个")).stdin(std::fs::File::open(&archive).unwrap()).output().unwrap()
    };
    let refused = give(&"00".repeat(32));
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("校验不对"), "{}", text(&refused));
    assert_eq!(std::fs::read(&tool).unwrap(), "旧的".as_bytes());
    let done = give(&digest);
    assert!(String::from_utf8_lossy(&done.stdout).contains("装好了 fake-tool v9.9.7"), "{}", text(&done));
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "fake-tool v9.9.7\n");
    assert!(edith(&["tools", "run", "fake-tool", "--version"]).starts_with("edith "));
    // 换着的时候它还在跑（Windows 上盖不掉，要先挪开）
    std::fs::write(&notes, "fake-tool v0.0.1\n").unwrap();
    let mut running = Command::new(&tool)
        .args(["run", "--idle", "--linger", "30"])
        .current_dir(&work)
        .env("EDITH_HOME", home.join("跑着的"))
        .spawn()
        .unwrap();
    let updated = edith(&["tools", "update", "fake-tool"]);
    let _ = running.kill();
    let _ = running.wait();
    assert!(updated.contains("装好了 fake-tool v9.9.9"));
    // 明说要装，旁边那份没记版本：装到 tools 里，旁边的不动
    std::fs::remove_file(&notes).unwrap();
    std::fs::write(&tool, "自己编的").unwrap();
    assert!(edith(&["tools", "install", "fake-tool"]).contains("装好了 fake-tool v9.9.9"));
    assert_eq!(std::fs::read(&tool).unwrap(), "自己编的".as_bytes());
    assert!(!notes.exists() && home.join("tools/fake-tool").join(name("fake-tool")).is_file());
}

/// 它自己：旁边记了版本、发布里有更新的才换；校验不对、跑不起来的不换。正在跑的大脑闲下来自己让位
#[test]
fn updates_itself() {
    let (work, home) = scratch("itself");
    let (bin, releases) = (home.join("装在这"), home.join("发布"));
    std::fs::create_dir_all(&bin).unwrap();
    let exe = if cfg!(windows) { "edith.exe" } else { "edith" };
    let (program, notes) = (bin.join(exe), bin.join(".versions"));
    std::fs::copy(env!("CARGO_BIN_EXE_edith"), &program).unwrap();
    let edith = |args: &[&str]| {
        let mut command = Command::new(&program);
        command.args(args).current_dir(&work).env("EDITH_HOME", &home).env("EDITH_RELEASES", &releases).output().unwrap()
    };
    let platform = String::from_utf8_lossy(&edith(&["tools", "have", "nope"]).stdout).trim().to_string();
    // 里面还有一层目录，和真的一样；what 是里面的程序
    let publish = |version: &str, what: &[u8], sha256: Option<&str>| {
        let name = format!("edith-{version}-{platform}");
        std::fs::create_dir_all(releases.join(&name)).unwrap();
        std::fs::write(releases.join(&name).join(exe), what).unwrap();
        let file = format!("{name}.tar.gz");
        assert!(Command::new("tar").args(["-czf", &file, &name]).current_dir(&releases).status().unwrap().success());
        let digest: String =
            sha2::Sha256::digest(std::fs::read(releases.join(&file)).unwrap()).iter().map(|byte| format!("{byte:02x}")).collect();
        let sums = format!("{}  edith-{version}-别的平台.tar.gz\n{}  {file}\n", "00".repeat(32), sha256.unwrap_or(&digest));
        std::fs::write(releases.join("SHA256SUMS"), sums).unwrap();
    };
    let update = || edith(&["tools", "update", "edith"]);
    let same = || {
        let output = update();
        assert!(output.status.success() && output.stdout.is_empty(), "{}", text(&output));
    };
    let mut new = std::fs::read(&program).unwrap();
    new.extend(b"new");
    let old = std::fs::read(&program).unwrap();
    // 自己编的（没记版本）：看都不看
    same();
    std::fs::write(&notes, "edith-friday v1.0.0\nedith v0.1.9\n").unwrap();
    let missing = update();
    assert!(!missing.status.success(), "{}", text(&missing));
    for version in ["v0.1.9", "v0.1.8"] {
        publish(version, &new, None);
        same();
    }
    let zeros = "00".repeat(32);
    for (what, sha256, why) in [(&new[..], Some(zeros.as_str()), "校验不对"), ("坏的".as_bytes(), None, "装不上 edith")] {
        publish("v0.1.10", what, sha256);
        let refused = update();
        assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains(why), "{}", text(&refused));
        assert!(std::fs::read(&program).unwrap() == old, "换了：{why}");
    }
    let mut brain = Command::new(&program)
        .args(["run", "--idle", "--linger", "600"])
        .current_dir(&work)
        .env("EDITH_HOME", &home)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(brain.try_wait().unwrap().is_none(), "大脑没起来");
    publish("v0.1.10", &new, None);
    let done = update();
    assert!(String::from_utf8_lossy(&done.stdout).contains("装好了 edith v0.1.10"), "{}", text(&done));
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "edith-friday v1.0.0\nedith v0.1.10\n");
    assert!(
        std::fs::read(&program).unwrap() == new
            && !std::fs::read_dir(&bin).unwrap().any(|one| one.unwrap().file_name().to_string_lossy().contains("staging"))
    );
    same();
    let gone = (0..300).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        brain.try_wait().unwrap().is_some()
    });
    let _ = brain.kill();
    let _ = brain.wait();
    assert!(gone, "换了新版，旧的大脑没让位");
}
