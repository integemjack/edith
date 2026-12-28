//! 会话改动（同 Friday 的 SessionChanges，存的格式一样，Friday 仓库 qt/docs/FILES.md §5）：这段会话（含它派的子智能体）
//! 第一次动一个文件之前的样子是基线；列出净改动（改了又改回去的不算）、看改动（基线对现在）、撤销（改回基线，新建的删掉）。
//!
//! 基线在 `<项目数据目录>/changes/<会话 id>/`：`index.json` = `{next, files:[{path, existed, blob?, after?, mixed?}]}`，`blobs/<n>` 是原文。
//! after 是这段会话最后一次动完的样子（也在 blobs 里，0 是删掉了）：和现在的不一样，就是人或别的会话后来又改过——那几处不算这段会话的，
//! 撤销时留着。两边改到同一处分不开的（mixed）不撤，要 force 才整份换回去。
//! - write_file / edit_file 写之前记（tools.rs）；
//! - run_shell 执行前后各看一遍（friday-core 的 file_changes）：新建的记「原来没有」，改的、删的拿执行前的行指纹到 git 里找
//!   `HEAD:./<名>`、`:./<名>`（暂存区）对得上的那一版；没提交的和命令里点名的，开跑之前先留一份（spare）。都没有的只知道改过
//!   （known = false，撤不了）。
//!
//! 超过 1 MB 的不存原文；一段会话最多 1000 个文件；一次命令最多到 git 里查 20 个。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::Duration;

use friday_core::file_changes::{Changed, Kind};
use friday_core::{launch, line_diff};
use serde_json::{Value, json};

use crate::home;

const MAX_BLOB: u64 = 1 << 20;
const MAX_FILES: usize = 1000;
const MAX_GIT_LOOKUPS: usize = 20;
/// 命令开跑前先留的原文最多留多少、等 git 说哪些没提交最多等多久
const MAX_SPARE: usize = 16 << 20;
const STATUS_WAIT: Duration = Duration::from_millis(800);

/// 改基线的一次一个（几个子智能体同时写）
static LOCK: Mutex<()> = Mutex::new(());

/// 这个项目的基线放在哪（测试里换成临时目录）
fn base() -> PathBuf {
    home::project_dir().join("changes")
}

/// 一段会话的基线目录
#[derive(Clone)]
struct Store(PathBuf);

impl Store {
    fn of(session: &str) -> Store {
        Store(base().join(session.to_lowercase()))
    }

    fn read(&self) -> Value {
        home::read_json(&self.0.join("index.json")).unwrap_or_else(|| json!({ "next": 1, "files": [] }))
    }

    fn write(&self, index: &Value) {
        let _ = std::fs::create_dir_all(&self.0);
        let _ = home::write_json(&self.0.join("index.json"), index);
    }

    fn blob(&self, n: u64) -> PathBuf {
        self.0.join("blobs").join(n.to_string())
    }
}

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

fn entry<'a>(index: &'a Value, path: &str) -> Option<&'a Value> {
    index["files"].as_array()?.iter().find(|file| file["path"].as_str().is_some_and(|known| same_path(known, path)))
}

/// 记一个文件的基线（已经记过的不动：基线是第一次动它之前的样子）。content：原文（None：原来没有；Some(None)：有，但不知道内容）
fn note(store: &Store, path: &str, content: Option<Option<Vec<u8>>>) {
    let mut index = store.read();
    if entry(&index, path).is_some() || index["files"].as_array().map_or(0, Vec::len) >= MAX_FILES {
        return;
    }
    let mut file = json!({ "path": path, "existed": content.is_some() });
    if let Some(Some(bytes)) = content
        && (bytes.len() as u64) <= MAX_BLOB
    {
        let next = index["next"].as_u64().unwrap_or(1);
        let _ = std::fs::create_dir_all(store.0.join("blobs"));
        if std::fs::write(store.blob(next), &bytes).is_ok() {
            file["blob"] = json!(next);
            index["next"] = json!(next + 1);
        }
    }
    if !index["files"].is_array() {
        index["files"] = json!([]);
    }
    index["files"].as_array_mut().unwrap().push(file);
    store.write(&index);
}

