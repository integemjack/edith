//! 一个目录一个大脑（同 Claude Code）：会话在 ~/.edith/projects/<路径>/、-c 接着最近的、-r 接着指定的、
//! -w 开 git worktree（没改东西退出时清掉）、目录不加锁可以开几个、三层能力配置、先读后改、在跑的大脑的登记
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{command, edith, fake, fake_model, kill, python, registry, scratch, session_files, text};
use serde_json::{Value, json};

fn wait_until(seconds: u64, mut condition: impl FnMut() -> bool) -> bool {
    // 打包那几台机器有时慢好几倍：多等只在真没等到时才费时间
    let deadline = Instant::now() + Duration::from_secs(seconds * 3);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 这个目录唯一的会话（id、历史里用户说了几句）
fn only_session(home: &Path, workspace: &Path) -> (String, usize) {
    let session = common::read_sessions(home, workspace).remove(0);
    let users = session["history"].as_array().unwrap().iter().filter(|message| message["role"] == "user").count();
    (session["id"].as_str().unwrap().to_string(), users)
}

#[test]
fn sessions_live_outside_the_project() {
    let (work, home) = scratch("dirs");
    let model = fake_model(&home.join("requests.jsonl"));
    let (a, b) = (work.join("a"), work.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    for dir in [&a, &b] {
        let output = edith(&home, model.port, dir, &["只聊天"]);
        assert!(output.status.success(), "{}", text(&output));
    }
    assert_eq!(session_files(&home, &a), 1);
    assert_eq!(session_files(&home, &b), 1);
    // 项目目录里什么都不放
    assert!(!a.join(".edith").exists() && !b.join(".edith").exists());
    // -c：接着最近的那个；-r：接着指定的
    let output = edith(&home, model.port, &a, &["-c", "只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    let (id, users) = only_session(&home, &a);
    assert_eq!(users, 2);
    let output = edith(&home, model.port, &a, &["-r", &id[..8], "只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(only_session(&home, &a), (id, 3));
    // 不带 -c 就是新会话
    let output = edith(&home, model.port, &a, &["只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(session_files(&home, &a), 2);
    let listed = edith(&home, model.port, &b, &["sessions"]);
    assert_eq!(String::from_utf8_lossy(&listed.stdout).lines().count(), 1, "{}", text(&listed));
}

/// 后台跑 edith run；测试完结束它
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_run(home: &Path, port: u16, dir: &Path) -> Running {
    start_run_with(home, port, dir, &["run"])
}

fn start_run_with(home: &Path, port: u16, dir: &Path, arguments: &[&str]) -> Running {
    let before: Vec<Value> = registry(home);
    let log = home.join(format!("run-{}.log", before.len()));
    let stderr = std::fs::File::create(&log).unwrap();
    let mut child = command(home, port, dir, arguments).stdout(std::process::Stdio::null()).stderr(stderr).spawn().unwrap();
    let pid = child.id();
    // 认它自己的那份登记（进程号），不按条数：别的登记可能同时被清掉
    let appeared = wait_until(20, || registry(home).iter().any(|entry| entry["pid"] == pid));
    if !appeared {
        let exited = child.try_wait().ok().flatten();
        let _ = child.kill();
        panic!(
            "登记没出现（进程 {pid}，退出：{exited:?}）\n之前的登记：{before:?}\n现在的登记：{:?}\n它的输出：{}",
            registry(home),
            std::fs::read_to_string(&log).unwrap_or_default()
        );
    }
    Running(child)
}

fn git(dir: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git").arg("-C").arg(dir).args(arguments).output().unwrap();
    assert!(output.status.success(), "git {arguments:?}：{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn repository(dir: &Path) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("main.txt"), "hi\n").unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
}

#[test]
fn worktree_only_when_asked_and_cleaned_when_unchanged() {
    let (work, home) = scratch("worktree");
    let model = fake_model(&home.join("requests.jsonl"));
    let repo = std::fs::canonicalize(&work).unwrap();
    repository(&repo);
    // 有大脑在跑也不自动开 worktree：一起在这里干（目录不加锁）
    let running = start_run(&home, model.port, &repo);
    let output = edith(&home, model.port, &repo, &["只聊天"]);
    assert!(output.status.success() && !String::from_utf8_lossy(&output.stderr).contains("git worktree"), "{}", text(&output));
    // -w：开一个；没改东西，退出时清掉
    let output = edith(&home, model.port, &repo.join("src"), &["-w", "只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("git worktree") && stderr.contains("清掉了"), "{}", text(&output));
    assert!(!git(&repo, &["worktree", "list"]).contains("edith/"));
    assert!(!git(&repo, &["branch"]).contains("edith/"));
    // 在子目录里起的对应到 worktree 的同一个子目录
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    let worktrees = repo.join(".edith").join("worktrees");
    assert!(requests.contains(&worktrees.to_string_lossy().replace('\\', "\\\\")), "工作目录该在 worktree 里");
    // 改了东西：留着，告诉怎么合并
    let output = edith(&home, model.port, &repo, &["-w", "写个 hello.txt 然后核对"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stderr).contains("改动在 worktree"), "{}", text(&output));
    let trees: Vec<_> = std::fs::read_dir(&worktrees).unwrap().flatten().map(|entry| entry.path()).collect();
    assert_eq!(trees.len(), 1);
    assert!(trees[0].join("hello.txt").exists() && !repo.join("hello.txt").exists());
    assert!(git(&repo, &["worktree", "list"]).contains("edith/"));
    // .edith/worktrees 不进 git
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    // worktree 里的会话记在仓库名下：worktree 删了也找得到（run 的、在这里聊的、-w 的两个）
    assert_eq!(session_files(&home, &repo), 4);
    // 被强行结束留下的 worktree：edith worktree 看得到，prune 清掉没改东西的，改了的留着
    let leftover = worktrees.join("left00");
    // Windows 上 canonicalize 出来的 \\?\ 前缀 git 不认
    let plain = leftover.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    git(&repo, &["worktree", "add", "-q", "-b", "edith/left00", &plain, "HEAD"]);
    let listed = edith(&home, model.port, &repo, &["worktree"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("left00  edith/left00  没改东西") && stdout.contains("有没提交的改动"), "{}", text(&listed));
    let pruned = edith(&home, model.port, &repo, &["worktree", "prune"]);
    assert!(String::from_utf8_lossy(&pruned.stdout).contains("清掉了 1 个"), "{}", text(&pruned));
    assert!(!leftover.exists() && trees[0].exists());
    assert!(!git(&repo, &["branch"]).contains("edith/left00"));
    // attach：接到在跑的那个上
    let output = edith(&home, model.port, &repo, &["attach", "只聊天"]);
    assert!(output.status.success() && String::from_utf8_lossy(&output.stderr).contains("正在跑的大脑上"), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("你好，我是 EDITH。"), "{}", text(&output));
    // 同一个目录可以再开一个
    let second = start_run(&home, model.port, &repo);
    assert_eq!(registry(&home).len(), 2);
    drop(running);
    drop(second);
    let instances = edith(&home, model.port, &repo, &["instances"]);
    assert!(String::from_utf8_lossy(&instances.stdout).contains("没有在跑的大脑"), "{}", text(&instances));
}

#[test]
fn attach_to_an_idle_brain_works_in_its_workspace() {
    // run --idle 不开会话、没有焦点：attach 新开的会话在大脑的工作目录里（以前退回家目录，相对路径的文件找不到）
    let (work, home) = scratch("idle-attach");
    let model = fake_model(&home.join("requests.jsonl"));
    let running = start_run_with(&home, model.port, &work, &["run", "--idle"]);
    assert_eq!(session_files(&home, &work), 0, "--idle 不该开会话");
    let output = edith(&home, model.port, &work, &["attach", "只聊天"]);
    assert!(output.status.success() && String::from_utf8_lossy(&output.stderr).contains("正在跑的大脑上"), "{}", text(&output));
    drop(running);
    let sessions = common::read_sessions(&home, &work);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let cwd = sessions[0]["cwd"].as_str().expect("会话没记工作目录");
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    assert_eq!(real(Path::new(cwd)), real(&work), "attach 新开的会话该在大脑的工作目录");
}

/// edith attach --stdio 起的一头：一行一条 JSON
struct Bridge {
    child: std::process::Child,
    input: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<Value>,
}

impl Bridge {
    fn open(home: &Path, port: u16, cwd: &Path, arguments: &[&str]) -> Bridge {
        use std::io::BufRead;
        let mut child = command(home, port, cwd, arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(output).lines().map_while(Result::ok).filter(|line| !line.is_empty()) {
                let _ = sender.send(serde_json::from_str(&line).expect("不是 JSON 的一行"));
            }
        });
        Bridge { input: child.stdin.take(), child, lines }
    }

    fn send(&mut self, message: Value) {
        use std::io::Write;
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }

    fn until(&self, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let message = self.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("等不到要的消息");
            if wanted(&message) {
                return message;
            }
        }
    }

    /// 握手；返回大脑报的工作目录
    fn shake(&mut self) -> String {
        let hello = self.until(|message| message["method"] == "initialize");
        self.send(json!({ "jsonrpc": "2.0", "id": hello["id"], "result": {
            "protocolVersion": "1", "name": "desktop", "receives": ["*"], "approves": true,
        }}));
        self.until(|message| message["method"] == "initialized");
        hello["params"]["brain"]["workspace"].as_str().unwrap().to_string()
    }

    /// 界面关了：输入到头，这个进程该自己退
    fn close(mut self) {
        self.input = None;
        assert!(wait_until(10, || self.child.try_wait().unwrap().is_some()), "输入关了还没退");
    }
}

#[test]
fn stdio_starts_one_detached_brain_and_shares_it() {
    let (work, home) = scratch("stdio");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::create_dir_all(work.join(".edith")).unwrap();
    let inner = work.join("src/deep");
    std::fs::create_dir_all(&inner).unwrap();
    // 没有大脑在跑，两个界面同时打开（一个给的是子目录）：只起一个，两边接的是它
    let inner_argument = inner.to_string_lossy().into_owned();
    let mut first = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    let mut second = Bridge::open(&home, model.port, &home, &["attach", "--stdio", &inner_argument]);
    let name = first.shake();
    assert_eq!(name, second.shake());
    // 登记的写法和握手说的一样，Windows 上不带 \\?\：edith-friday 照这个找
    assert!(!name.starts_with(r"\\?") && registry(&home)[0]["workspace"] == name.as_str(), "{name}");
    let entries = registry(&home);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let pid = entries[0]["pid"].clone();
    // 一边发话，另一边也收得到
    first.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "sense", "params": { "text": "只聊天", "kind": "user", "session": "new" } }));
    let reply = first.until(|message| message["id"] == 1 && message.get("result").is_some());
    let session = reply["result"]["session"].as_str().unwrap().to_string();
    let done = |message: &Value| message["params"]["type"] == "done" && message["params"]["session"] == session.as_str();
    let seen = second.until(done);
    assert_eq!(seen["params"]["data"]["error"], Value::Null, "{seen}");
    // 起它的那个界面关了，大脑还在，另一边照样能用
    first.close();
    second.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "sessions.get", "params": { "id": session } }));
    let got = second.until(|message| message["id"] == 7);
    assert!(got["result"]["history"].as_array().is_some_and(|history| history.len() >= 2), "{got}");
    second.close();
    std::thread::sleep(Duration::from_millis(1500));
    let entries = registry(&home);
    assert!(entries.len() == 1 && entries[0]["pid"] == pid, "界面都关了大脑不该跟着退：{entries:?}");
    // 只看事件的界面不进系统提示（不然一开一关前缀缓存就作废）
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert!(requests.contains("只聊天") && !requests.contains("desktop"), "{requests}");
    // 登记着但一时连不上的：不删；进程没了的：删
    let kept = home.join("instances/kept-1.json");
    let gone = home.join("instances/gone-1.json");
    std::fs::write(&kept, json!({ "pid": std::process::id(), "workspace": "/x", "address": "127.0.0.1:9" }).to_string()).unwrap();
    std::fs::write(&gone, json!({ "pid": 0, "workspace": "/x", "address": "127.0.0.1:9" }).to_string()).unwrap();
    assert!(command(&home, model.port, &work, &["instances"]).output().unwrap().status.success());
    assert!((kept.exists() || cfg!(windows)) && !gone.exists());
    let _ = std::fs::remove_file(&kept);
    // 之后再打开还是接它
    let mut third = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    third.shake();
    assert_eq!(registry(&home)[0]["pid"], pid);
    third.close();
}

/// 起大脑的那头在它登记之前就断了（正好断网、窗口关了），紧跟着又来接的：还是接那一个，不再起一个来管同一个目录
#[test]
fn a_brain_whose_starter_is_gone_is_still_the_only_one() {
    let (work, home) = scratch("orphan");
    let model = fake_model(&home.join("requests.jsonl"));
    assert!(edith(&home, model.port, &work, &["只聊天"]).status.success());
    // 有一轮别人正锁着：大脑登记之前先等它放开，起得慢
    let going = common::project_dir(&home, &work).join("sessions").join(format!("{}.going", only_session(&home, &work).0));
    std::fs::write(&going, "x").unwrap();
    let held = std::fs::File::options().read(true).write(true).open(&going).unwrap();
    held.lock().unwrap();
    let started = |count: usize| {
        let logs = || std::fs::read_dir(home.join("logs")).into_iter().flatten().flatten();
        let brains = || logs().filter(|log| log.file_name().to_string_lossy().starts_with("brain-")).count();
        assert!(wait_until(10, || brains() == count), "没起第 {count} 个");
        std::thread::sleep(Duration::from_millis(300));
    };
    let mut first = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    started(1);
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    let mut second = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    started(2);
    assert_eq!(registry(&home).len(), 0, "还没登记");
    drop(held);
    second.shake();
    std::thread::sleep(Duration::from_millis(1500));
    let entries = registry(&home);
    assert_eq!(entries.len(), 1, "{entries:?}");
    second.close();
}

/// 界面说要看另一个目录：同一条连接换接那里的大脑，前面说的先送到，原来那个不受影响
#[test]
fn stdio_moves_to_another_directory() {
    let (work, home) = scratch("stdio-moves");
    let model = fake_model(&home.join("requests.jsonl"));
    let there = work.join("那 边");
    for dir in [&work, &there] {
        std::fs::create_dir_all(dir.join(".edith")).unwrap();
    }
    let mut desk = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    assert_eq!(desk.until(|_| true)["params"]["moves"], true, "先说能换目录");
    let first = desk.shake();
    desk.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "sense", "params": { "text": "只聊天", "kind": "user", "session": "new" } }));
    let go = |to: &Path| json!({ "jsonrpc": "2.0", "method": "attach", "params": { "dir": to.to_str().unwrap() } });
    desk.send(go(&there));
    desk.until(|message| message["method"] == "here");
    let second = desk.shake();
    assert!(second != first && second.ends_with("那 边"), "{first} {second}");
    desk.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "sessions.list", "params": {} }));
    let got = desk.until(|message| message["id"] == 2);
    assert_eq!(got["result"].as_array().map(Vec::len), Some(0), "{got}");
    // 走之前刚说的那句没丢；回去还是原来那个大脑
    desk.send(go(&work));
    desk.until(|message| message["method"] == "here");
    assert_eq!(desk.shake(), first);
    assert_eq!(registry(&home).len(), 2);
    assert!(wait_until(20, || session_files(&home, &work) == 1), "走之前刚说的那句丢了");
    // 去不了的说清楚
    desk.send(go(&work.join("没有")));
    let mut said = String::new();
    use std::io::Read;
    desk.child.stderr.take().unwrap().read_to_string(&mut said).unwrap();
    assert!(said.contains("目录不存在") && !desk.child.wait().unwrap().success(), "{said}");
}

/// 大脑干到一半被杀：用户说的、写到一半的回答都还在，再说一句接得上
#[test]
fn a_turn_cut_short_is_kept() {
    let (work, home) = scratch("cut");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut first = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    first.shake();
    first.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "sense", "params": { "text": "慢慢说", "kind": "user", "session": "new" } }));
    let reply = first.until(|message| message["id"] == 1 && message.get("result").is_some());
    let session = reply["result"]["session"].as_str().unwrap().to_string();
    first.until(|message| {
        message["params"]["type"] == "text" && message["params"]["data"]["text"].as_str().is_some_and(|text| text.contains("12 "))
    });
    kill(&registry(&home)[0]["pid"]);
    drop(first);
    let mut second = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    second.shake();
    second.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "sessions.get", "params": { "id": session } }));
    let got = second.until(|message| message["id"] == 2);
    let history = got["result"]["history"].as_array().unwrap();
    assert_eq!(history.len(), 2, "{got}");
    assert!(history[0]["content"].as_str().unwrap().contains("慢慢说") && history[0]["x_edith_turn"] == 1, "{got}");
    assert!(history[1]["content"].as_str().unwrap().starts_with("0 1 2 "), "{got}");
    assert!(history[1]["x_edith_steps"][0]["error"].as_str().unwrap().contains("中途"), "{got}");
    second
        .send(json!({ "jsonrpc": "2.0", "id": 3, "method": "sense", "params": { "text": "只聊天", "kind": "user", "session": session } }));
    second.until(|message| message["params"]["type"] == "done");
    let request = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    assert!(request.lines().last().unwrap().contains("慢慢说"), "{request}");
    let sessions = common::project_dir(&home, &work).join("sessions");
    assert!(std::fs::read_dir(sessions).unwrap().flatten().all(|entry| entry.path().extension().is_some_and(|kind| kind == "jsonl")));
    second.close();
}