/// write_file / edit_file 写之前（path：绝对路径，/ 分隔）
pub fn before_write(session: &str, path: &str) {
    if !session.is_empty() {
        note_write(&Store::of(session), path);
    }
}

/// write_file / edit_file 写完
pub fn after_write(session: &str, path: &str) {
    if !session.is_empty() {
        let _guard = LOCK.lock().unwrap();
        left(&Store::of(session), Some(path));
    }
}

/// run_shell 开跑之前
pub fn before_shell(session: &str) {
    if !session.is_empty() {
        let _guard = LOCK.lock().unwrap();
        settle(&Store::of(session), None);
    }
}

/// 命令开跑之前先留的原文：没提交的（git 里没有这一版）、命令里点名的
#[derive(Default)]
pub struct Spare(Vec<(String, Vec<u8>)>);

impl Spare {
    /// before：执行前每行的指纹（二进制的没有），对不上的是留了以后别人又写过
    fn of(&self, path: &str, before: &Option<Vec<u64>>) -> Option<Vec<u8>> {
        let (_, bytes) = self.0.iter().find(|(known, _)| same_path(known, path))?;
        let fits = before.as_ref().is_none_or(|before| text(bytes).is_some_and(|text| line_diff::line_hashes(&text) == *before));
        fits.then(|| bytes.clone())
    }
}

/// run_shell 开跑之前。working、also（另外加的目录）、home 用 / 分隔
pub fn spare(command: &str, working: &str, also: &[String], home: &str) -> Spare {
    let mut paths = friday_core::file_changes::mentioned_paths(command, working, home);
    for dir in [working].into_iter().chain(also.iter().map(String::as_str)) {
        paths.extend(uncommitted(dir));
    }
    let (mut kept, mut total) = (Spare::default(), 0);
    for path in paths {
        let size = std::fs::metadata(&path).ok().filter(|meta| meta.is_file()).map(|meta| meta.len());
        if kept.0.len() < MAX_FILES
            && size.is_some_and(|size| size <= MAX_BLOB && total + size as usize <= MAX_SPARE)
            && !kept.0.iter().any(|(known, _)| same_path(known, &path))
            && let Ok(bytes) = std::fs::read(&path)
        {
            total += bytes.len();
            kept.0.push((path, bytes));
        }
    }
    kept
}

/// 这个目录里没提交的文件（不算忽略的）。仓库太大、git 半天说不出来的不等，以后也不再问
fn uncommitted(working: &str) -> Vec<String> {
    static SLOW: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
    let Some(root) = Path::new(working).ancestors().find(|dir| dir.join(".git").exists()) else { return Vec::new() };
    if SLOW.lock().unwrap().contains(working) {
        return Vec::new();
    }
    let mut git = std::process::Command::new("git");
    // fsmonitor 能配成一条命令：仓库里带来的配置不让它跑
    git.args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C", working, "status", "--porcelain", "-z", "-uall", "--", "."]);
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || tell.send(launch::output(&mut git)));
    let output = match told.recv_timeout(STATUS_WAIT) {
        Ok(Ok(output)) => output.stdout,
        Ok(Err(_)) => return Vec::new(),
        Err(_) => {
            SLOW.lock().unwrap().insert(working.into());
            return Vec::new();
        }
    };
    let root = root.to_string_lossy().replace('\\', "/");
    let (listed, mut out) = (String::from_utf8_lossy(&output).into_owned(), Vec::new());
    let mut items = listed.split('\0');
    while let Some(item) = items.next() {
        let (Some(state), Some(name)) = (item.get(..2), item.get(3..)) else { continue };
        out.push(format!("{}/{name}", root.trim_end_matches('/')));
        // 改名的后面跟着原来的名字
        if state.contains(['R', 'C']) {
            items.next();
        }
    }
    out
}