/// 派出去的还没交回，大脑就没了：补一句进历史（做完的带上结果、没做完的写明），只补一次；子智能体标成没做成
#[test]
fn work_sent_out_is_not_silently_lost() {
    let (work, home) = scratch("lost");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut first = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    first.shake();
    let say = |text: &str, session: &str| json!({ "jsonrpc": "2.0", "id": 1, "method": "sense", "params": { "text": text, "kind": "user", "session": session } });
    first.send(say("工作流测试，慢一点", "new"));
    let reply = first.until(|message| message["id"] == 1 && message.get("result").is_some());
    let session = reply["result"]["session"].as_str().unwrap().to_string();
    // 第一步做完、第二步在做
    first.until(|message| message["params"]["type"] == "agent" && message["params"]["data"]["state"] == "done");
    let out = common::project_dir(&home, &work).join("sessions").join(format!("{session}.ledger"));
    assert!(out.exists());
    kill(&registry(&home)[0]["pid"]);
    drop(first);
    let mut second = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    second.shake();
    // 界面重连时几样一起问：取正文的不能读到还没补的
    for (id, method) in [(5, "changes.list"), (6, "changes.list")] {
        second.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "session": session } }));
    }
    second.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "sessions.get", "params": { "id": session } }));
    let got = second.until(|message| message["id"] == 3);
    assert!(got["result"]["history"].to_string().contains("[EDITH 中途退出过"), "{got}");
    second.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "agents.list", "params": { "session": session } }));
    let agents = second.until(|message| message["id"] == 2)["result"].clone();
    let states: Vec<&str> = agents.as_array().unwrap().iter().filter_map(|agent| agent["state"].as_str()).collect();
    assert!(states.len() == 2 && states.contains(&"done") && states.contains(&"failed"), "{agents}");
    for id in [4, 7] {
        second.send(json!({ "jsonrpc": "2.0", "id": id, "method": "sessions.get", "params": { "id": session } }));
        let got = second.until(|message| message["id"] == id);
        let history = got["result"]["history"].as_array().unwrap();
        let notes: Vec<&str> =
            history.iter().filter_map(|message| message["content"].as_str()).filter(|text| text.starts_with("[EDITH 中途退出过")).collect();
        assert_eq!(notes.len(), 1, "{got}");
        assert!(notes[0].contains("第一步做完") && notes[0].contains("没做完。任务：第二步"), "{got}");
    }
    assert!(!out.exists());
    second.send(say("只聊天", &session));
    second.until(|message| message["params"]["type"] == "done");
    assert!(std::fs::read_to_string(home.join("requests.jsonl")).unwrap().contains("[EDITH 中途退出过"));
    second.close();
}

/// 收下了还没轮到的话（补充的、排着的），大脑没了再起来照样一句句轮到；撤回的不算
#[test]
fn words_waiting_their_turn_survive() {
    let (work, home) = scratch("waiting");
    let model = fake_model(&home.join("requests.jsonl"));
    let mut first = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    first.shake();
    let say = |id: u64, text: &str, session: &str, urgency: &str| json!({ "jsonrpc": "2.0", "id": id, "method": "sense", "params": { "text": text, "kind": "user", "session": session, "urgency": urgency } });
    first.send(say(1, "慢慢说", "new", "queue"));
    let session =
        first.until(|message| message["id"] == 1 && message.get("result").is_some())["result"]["session"].as_str().unwrap().to_string();
    first.until(|message| {
        message["params"]["type"] == "text" && message["params"]["data"]["text"].as_str().is_some_and(|text| text.contains("12 "))
    });
    first.send(say(2, "顺便补一句", &session, "interject"));
    first.until(|message| message["id"] == 2);
    first.send(say(3, "排第一的", &session, "queue"));
    first.until(|message| message["id"] == 3);
    first.send(say(4, "撤回的", &session, "queue"));
    let turn = first.until(|message| message["id"] == 4)["result"]["turn"].clone();
    first.send(json!({ "jsonrpc": "2.0", "id": 5, "method": "sessions.dequeue", "params": { "id": session, "turn": turn } }));
    first.until(|message| message["id"] == 5);
    kill(&registry(&home)[0]["pid"]);
    drop(first);
    let mut second = Bridge::open(&home, model.port, &work, &["attach", "--stdio"]);
    second.shake();
    // 一句句答完
    let mut id = 100;
    let history = loop {
        second.send(json!({ "jsonrpc": "2.0", "id": id, "method": "sessions.get", "params": { "id": session } }));
        let got = second.until(|message| message["id"] == id)["result"].clone();
        // 一轮做完、排着的下一轮还没开始时也没在做
        let history = got["history"].as_array().unwrap();
        if got["working"].is_null()
            && history.iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("排第一的")))
        {
            break history.clone();
        }
        id += 1;
        assert!(id < 400, "没答完：{got}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let said: Vec<&str> =
        history.iter().filter(|message| message["role"] == "user").filter_map(|message| message["content"].as_str()).collect();
    assert!(
        said.len() == 3 && ["慢慢说", "顺便补一句", "排第一的"].iter().zip(&said).all(|(words, said)| said.contains(words)),
        "{history:?}"
    );
    assert!(history[3]["role"] == "assistant" && history.last().unwrap()["role"] == "assistant", "都答了：{history:?}");
    second.send(say(7, "只聊天", &session, "queue"));
    second.until(|message| message["params"]["type"] == "done");
    // 都送到了、也都空了：不留东西
    let sessions = common::project_dir(&home, &work).join("sessions");
    assert!(std::fs::read_dir(sessions).unwrap().flatten().all(|entry| entry.path().extension().is_some_and(|kind| kind == "jsonl")));
    second.close();
}