fn note_write(store: &Store, path: &str) {
    let _guard = LOCK.lock().unwrap();
    settle(store, Some(path));
    let target = Path::new(path);
    let content = if target.is_file() {
        let size = std::fs::metadata(target).map(|meta| meta.len()).unwrap_or(0);
        Some(if size <= MAX_BLOB { std::fs::read(target).ok() } else { None })
    } else {
        None
    };
    note(store, path, content);
}

/// git 仓库里这个文件 HEAD / 暂存区里每行指纹对得上 before 的那一版
fn from_git(path: &str, before: &[u64]) -> Option<Vec<u8>> {
    let file = Path::new(path);
    let mut dir = file.parent()?;
    let repo = loop {
        if dir.join(".git").exists() {
            break dir;
        }
        dir = dir.parent()?;
    };
    let relative = file.strip_prefix(repo).ok()?.to_string_lossy().replace('\\', "/");
    for spec in [format!("HEAD:./{relative}"), format!(":./{relative}")] {
        let output = launch::output(std::process::Command::new("git").arg("-C").arg(repo).args(["show", &spec])).ok()?;
        if output.status.success()
            && let Some(text) = text(&output.stdout)
            && line_diff::line_hashes(&text) == before
        {
            return Some(output.stdout);
        }
    }
    None
}

/// run_shell 跑完：命令动了的文件记基线
pub fn note_shell(session: &str, changed: &[Changed], spare: &Spare) {
    if !session.is_empty() {
        let store = Store::of(session);
        note_changed(&store, changed, spare);
        let _guard = LOCK.lock().unwrap();
        left(&store, None);
    }
}

fn note_changed(store: &Store, changed: &[Changed], spare: &Spare) {
    let _guard = LOCK.lock().unwrap();
    let index = store.read();
    let mut lookups = 0;
    for file in changed {
        if entry(&index, &file.path).is_some() {
            continue;
        }
        let content = match file.kind {
            Kind::Created => None,
            Kind::Modified | Kind::Deleted => {
                let found = spare.of(&file.path, &file.before);
                Some(found.or_else(|| {
                    let before = file.before.as_ref().filter(|_| lookups < MAX_GIT_LOOKUPS)?;
                    lookups += 1;
                    from_git(&file.path, before)
                }))
            }
        };
        note(store, &file.path, content);
    }
}

/// 基线：(原来有没有, 原文——不知道的是 None, 别人后来也改了同一处、分不开)。别人后来改的已经并进去了
fn baseline(store: &Store, file: &Value, now: &Option<Vec<u8>>) -> (bool, Option<Vec<u8>>, bool) {
    let existed = file["existed"].as_bool().unwrap_or(true);
    let blob = file["blob"].as_u64().and_then(|blob| std::fs::read(store.blob(blob)).ok());
    if existed && blob.is_none() {
        return (true, None, false);
    }
    let mixed = file["mixed"] == true;
    match without(store, file, &blob, now) {
        Some(old) if !mixed => (old.is_some(), Some(old.unwrap_or_default()), false),
        // 已经和原来一样了，没什么分不开的
        found => (existed, Some(blob.clone().unwrap_or_default()), (mixed || found.is_none()) && *now != blob),
    }
}

/// 现在的样子去掉这段会话改的（None：分不开）。old：第一次动它之前的；里外都是 None 的是没有这个文件
fn without(store: &Store, file: &Value, old: &Option<Vec<u8>>, now: &Option<Vec<u8>>) -> Option<Option<Vec<u8>>> {
    let left = match file["after"].as_u64() {
        Some(0) => None,
        // 以前的没记过：都算这段会话的
        Some(n) => Some(std::fs::read(store.blob(n)).ok()?),
        None => return Some(old.clone()),
    };
    match (old, &left, now) {
        _ if left == *now || old == now => Some(old.clone()),
        _ if left == *old => Some(now.clone()),
        (Some(old), Some(left), Some(now)) => merge(left, now, old).map(Some),
        _ => None,
    }
}

/// 从 base 出发两边各改各的，合在一起；改到同一处（挨着也算）的合不了
fn merge(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let split = |text: &[u8]| text.split_inclusive(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect::<Vec<_>>();
    let hashes =
        |lines: &[Vec<u8>]| lines.iter().map(|line| BuildHasherDefault::<DefaultHasher>::default().hash_one(line)).collect::<Vec<u64>>();
    let base = split(base);
    // 改了哪几段：base 里的从哪到哪，换成了什么
    let edits = |other: &[u8]| {
        let other = split(other);
        let (mut found, mut at, mut to): (Vec<(usize, usize, Vec<u8>)>, _, _) = (Vec::new(), 0, 0);
        let mut open = false;
        for op in line_diff::script(&hashes(&base), &hashes(&other)) {
            if op.name() == "same" {
                (at, to, open) = (at + 1, to + 1, false);
                continue;
            }
            if !std::mem::replace(&mut open, true) {
                found.push((at, at, Vec::new()));
            }
            let edit = found.last_mut().unwrap();
            if op.name() == "removed" {
                at += 1;
                edit.1 = at;
            } else {
                edit.2.extend(&other[to]);
                to += 1;
            }
        }
        found
    };
    let mut all = edits(ours);
    for edit in edits(theirs) {
        if !all.contains(&edit) {
            if all.iter().any(|other| edit.0 <= other.1 && other.0 <= edit.1) {
                return None;
            }
            all.push(edit);
        }
    }
    all.sort();
    let (mut merged, mut at) = (Vec::new(), 0);
    for (from, to, text) in all {
        merged.extend(base[at..from].concat());
        merged.extend(text);
        at = to;
    }
    merged.extend(base[at..].concat());
    Some(merged)
}

/// 这段会话动手之前：别人在它上次动完以后改的并进基线（分不开的记下），以后撤销不会带掉。path：只看这一个，不给看全部
fn settle(store: &Store, path: Option<&str>) {
    let mut index = store.read();
    let mut files = index["files"].take();
    let mut moved = false;
    for file in files.as_array_mut().into_iter().flatten().filter(|file| path.is_none_or(|path| same_path(path, text_of(file)))) {
        let now = current(text_of(file));
        let old = file["blob"].as_u64().and_then(|blob| std::fs::read(store.blob(blob)).ok());
        if file["existed"] == true && old.is_none() {
            continue;
        }
        match without(store, file, &old, &now) {
            Some(known) if known != old => {
                file["existed"] = json!(known.is_some());
                put(store, &mut index, file, "blob", known.as_deref());
                moved = true;
            }
            None => (file["mixed"], moved) = (json!(true), true),
            _ => {}
        }
    }
    index["files"] = files;
    if moved {
        store.write(&index);
    }
}

/// 动完了：记下现在的样子
fn left(store: &Store, path: Option<&str>) {
    let mut index = store.read();
    let mut files = index["files"].take();
    for file in files.as_array_mut().into_iter().flatten().filter(|file| path.is_none_or(|path| same_path(path, text_of(file)))) {
        let now = current(text_of(file));
        put(store, &mut index, file, "after", now.as_deref());
    }
    let any = files.as_array().is_some_and(|files| !files.is_empty());
    index["files"] = files;
    if any {
        store.write(&index);
    }
}

fn text_of(file: &Value) -> &str {
    file["path"].as_str().unwrap_or("")
}

/// 一份内容存进 blobs，号记在 file[key]：没有内容的 blob 去掉、after 记 0；太大、存不了的不记
fn put(store: &Store, index: &mut Value, file: &mut Value, key: &str, content: Option<&[u8]>) {
    let had = file[key].as_u64().filter(|n| *n > 0);
    let n = match content {
        None if key == "after" => Some(0),
        Some(bytes) if bytes.len() as u64 <= MAX_BLOB => {
            if had.is_some_and(|n| std::fs::read(store.blob(n)).is_ok_and(|kept| kept == bytes)) {
                return;
            }
            let next = index["next"].as_u64().unwrap_or(1);
            let _ = std::fs::create_dir_all(store.0.join("blobs"));
            let stored = std::fs::write(store.blob(next), bytes).is_ok();
            index["next"] = json!(next + 1);
            stored.then_some(next)
        }
        _ => None,
    };
    if let Some(had) = had {
        let _ = std::fs::remove_file(store.blob(had));
    }
    match n {
        Some(n) => file[key] = json!(n),
        None => _ = file.as_object_mut().unwrap().remove(key),
    }
}

fn current(path: &str) -> Option<Vec<u8>> {
    let target = Path::new(path);
    target.is_file().then(|| std::fs::read(target).ok()).flatten()
}

fn text(bytes: &[u8]) -> Option<String> {
    crate::charset::decode(bytes).map(|found| found.0).filter(|text| !text.contains('\0'))
}

/// 这段会话改了哪些文件（净改动）：[{path, status A / M / D, known, text, added, removed}]，不知道的增删是 -1
pub fn list(session: &str) -> Value {
    list_in(&Store::of(session))
}

fn list_in(store: &Store) -> Value {
    let index = store.read();
    let mut files = Vec::new();
    for file in index["files"].as_array().into_iter().flatten() {
        let path = file["path"].as_str().unwrap_or("");
        let now = current(path);
        let (existed, old, _) = baseline(store, file, &now);
        let status = match (existed, now.is_some()) {
            (false, false) => continue,
            (false, true) => "A",
            (true, false) => "D",
            (true, true) => "M",
        };
        // 改了又改回去的不算
        if status == "M"
            && let (Some(old), Some(now)) = (&old, &now)
            && old == now
        {
            continue;
        }
        let known = old.is_some();
        let old_text = old.as_deref().map(text);
        let new_text = now.as_deref().map(text);
        let is_text = old_text.as_ref().is_none_or(Option::is_some) && new_text.as_ref().is_none_or(Option::is_some);
        let (added, removed) = match (known, is_text) {
            (true, true) => {
                let counts = line_diff::count_text(&old_text.flatten().unwrap_or_default(), &new_text.flatten().unwrap_or_default());
                (counts.added as i64, counts.removed as i64)
            }
            _ => (-1, -1),
        };
        files.push(json!({ "path": path, "status": status, "known": known, "text": is_text, "added": added, "removed": removed }));
    }
    json!({ "files": files })
}

/// 一个文件的改动：基线和现在的全文（各最多 1 MB），逐行对比由界面做
pub fn diff(session: &str, path: &str) -> Result<Value, String> {
    diff_in(&Store::of(session), path)
}

fn diff_in(store: &Store, path: &str) -> Result<Value, String> {
    let index = store.read();
    let file = entry(&index, path).ok_or_else(|| format!("这段会话没动过 {path}"))?;
    let now = current(path);
    let (existed, old, _) = baseline(store, file, &now);
    let status = match (existed, now.is_some()) {
        (false, _) => "A",
        (true, false) => "D",
        (true, true) => "M",
    };
    let too_large =
        old.as_ref().is_some_and(|bytes| bytes.len() as u64 > MAX_BLOB) || now.as_ref().is_some_and(|bytes| bytes.len() as u64 > MAX_BLOB);
    let old_text = old.as_deref().and_then(text);
    let new_text = now.as_deref().and_then(text);
    let binary = (old.is_some() && old_text.is_none()) || (now.is_some() && new_text.is_none());
    let mut result = json!({ "path": path, "status": status, "known": old.is_some(), "binary": binary, "tooLarge": too_large });
    if !binary && !too_large {
        result["old"] = json!(old_text.unwrap_or_default());
        result["new"] = json!(new_text.unwrap_or_default());
    }
    Ok(result)
}

/// 撤销：改回基线（这段会话新建的删掉），别人后来改的留着。path：只撤这一个，不给撤全部；撤不了的（不知道原文）列在 failed 里，
/// 别人后来也改了同一处的带 `mixed: true`，force 才整份换回去
pub fn revert(session: &str, path: Option<&str>, force: bool) -> Value {
    revert_in(&Store::of(session), path, force)
}

fn revert_in(store: &Store, path: Option<&str>, force: bool) -> Value {
    let _guard = LOCK.lock().unwrap();
    let index = store.read();
    let mut undone = Vec::new();
    let mut failed = Vec::new();
    for file in index["files"].as_array().into_iter().flatten() {
        let target = file["path"].as_str().unwrap_or("");
        if path.is_some_and(|wanted| !same_path(wanted, target)) {
            continue;
        }
        let now = current(target);
        let (existed, old, mixed) = baseline(store, file, &now);
        if mixed && !force {
            failed.push(json!({ "path": target, "error": "后来别处也改了同一段，撤了那些也会没", "mixed": true }));
            continue;
        }
        let outcome = match (existed, old) {
            // 没动过、已经是原来的样子
            (existed, Some(old)) if now == existed.then_some(old.clone()) => Ok(()),
            (false, _) => match std::fs::remove_file(target) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
                _ => Ok(()),
            },
            (true, Some(bytes)) => Path::new(target)
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|_| std::fs::write(target, bytes))
                .map_err(|error| error.to_string()),
            (true, None) => Err("不知道原来的样子（命令改的、git 里没找到，或超过 1 MB）".into()),
        };
        match outcome {
            Err(error) => failed.push(json!({ "path": target, "error": error })),
            Ok(()) => undone.push(target.to_string()),
        }
    }
    // 撤完就是现在这样：从这里起又是干净的
    let mut index = store.read();
    let mut files = index["files"].take();
    for file in files.as_array_mut().into_iter().flatten().filter(|file| undone.iter().any(|path| path == text_of(file))) {
        let now = current(text_of(file));
        file.as_object_mut().unwrap().remove("mixed");
        file["existed"] = json!(now.is_some());
        put(store, &mut index, file, "blob", now.as_deref());
        put(store, &mut index, file, "after", now.as_deref());
    }
    index["files"] = files;
    store.write(&index);
    if let Some(wanted) = path
        && entry(&index, wanted).is_none()
    {
        failed.push(json!({ "path": wanted, "error": "这段会话没动过它" }));
    }
    json!({ "failed": failed })
}