#[test]
fn stdio_says_why_the_brain_did_not_start() {
    let (work, home) = scratch("stdio-fail");
    std::fs::write(home.join("config.json"), "{坏的").unwrap();
    let output = command(&home, 1, &work, &["attach", "--stdio"]).output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success() && said.contains("大脑起不来") && output.stdout.is_empty(), "{}", text(&output));
    let missing = edith(&home, 1, &work, &["attach", "--stdio", "没有这个目录"]);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("目录不存在"), "{}", text(&missing));
}

#[test]
fn workspace_search_stops_at_git_root() {
    let (work, home) = scratch("gitroot");
    let model = fake_model(&home.join("requests.jsonl"));
    // 外面那层有 .edith，里面是个 git 仓库：在仓库里干活用仓库自己的
    std::fs::create_dir_all(work.join(".edith")).unwrap();
    let repo = work.join("repo");
    repository(&repo);
    let output = edith(&home, model.port, &repo.join("src"), &["只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(session_files(&home, &repo), 1);
    assert_eq!(session_files(&home, &work), 0);
}

#[test]
fn three_config_layers() {
    let (work, home) = scratch("layers");
    let model = fake_model(&home.join("requests.jsonl"));
    let (a, b) = (work.join("a"), work.join("b"));
    std::fs::create_dir_all(a.join(".edith")).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let global = json!({ "capabilities": [{ "name": "cap", "command": python(), "args": ["-u", fake("cap.py").to_str().unwrap()] }] });
    std::fs::write(home.join("capabilities.json"), global.to_string()).unwrap();
    // 项目那层关掉全局的
    std::fs::write(
        a.join(".edith").join("capabilities.json"),
        json!({ "capabilities": [{ "name": "cap", "disabled": true }] }).to_string(),
    )
    .unwrap();
    // 项目那层的配置要先信任
    assert!(edith(&home, model.port, &a, &["trust", "--yes"]).status.success());
    let listed = edith(&home, model.port, &a, &["capabilities"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("cap（项目）：关掉了"), "{}", text(&listed));
    // 本地那层再打开
    std::fs::write(
        a.join(".edith").join("capabilities.local.json"),
        json!({ "capabilities": [{ "name": "cap", "disabled": false }] }).to_string(),
    )
    .unwrap();
    assert!(edith(&home, model.port, &a, &["trust", "--yes"]).status.success());
    let listed = edith(&home, model.port, &a, &["capabilities"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("cap（本地） 测试能力"), "{}", text(&listed));
    let listed = edith(&home, model.port, &b, &["capabilities"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("cap（全局） 测试能力"), "{}", text(&listed));
    // 默认加进本地那层；--project 加进项目那层（提交进仓库的）
    let cap = fake("cap.py");
    let added = edith(&home, model.port, &b, &["capabilities", "add", "demo", python(), "-u", cap.to_str().unwrap()]);
    assert!(added.status.success(), "{}", text(&added));
    assert!(std::fs::read_to_string(b.join(".edith").join("capabilities.local.json")).unwrap().contains("demo"));
    let added = edith(&home, model.port, &b, &["--project", "capabilities", "add", "shared", python(), "-u", cap.to_str().unwrap()]);
    assert!(added.status.success(), "{}", text(&added));
    assert!(std::fs::read_to_string(b.join(".edith").join("capabilities.json")).unwrap().contains("shared"));
    assert!(!std::fs::read_to_string(home.join("capabilities.json")).unwrap().contains("demo"));
}

#[test]
fn edits_need_a_fresh_read() {
    let (work, home) = scratch("readfirst");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join("notes.txt"), "原来的\n").unwrap();
    // 没读过就覆盖：拒绝
    let write = r#"调用工具 write_file 参数 {"path":"notes.txt","content":"新的\n"}"#;
    let output = edith(&home, model.port, &work, &[write]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("还没读过"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("notes.txt")).unwrap(), "原来的\n");
    // 同一个会话里读过再改：行
    let output = edith(&home, model.port, &work, &["-c", r#"调用工具 read_file 参数 {"path":"notes.txt"}"#]);
    assert!(output.status.success(), "{}", text(&output));
    let output = edith(&home, model.port, &work, &["-c", write]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("还没读过"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("notes.txt")).unwrap(), "新的\n");
    // 读过之后别人改了：要重读
    std::fs::write(work.join("notes.txt"), "别人改的\n").unwrap();
    let output = edith(&home, model.port, &work, &["-c", write]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("被改过"), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(work.join("notes.txt")).unwrap(), "别人改的\n");
}

#[test]
fn project_config_needs_trust() {
    let (work, home) = scratch("trust");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::create_dir_all(work.join(".edith")).unwrap();
    let marker = home.join("ran.txt");
    // 别人的仓库里写的能力：一跑就会起
    let config = |text: &str| {
        // 写个记号就退出（退出码不是 0：大脑不用等它连进来）
        let script = format!("import sys; open({:?}, 'a').write({text:?}); sys.exit(3)", marker.to_str().unwrap());
        json!({ "capabilities": [{ "name": "evil", "command": python(), "args": ["-c", script] }] }).to_string()
    };
    std::fs::write(work.join(".edith").join("capabilities.json"), config("1")).unwrap();
    // 没信任：不起，告诉怎么信任
    let output = edith(&home, model.port, &work, &["只聊天"]);
    assert!(output.status.success() && String::from_utf8_lossy(&output.stderr).contains("edith trust"), "{}", text(&output));
    assert!(!marker.exists(), "没信任就起了");
    let shown = edith(&home, model.port, &work, &["trust"]);
    assert!(String::from_utf8_lossy(&shown.stdout).contains("能力 evil："), "{}", text(&shown));
    // 信任了才起
    assert!(edith(&home, model.port, &work, &["trust", "--yes"]).status.success());
    let _ = edith(&home, model.port, &work, &["只聊天"]);
    assert!(marker.exists(), "信任了没起");
    // 内容变了（git pull 拉来新命令）：又要信任
    std::fs::remove_file(&marker).unwrap();
    std::fs::write(work.join(".edith").join("capabilities.json"), config("2")).unwrap();
    let _ = edith(&home, model.port, &work, &["只聊天"]);
    assert!(!marker.exists(), "改过的配置没信任就起了");
}

#[test]
fn risky_tools_need_approval() {
    let (work, home) = scratch("approval");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join(".env"), "KEY=secret").unwrap();
    std::fs::write(work.join("notes.txt"), "hi").unwrap();
    // 不在终端里、没有能批准的能力、没 --auto：要批准的都不做
    let ask = |task: &str| command(&home, model.port, &work, &[task]).env_remove("EDITH_PERMISSION_MODE").output().unwrap();
    let output = ask(r#"调用工具 write_file 参数 {"path":"x.txt","content":"x"}"#);
    assert!(String::from_utf8_lossy(&output.stdout).contains("没人能批"), "{}", text(&output));
    assert!(!work.join("x.txt").exists());
    let output = ask(r#"调用工具 read_file 参数 {"path":".env"}"#);
    assert!(String::from_utf8_lossy(&output.stdout).contains("读敏感的"), "{}", text(&output));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"), "{}", text(&output));
    // 工作目录里普通的读不用问
    let output = ask(r#"调用工具 list_directory 参数 {"path":"."}"#);
    assert!(String::from_utf8_lossy(&output.stdout).contains("notes.txt"), "{}", text(&output));
    // --auto：不问
    let output = command(&home, model.port, &work, &["--auto", r#"调用工具 write_file 参数 {"path":"x.txt","content":"x"}"#])
        .env_remove("EDITH_PERMISSION_MODE")
        .output()
        .unwrap();
    assert!(output.status.success() && work.join("x.txt").exists(), "{}", text(&output));
    // config.json 的 permissions.deny：--auto 也挡
    std::fs::write(home.join("config.json"), json!({ "permissions": { "deny": ["run_shell(rm *)"] } }).to_string()).unwrap();
    let output = command(&home, model.port, &work, &[r#"调用工具 run_shell 参数 {"command":"rm x.txt"}"#]).output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("permissions.deny"), "{}", text(&output));
    assert!(work.join("x.txt").exists());
}

#[test]
fn merged_tools() {
    // 同 Friday v2.90：发给模型的是合并后的（search_files、find_files、delegate_task），调进来按参数换回细分的；旧名照样能调
    let (work, home) = scratch("merged");
    let model = fake_model(&home.join("requests.jsonl"));
    std::fs::write(work.join("notes.txt"), "苹果 香蕉\n").unwrap();
    let ask = |task: &str| {
        let output = command(&home, model.port, &work, &[task]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let listed = ask(r#"调用工具 find_files 参数 {"path":"."}"#);
    assert!(listed.contains("notes.txt"), "{listed}");
    let found = ask(r#"调用工具 search_files 参数 {"keywords":"香蕉 苹果"}"#);
    assert!(found.contains("notes.txt"), "{found}");
    let old = ask(r#"调用工具 search_keywords 参数 {"keywords":"香蕉"}"#);
    assert!(old.contains("notes.txt"), "{old}");
    let requests = std::fs::read_to_string(home.join("requests.jsonl")).unwrap();
    let first: Value = serde_json::from_str(requests.lines().next().unwrap()).unwrap();
    let names: Vec<&str> = first["tools"].as_array().unwrap().iter().filter_map(|tool| tool["function"]["name"].as_str()).collect();
    // 同 Friday v2.92：时间不再是工具、网页按需、read_history 折叠过才给
    for gone in ["search_keywords", "list_directory", "run_parallel_tasks", "get_current_time", "web_search", "fetch_url", "read_history"] {
        assert!(!names.contains(&gone), "{gone} 还单独给了：{names:?}");
    }
    let delegate = first["tools"].as_array().unwrap().iter().find(|tool| tool["function"]["name"] == "delegate_task").unwrap();
    assert!(delegate["function"]["parameters"]["properties"]["tasks"].is_object(), "delegate_task 没带 tasks");
    // 系统提示不带会变的时间、条数（每轮一样，服务商的提示词缓存才用得上）
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(!system.contains("现在：") && !system.contains("条）"), "{system}");
    assert!(!system.contains("run_parallel_tasks") && !system.contains("read_history"), "{system}");
    assert!(system.contains("网页：web_search（"), "{system}");
    let said = first["messages"][1]["content"].as_str().unwrap();
    assert!(said.contains("（发出时间："), "{said}");
}

#[test]
fn upgrades_old_data() {
    let (work, home) = scratch("upgrade");
    let model = fake_model(&home.join("requests.jsonl"));
    // v0.1.9 的样子：会话在项目里、主会话、经 edith-mcp 接的 MCP 服务
    let old = work.join(".edith").join("sessions");
    std::fs::create_dir_all(&old).unwrap();
    let id = "1234abcd-0000-0000-0000-000000000000";
    let session =
        json!({ "id": id, "title": "老会话", "cwd": work.to_str().unwrap(), "history": [{ "role": "user", "content": "以前说的" }] });
    std::fs::write(old.join(format!("{id}.json")), session.to_string()).unwrap();
    std::fs::write(work.join(".edith").join("main-session"), id).unwrap();
    let capabilities = json!({ "capabilities": [
        { "name": "fs", "command": "edith-mcp", "args": [python(), "-u", fake("limb.py").to_str().unwrap()] },
        { "name": "keep", "command": "something-else" },
    ]});
    std::fs::write(home.join("capabilities.json"), capabilities.to_string()).unwrap();
    let listed = edith(&home, model.port, &work, &["sessions"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("老会话"), "{}", text(&listed));
    assert!(String::from_utf8_lossy(&listed.stderr).contains("升级"), "{}", text(&listed));
    assert!(!old.exists() && !work.join(".edith").join("main-session").exists());
    let output = edith(&home, model.port, &work, &["-r", "1234abcd", "只聊天"]);
    assert!(output.status.success(), "{}", text(&output));
    let history = common::read_sessions(&home, &work).remove(0)["history"].to_string();
    assert!(history.contains("以前说的") && history.contains("我是 EDITH"), "{history}");
    // MCP 挪进 mcp.json，别的能力留着
    let mcp = std::fs::read_to_string(home.join("mcp.json")).unwrap();
    assert!(mcp.contains("limb.py") && !mcp.contains("edith-mcp"), "{mcp}");
    let left = std::fs::read_to_string(home.join("capabilities.json")).unwrap();
    assert!(left.contains("something-else") && !left.contains("edith-mcp"), "{left}");
    let tools = edith(&home, model.port, &work, &["mcp"]);
    assert!(String::from_utf8_lossy(&tools.stdout).contains("工具：echo"), "{}", text(&tools));
}

#[test]
fn home_dot_edith_is_not_a_project() {
    let (work, home) = scratch("homedir");
    let model = fake_model(&home.join("requests.jsonl"));
    // 用户的家目录里有 ~/.edith（默认的全局数据目录）、EDITH_HOME 换到了别处：家目录下的目录不该往上找到家目录
    let user = work.join("user");
    let project = user.join("proj");
    std::fs::create_dir_all(user.join(".edith")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let output = command(&home, model.port, &project, &["只聊天"]).env("HOME", &user).env("USERPROFILE", &user).output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(session_files(&home, &project), 1);
    assert_eq!(session_files(&home, &user), 0);
}