/// 带到别处的（carry.rs）：root 下面动过的，`[{path 相对路径, existed, blob?}]`
pub fn records(session: &str, root: &str) -> Vec<Value> {
    let root = format!("{}/", root.replace('\\', "/").trim_end_matches('/'));
    let index = Store::of(session).read();
    let inside = |file: &Value| {
        let path = file["path"].as_str()?.replace('\\', "/");
        let mut file = file.clone();
        file["path"] = json!(path.strip_prefix(&root)?);
        file.as_object_mut()?.retain(|key, _| ["path", "existed", "blob"].contains(&key.as_str()));
        Some(file)
    };
    index["files"].as_array().into_iter().flatten().filter_map(inside).collect()
}

/// 一份原文在哪
pub fn original(session: &str, n: &str) -> PathBuf {
    Store::of(session).0.join("blobs").join(n)
}

/// 别处带来的一条：这里记过的不动（基线是第一次动它之前的样子）。content 同 note
pub fn adopt(session: &str, path: &str, content: Option<Option<Vec<u8>>>) {
    let _guard = LOCK.lock().unwrap();
    note(&Store::of(session), path, content);
}

pub fn recorded(session: &str, path: &str) -> bool {
    entry(&Store::of(session).read(), path).is_some()
}

/// 工作目录从 from 改到了 to：记的路径跟着改
pub fn rebase(from: &str, to: &str) {
    let _guard = LOCK.lock().unwrap();
    for session in std::fs::read_dir(base()).into_iter().flatten().flatten() {
        let store = Store(session.path());
        let mut index = store.read();
        let mut moved = false;
        for file in index["files"].as_array_mut().into_iter().flatten() {
            if let Some(path) = file["path"].as_str().and_then(|path| crate::moved::within(path, from, to)) {
                (file["path"], moved) = (json!(path), true);
            }
        }
        if moved {
            store.write(&index);
        }
    }
}

/// 删会话时：基线不要了
pub fn remove(session: &str) {
    let _ = std::fs::remove_dir_all(&Store::of(session).0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_lists_and_reverts() {
        let home = std::env::temp_dir().join(format!("edith-changes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let store = Store(home.join("changes").join("s1"));
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let slash = |name: &str| work.join(name).to_string_lossy().replace('\\', "/");
        std::fs::write(work.join("a.txt"), "1\n2\n").unwrap();
        // 改 a、新建 b；改两次基线还是第一次之前的
        note_write(&store, &slash("a.txt"));
        std::fs::write(work.join("a.txt"), "1\n3\n4\n").unwrap();
        note_write(&store, &slash("a.txt"));
        std::fs::write(work.join("a.txt"), "1\n3\n4\n5\n").unwrap();
        note_write(&store, &slash("b.txt"));
        std::fs::write(work.join("b.txt"), "x\n").unwrap();
        // 命令删了 c（不在 git 里：只知道删了）
        note_changed(&store, &[Changed { path: slash("c.txt"), kind: Kind::Deleted, before: Some(vec![1]) }], &Spare::default());
        let files = list_in(&store)["files"].as_array().unwrap().clone();
        let find = |name: &str| files.iter().find(|file| file["path"].as_str().unwrap().ends_with(name)).cloned().unwrap();
        assert_eq!(
            (find("a.txt")["status"].as_str(), find("a.txt")["added"].as_i64(), find("a.txt")["removed"].as_i64()),
            (Some("M"), Some(3), Some(1))
        );
        assert_eq!((find("b.txt")["status"].as_str(), find("b.txt")["added"].as_i64()), (Some("A"), Some(1)));
        assert_eq!((find("c.txt")["status"].as_str(), find("c.txt")["known"].as_bool()), (Some("D"), Some(false)));
        let shown = diff_in(&store, &slash("a.txt")).unwrap();
        assert_eq!((shown["old"].as_str(), shown["new"].as_str()), (Some("1\n2\n"), Some("1\n3\n4\n5\n")));
        // 撤销全部：a 改回去、b 删掉、c 撤不了
        let reverted = revert_in(&store, None, false);
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "1\n2\n");
        assert!(!work.join("b.txt").exists());
        assert_eq!(reverted["failed"].as_array().unwrap().len(), 1);
        // 改回去了：净改动里没有了（只剩撤不了的 c）
        assert_eq!(list_in(&store)["files"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 命令改了没提交的、git 不管的、不在 git 里但点了名的：改之前的样子都在
    #[test]
    fn keeps_what_git_does_not_have() {
        let home = std::env::temp_dir().join(format!("edith-spare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let work = home.join("work");
        std::fs::create_dir_all(work.join("子 目录")).unwrap();
        let slash = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let git = |arguments: &[&str]| {
            let done = std::process::Command::new("git").arg("-C").arg(&work).args(arguments).output().unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        };
        git(&["init", "-q"]);
        // 仓库的配置里带着命令：不能跑
        git(&["config", "core.fsmonitor", "touch ran; false"]);
        let names = ["改过.txt", "子 目录/新的.txt", "没动过.txt", "../外面.txt"];
        std::fs::write(work.join(names[0]), "1\n").unwrap();
        std::fs::write(work.join(names[2]), "1\n").unwrap();
        git(&["-c", "core.fsmonitor=false", "add", "."]);
        git(&["-c", "core.fsmonitor=false", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
        for (n, name) in names.iter().enumerate().filter(|(n, _)| *n != 2) {
            std::fs::write(work.join(name), format!("1\n没提交 {n}\n")).unwrap();
        }
        let was = names.map(|name| std::fs::read_to_string(work.join(name)).unwrap());
        let kept = spare("sed -i s/1/2/ ../外面.txt", &slash(&work), &[], &slash(&home));
        assert_eq!(kept.0.len(), 3);
        assert!(!work.join("ran").exists());
        // 留了以后又被别人写过的（指纹对不上）不用
        assert!(kept.of(&slash(&work.join(names[0])), &Some(vec![1])).is_none());
        let changed = names.map(|name| {
            let path = home.join("work").join(name);
            let path = if let Some(name) = name.strip_prefix("../") { home.join(name) } else { path };
            let before = line_diff::line_hashes(&std::fs::read_to_string(&path).unwrap());
            std::fs::write(&path, "命令写的\n").unwrap();
            Changed { path: slash(&path), kind: Kind::Modified, before: Some(before) }
        });
        let store = Store(home.join("changes").join("s1"));
        note_changed(&store, &changed, &kept);
        for (change, was) in changed.iter().zip(&was) {
            let shown = diff_in(&store, &change.path).unwrap();
            assert_eq!((shown["old"].as_str(), shown["new"].as_str()), (Some(was.as_str()), Some("命令写的\n")), "{shown}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 这段会话改过以后，别人又改了：撤的时候别人的留着，分不开的不撤
    #[test]
    fn undoing_keeps_what_others_changed() {
        let home = std::env::temp_dir().join(format!("edith-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).unwrap();
        let file = home.join("work/a.txt");
        let path = file.to_string_lossy().replace('\\', "/");
        let (read, write) = (|| std::fs::read_to_string(&file).unwrap_or_default(), |text: &str| std::fs::write(&file, text).unwrap());
        let mut n = 0;
        let mut fresh = |text: Option<&str>| {
            n += 1;
            let _ = std::fs::remove_file(&file);
            if let Some(text) = text {
                write(text);
            }
            Store(home.join(format!("changes/s{n}")))
        };
        let edit = |store: &Store, text: &str| {
            note_write(store, &path);
            write(text);
            left(store, Some(&path));
        };
        // 它改、人改、它又改：只退它的两处
        let store = fresh(Some("1\n2\n3\n4\n5\n6\n"));
        edit(&store, "1\nB\n3\n4\n5\n6\n");
        write("1\nB\n3\n4\n5\n六\n");
        edit(&store, "1\nB\n3\nD\n5\n六\n");
        assert_eq!(list_in(&store)["files"][0]["added"], 2, "人改的不算它的");
        assert_eq!(revert_in(&store, None, false)["failed"], json!([]));
        assert_eq!(read(), "1\n2\n3\n4\n5\n六\n");
        // 撤完再改：还是从撤完的样子算
        write("1\n2\n3\n4\n5\n陆\n");
        assert_eq!(list_in(&store)["files"], json!([]));
        // 改到同一处：先不撤，force 才整份换回去；它接着改也不忘
        let store = fresh(Some("1\n2\n3\n"));
        edit(&store, "1\nB\n3\n");
        write("1\n二\n3\n");
        edit(&store, "1\n二\n3\n4\n");
        assert_eq!(revert_in(&store, None, false)["failed"][0]["mixed"], true);
        assert_eq!(read(), "1\n二\n3\n4\n");
        assert_eq!(revert_in(&store, Some(&path), true)["failed"], json!([]));
        assert_eq!(read(), "1\n2\n3\n");
        // 它新建的、人接着写了：不删
        let store = fresh(None);
        edit(&store, "x\n");
        write("x\ny\n");
        assert_eq!(revert_in(&store, None, false)["failed"][0]["mixed"], true);
        assert_eq!(read(), "x\ny\n");
        // 以前的没记过它动完的样子：照旧整份换回去
        let store = fresh(Some("1\n"));
        note_write(&store, &path);
        write("2\n");
        assert_eq!(revert_in(&store, None, false)["failed"], json!([]));
        assert_eq!(read(), "1\n");
        let _ = std::fs::remove_dir_all(&home);
    }
}
