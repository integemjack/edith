//! 把一段会话带到另一台（或者这台的另一个目录）接着聊：`edith --give 目录 会话 | ssh 主机 edith --take 目录`。带会话、提到的附件、
//! 派出去的子 Agent 的记录和项目文件；里面写着的路径跟着换成那边的。只追加、不倒退：
//! - 那边没有这段：放进去（同一台的另一个目录换个编号）；有、是这段的前半截：接上后面的；那边聊得更多：不动；两边各聊各的：另存成一段新的；
//! - 下面的子会话跟着带，那边也排在它下面；每段各照上面几条；
//! - 改一条重发之前的那几支也带。那边还停在这边改之前的：换成现在这支，原来的留成一支；反过来那边不动；
//! - 这段选的模型、思考档、工作方式、权限：那边没选过的才照这边的；「都不问」不带；
//! - 改过哪些文件的记录（撤回用的原样）：那边的文件和这边现在一样的才记，对不上的撤回会改错；
//! - 项目文件（git 仓库按 .gitignore 筛，不带 .git）：那边没有的、更旧的才写；那边改得更晚的不动，`--over` 才换；多出来的不删。
//!   换掉的留一份在 `~/.edith/trash`：那边可能有没提交的改动。
//!
//! 桌面端先用 `--list` 看要带什么（`--give … --list | --take … --list`），再把要的文件从标准输入给 `--give … --pick`。
//!
//! 流的样子：头一行是 JSON（会话和文件的单子）；后面每个文件一行 JSON（`{in, path, size, mtime, exe}`）接着 size 个字节；最后一行 `{"end": true}`。
//! 会话等文件都到齐了才放：半路断了再来一次，到了的不重传。

use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::home;
use crate::sessions::Session;

/// 项目超过这么多文件、这么多字节就不带
const FILES: usize = 200_000;
const BYTES: u64 = 5 << 30;
/// 给单子上的文件算内容的指纹，一共最多读这么多（两台各自 clone 的，内容一样、时间不一样）
const HASHED: u64 = 1 << 30;
/// 不是 git 仓库时跳过的目录：装出来的、编出来的
const SKIPPED: [&str; 9] = [".git", "node_modules", ".venv", "venv", "__pycache__", "target", "build", "dist", ".DS_Store"];
/// 单子上这一类是改过的文件原来的样子（changes.rs 的 blobs）
const CHANGES: &str = "changes";
/// 现在比这大的文件，改过的记录不带（要算指纹）
const MATCHED: u64 = 64 << 20;
/// 会话里提到的文件在数据目录的哪：传上来的附件、生成的图和声音
const STORES: [&str; 2] = ["uploads", "friday/media"];

/// `edith --give …` / `edith --take …`；不是这两个的回 None
pub fn command(arguments: &[String]) -> Option<Result<(), String>> {
    let (first, rest) = arguments.split_first()?;
    if !["--give", "--take"].contains(&first.as_str()) {
        return None;
    }
    let has = |option: &str| rest.iter().any(|argument| argument == option);
    let words: Vec<&String> = rest.iter().filter(|word| !["--list", "--pick", "--over"].contains(&word.as_str())).collect();
    Some(match (first.as_str(), &words[..]) {
        ("--give", [dir, id]) => give(dir, id, has("--list"), has("--pick")),
        ("--take", [dir]) => take(dir, has("--list"), has("--over")).map(|done| println!("{done}")),
        ("--give", _) => Err("要写哪个目录的哪段会话：edith --give <目录> <会话> | ssh <主机> edith --take <目录>".into()),
        _ => Err("要写放到哪个目录：edith --take <目录>".into()),
    })
}

/// ~ 展开、补成完整的；有的话按真的那个算（和大脑起来时认的一样）
fn place(dir: &str) -> PathBuf {
    let path = match dir.strip_prefix("~/") {
        Some(rest) => home::user_home().join(rest),
        None if dir == "~" => home::user_home(),
        None => std::path::absolute(dir).unwrap_or_else(|_| dir.into()),
    };
    // 还没有的：上面有的那截按真的算
    let mut missing = Vec::new();
    let mut have = path.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(have) {
            return missing.iter().rev().fold(real, |path, name| path.join(name));
        }
        match (have.parent(), have.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                have = parent;
            }
            _ => return path,
        }
    }
}

fn shown(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

// MARK: 路径

/// 每个字符串过一遍；键不动
fn walk(value: &mut Value, each: &mut dyn FnMut(&mut String)) {
    match value {
        Value::String(text) => each(text),
        Value::Array(all) => all.iter_mut().for_each(|one| walk(one, each)),
        Value::Object(all) => {
            for (key, one) in all.iter_mut() {
                // 模型给的签名对着原来的字，想的过程动不得
                if !["reasoning", "reasoning_content", "reasoning_details", "thinking", "signature", "encrypted_content"]
                    .contains(&key.as_str())
                {
                    walk(one, each);
                }
            }
        }
        _ => {}
    }
}

/// 换掉一个路径打头的：前后得是断开的（/a/b 不算 /a/bc、/x/a/b 里的）
fn swap(text: &str, from: &str, to: &str) -> String {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(at) = rest.find(from) {
        let (before, after) = (&rest[..at], &rest[at + from.len()..]);
        let mut next = after.chars();
        let ends = match next.next() {
            Some('.') => !next.next().is_some_and(part),
            Some(c) => !part(c),
            None => true,
        };
        let last = before.chars().last().or(out.chars().last());
        let starts = !last.is_some_and(|c| part(c) || matches!(c, '/' | '\\' | '.' | '~'));
        out.push_str(before);
        if !(ends && starts) {
            out.push_str(from);
            rest = after;
            continue;
        }
        out.push_str(to);
        rest = after;
        // Windows 带到别处的：后面那截的反斜杠也换
        if from.contains('\\') && !to.contains('\\') {
            let end = rest.find(|c: char| c.is_whitespace() || "\"'`)）」<>|*?".contains(c)).unwrap_or(rest.len());
            out.push_str(&rest[..end].replace("\\\\", "/").replace('\\', "/"));
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// 那边的路径 → 这边的；长的先换。工具参数是字符串里的 JSON：里面的反斜杠是两个
fn rewrite(value: &mut Value, pairs: &[(String, String)]) {
    let mut pairs: Vec<(String, String)> = pairs.iter().filter(|(from, to)| !from.is_empty() && from != to).cloned().collect();
    for (from, to) in pairs.clone().iter().filter(|(from, to)| from.contains('\\') || to.contains('\\')) {
        pairs.push((from.replace('\\', "\\\\"), to.replace('\\', "\\\\")));
    }
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    // 先换成记号再换成新的：换出来的不会又被下一对换掉
    walk(value, &mut |text| {
        for (i, (from, _)) in pairs.iter().enumerate().filter(|(_, (from, _))| text.contains(from.as_str())).collect::<Vec<_>>() {
            *text = swap(text, from, &format!("\u{1}{i}\u{2}"));
        }
        if text.contains('\u{1}') {
            for (i, (_, to)) in pairs.iter().enumerate() {
                *text = text.replace(&format!("\u{1}{i}\u{2}"), to);
            }
        }
    });
}

// MARK: 有哪些文件

struct Listed {
    files: Vec<Value>,
    bytes: u64,
    /// 为什么没带
    why: &'static str,
}

fn seconds(time: std::io::Result<SystemTime>) -> u64 {
    time.ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok()).map_or(0, |since| since.as_secs())
}

/// 一个文件在单子上的样子；不是普通文件的（链接、目录）不算
fn entry(kind: &str, root: &Path, relative: &str) -> Option<Value> {
    let metadata = std::fs::symlink_metadata(root.join(relative)).ok().filter(|metadata| metadata.is_file())?;
    #[cfg(unix)]
    let exe = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o100 != 0;
    #[cfg(not(unix))]
    let exe = false;
    Some(json!({ "in": kind, "path": relative, "size": metadata.len(), "mtime": seconds(metadata.modified()), "exe": exe }))
}

/// 内容的指纹
fn digest(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(path).ok()?, &mut hasher).ok()?;
    Some(hasher.finalize().iter().take(12).map(|byte| format!("{byte:02x}")).collect())
}

fn slashed(path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path.components().map(|part| part.as_os_str().to_str()).collect();
    Some(parts?.join("/"))
}

/// 目录下面的文件（相对路径）；超过数就停
fn below(root: &Path, skip: &[&str], most: usize) -> Vec<String> {
    let (mut found, mut dirs) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = dirs.pop() {
        for item in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(kind) = item.file_type() else { continue };
            if item.file_name().to_str().is_none_or(|name| skip.contains(&name)) {
                continue;
            }
            if kind.is_dir() {
                dirs.push(item.path());
            } else if kind.is_file() {
                found.extend(item.path().strip_prefix(root).ok().and_then(slashed));
                if found.len() > most {
                    return found;
                }
            }
        }
    }
    found
}

fn project(root: &Path) -> Listed {
    let none = |why| Listed { files: Vec::new(), bytes: 0, why };
    let same = |other: PathBuf| std::fs::canonicalize(other).is_ok_and(|other| std::fs::canonicalize(root).is_ok_and(|root| root == other));
    // 家目录、整个盘：不是项目
    if root.parent().is_none() || same(home::user_home()) {
        return none("home");
    }
    let git = std::process::Command::new("git").arg("-C").arg(root).args(["ls-files", "-co", "--exclude-standard", "-z"]).output();
    let paths = match git {
        Ok(output) if output.status.success() => {
            let names = output.stdout.split(|byte| *byte == 0).filter(|name| !name.is_empty());
            names.filter_map(|name| std::str::from_utf8(name).ok().map(str::to_string)).collect::<HashSet<_>>().into_iter().collect()
        }
        _ => below(root, &SKIPPED, FILES),
    };
    if paths.len() > FILES {
        return none("big");
    }
    let mut files: Vec<Value> =
        paths.iter().filter(|path| !path.starts_with(".edith/worktrees/")).filter_map(|path| entry("project", root, path)).collect();
    files.sort_by(|a, b| text(a, "path").cmp(text(b, "path")));
    let bytes = files.iter().filter_map(|file| file["size"].as_u64()).sum();
    if bytes > BYTES {
        return none("big");
    }
    let mut left = HASHED;
    for file in &mut files {
        let size = file["size"].as_u64().unwrap_or(0);
        if size > 0 && size <= left {
            left -= size;
            file["hash"] = json!(digest(&root.join(text(file, "path"))));
        }
    }
    Listed { files, bytes, why: "" }
}

/// 会话里的文件可能写成在哪：现在的数据目录、默认的那个（数据搬过地方，旧的写法还认），中间有链接的另有一种写法
fn stores() -> Vec<(&'static str, PathBuf)> {
    let mut all = Vec::new();
    for dir in [home::dir(), home::user_home().join(".edith")] {
        for store in STORES {
            let path = dir.join(store);
            all.extend(
                [Some(path.clone()), std::fs::canonicalize(&dir).ok().map(|real| real.join(store)), std::fs::canonicalize(&path).ok()]
                    .into_iter()
                    .flatten()
                    .map(|path| (store, path)),
            );
        }
    }
    all.dedup();
    all
}

/// 会话里提到的、在数据目录里的文件
fn mentioned(said: &str) -> Vec<Value> {
    let said = said.replace("\\\\", "/").replace('\\', "/");
    let mut found = Vec::new();
    for store in STORES {
        let root = home::dir().join(store);
        let word = format!("{store}/");
        let after: Vec<&str> = said.match_indices(&word).map(|(at, _)| &said[at + word.len()..]).collect();
        if after.is_empty() {
            continue;
        }
        // 附件按编号（一个编号一个目录）认，不看文件名
        let used = |path: &String| {
            let name = if store == "uploads" { path.split('/').next().unwrap_or(path) } else { path };
            after.iter().any(|rest| rest.starts_with(name))
        };
        found.extend(below(&root, &[], FILES).iter().filter(|path| used(path)).filter_map(|path| entry(store, &root, path)));
    }
    found
}

/// 贴进来的附件里在别处的（桌面上的图）：放进那边的附件目录。(原来的路径, 在附件目录里叫什么)
fn attached(history: &[Value], root: &Path) -> Vec<(String, String)> {
    use sha2::Digest;
    let known: Vec<PathBuf> = std::iter::once(root.to_path_buf()).chain(stores().into_iter().map(|(_, path)| path)).collect();
    let mut found: Vec<(String, String)> = Vec::new();
    for said in history.iter().filter(|entry| entry["role"] == "user").map(crate::folds::text_of) {
        let Some((_, rest)) = said.split_once("（附件，在这台机器上：") else { continue };
        let Some((all, _)) = rest.split_once("）\n").or_else(|| rest.rsplit_once('）')) else { continue };
        for path in all.split('、') {
            let at = Path::new(path);
            if at.is_absolute() && !known.iter().any(|root| at.starts_with(root)) && !found.iter().any(|(had, _)| had == path) {
                let digest = sha2::Sha256::digest(path);
                let id: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
                found.push((path.to_string(), format!("{id}/{}", file_name(at))));
            }
        }
    }
    found
}

// MARK: 给

/// 下面的几段会话：先上后下，同一层先开的在前
fn below_it(id: &str) -> Vec<Session> {
    let mut all = crate::sessions::list();
    all.retain(|session| session.owner.is_empty() && !session.parent.is_empty());
    all.sort_by_key(|session| session.born);
    let (mut order, mut at) = (vec![id.to_string()], 0);
    while at < order.len() {
        let kids: Vec<String> =
            all.iter().filter(|kid| kid.parent == order[at] && !order.contains(&kid.id)).map(|kid| kid.id.clone()).collect();
        order.extend(kids);
        at += 1;
    }
    order[1..].iter().filter_map(|id| Session::load(id)).collect()
}

/// 一段会话自己的东西。said、all 里添上它说过的（找提到的附件用）
fn talk(session: &Session, said: &mut String, all: &mut Vec<Value>) -> Value {
    let agents = crate::team::list(Some(&session.id));
    // 别的几支：和现在这支一样的开头不重复送；整个就是开头的没有自己的话，不送
    let (rank, others) = crate::desk::others(&session.id);
    let branches: Vec<Value> = others
        .iter()
        .filter_map(|(rank, other)| {
            let same = session.history.iter().zip(&other.history).take_while(|(a, b)| a == b).count();
            (same < other.history.len()).then(|| json!({ "rank": rank, "same": same, "rest": other.history[same..] }))
        })
        .collect();
    walk(&mut json!([session.history, agents, session.instructions, branches]), &mut |text| {
        said.push_str(text);
        said.push('\n');
    });
    all.extend(session.history.iter().chain(others.iter().flat_map(|(_, other)| &other.history)).cloned());
    let mut head = json!({
        "id": session.id, "title": session.title, "created": session.created, "cwd": session.cwd,
        "history": session.history, "folds": session.folds, "agents": agents,
    });
    if !session.parent.is_empty() {
        (head["parent"], head["born"]) = (json!(session.parent), json!(session.born));
    }
    if !branches.is_empty() {
        (head["rank"], head["branches"]) = (json!(rank), json!(branches));
    }
    if !session.instructions.is_empty() {
        head["instructions"] = json!(session.instructions);
    }
    let prefs = crate::desk::chosen(&session.id);
    if prefs.as_object().is_some_and(|prefs| !prefs.is_empty()) {
        head["prefs"] = prefs;
    }
    head
}

/// 它改过哪些文件：记着现在的样子，那边对得上才认；原文添进 files，跟在文件后面送（子会话的写成「编号/第几个」，以前的 edith 不认、跳过）
fn changed(session: &Session, root: &Path, list: bool, kid: bool, files: &mut Vec<Value>) -> Vec<Value> {
    let mut changes = crate::changes::records(&session.id, &shown(root));
    for change in &mut changes {
        let path = root.join(text(change, "path"));
        change["now"] = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() > MATCHED => json!("big"),
            Ok(_) if !list => json!(digest(&path)),
            _ => Value::Null,
        };
        let Some(n) = change["blob"].as_u64().map(|n| n.to_string()) else { continue };
        let path = crate::changes::original(&session.id, &n);
        if let Some(mut file) = path.parent().and_then(|at| entry(CHANGES, at, &n)) {
            if kid {
                file["path"] = json!(format!("{}/{n}", session.id));
            }
            files.push(file);
        }
    }
    changes.retain(|change| change["now"] != "big");
    changes
}

fn give(dir: &str, id: &str, list: bool, pick: bool) -> Result<(), String> {
    if !list && std::io::stdout().is_terminal() {
        return Err("带出来的不往屏幕上打：edith --give <目录> <会话> | ssh <主机> edith --take <目录>".into());
    }
    let picked: Option<HashSet<String>> = match pick {
        true => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).map_err(|error| format!("读不了标准输入：{error}"))?;
            let ids: Vec<String> = serde_json::from_str(&text).map_err(|_| "标准输入里要有挑好的文件")?;
            Some(ids.into_iter().collect())
        }
        false => None,
    };
    home::set_workspace(home::find_workspace(&place(dir)));
    let session = Session::find(id).filter(|session| session.owner.is_empty()).ok_or(format!("没有会话 {id}"))?;
    // 在工作目录下面干的带整个；在别处干的（worktree、另外指的目录）带那里的
    let workspace = home::workspace();
    let cwd = PathBuf::from(&session.cwd);
    let within = cwd.starts_with(&workspace) && !cwd.starts_with(home::workspace_data());
    let root = if within || !cwd.is_dir() { workspace } else { cwd };
    let mut talks = vec![session];
    talks.extend(below_it(id));
    let (mut said, mut all) = (String::new(), Vec::new());
    let mut heads: Vec<Value> = talks.iter().map(|session| talk(session, &mut said, &mut all)).collect();
    let mut listed = project(&root);
    let project_bytes = listed.bytes;
    listed.files.extend(mentioned(&said));
    let mut loose = attached(&all, &root);
    loose.retain(|(from, name)| {
        let from = Path::new(from);
        let file = from.parent().and_then(|parent| entry("uploads", parent, &file_name(from)));
        file.map(|mut file| {
            file["path"] = json!(name);
            listed.files.push(file);
        })
        .is_some()
    });
    if listed.why != "home" {
        for (i, session) in talks.iter().enumerate() {
            let changes = changed(session, &root, list, i > 0, &mut listed.files);
            if !changes.is_empty() {
                heads[i]["changes"] = json!(changes);
            }
        }
    }
    let mut head = heads.remove(0);
    let stores: Vec<Value> = stores().iter().map(|(store, path)| json!([store, shown(path)])).collect();
    let more = json!({ "root": shown(&root), "files": listed.files, "bytes": project_bytes, "left": listed.why, "stores": stores, "loose": loose });
    head.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    if !heads.is_empty() {
        head["kids"] = json!(heads);
    }
    let failed = |error: std::io::Error| format!("送不出去：{error}");
    let mut out = BufWriter::with_capacity(1 << 20, std::io::stdout().lock());
    writeln!(out, "{head}").map_err(failed)?;
    if list {
        return out.flush().map_err(failed);
    }
    for file in &listed.files {
        let (kind, path) = (text(file, "in"), text(file, "path"));
        if picked.as_ref().is_some_and(|picked| !picked.contains(&format!("{kind}:{path}"))) {
            continue;
        }
        let from = match loose.iter().find(|(_, name)| name == path) {
            Some((from, _)) if kind == "uploads" => PathBuf::from(from),
            _ if kind == "project" => root.join(path),
            _ if kind == CHANGES => {
                let (of, n) = path.split_once('/').unwrap_or((&talks[0].id, path));
                crate::changes::original(of, n)
            }
            _ => home::dir().join(kind).join(path),
        };
        // 列完以后没了、改了的：按现在的给；读到一半变短了就补齐，那头按大小认
        let (Some(now), Ok(handle)) = (entry(kind, from.parent().unwrap(), &file_name(&from)), std::fs::File::open(&from)) else {
            continue;
        };
        let (before, mut file) = (file, now);
        file["path"] = json!(path);
        if before["size"] == file["size"] && before["mtime"] == file["mtime"] {
            file["hash"] = before["hash"].clone();
        }
        let size = file["size"].as_u64().unwrap_or(0);
        writeln!(out, "{file}").map_err(failed)?;
        let sent = std::io::copy(&mut handle.take(size), &mut out).map_err(failed)?;
        std::io::copy(&mut std::io::repeat(0).take(size - sent), &mut out).map_err(failed)?;
    }
    writeln!(out, "{}", json!({ "end": true })).map_err(failed)?;
    out.flush().map_err(failed)
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

// MARK: 收

/// 同一条：字和调的工具一样就算（时间、用量、参数里的空格不算）
fn same(a: &Value, b: &Value) -> bool {
    let calls = |entry: &Value| -> Vec<(Value, Value)> {
        let all = entry["tool_calls"].as_array().into_iter().flatten();
        all.map(|call| {
            let arguments = &call["function"]["arguments"];
            let parsed = arguments.as_str().and_then(|text| serde_json::from_str(text).ok());
            (call["function"]["name"].clone(), parsed.unwrap_or_else(|| arguments.clone()))
        })
        .collect()
    };
    a["role"] == b["role"] && a["content"] == b["content"] && calls(a) == calls(b)
}

/// 那边来的和这里有的比：new（没有）、more（接着这里的）、same、less（这里更多）、apart（各聊各的）
fn compare(theirs: &[Value], ours: Option<&[Value]>) -> &'static str {
    let Some(ours) = ours else { return "new" };
    let alike = theirs.iter().zip(ours).take_while(|(a, b)| same(a, b)).count();
    match (alike == theirs.len(), alike == ours.len()) {
        (true, true) => "same",
        (true, false) => "less",
        (false, true) => "more",
        _ => "apart",
    }
}

/// 拿来比的样子：贴的附件带到那边会换地方，两边都按换过的、同一种写法比
fn settled(history: &[Value], root: &Path) -> Vec<Value> {
    let mut pairs: Vec<_> = attached(history, root).into_iter().map(|(from, name)| (from, uploaded(&name))).collect();
    pairs.extend(stores().into_iter().map(|(store, path)| (shown(&path), shown(&home::dir().join(store)))));
    let mut history = json!(history);
    rewrite(&mut history, &pairs);
    history.as_array().cloned().unwrap_or_default()
}

/// 会话的一支：先后、历史（原样的、拿来比的）；已经在这里的有编号
struct Branch {
    id: String,
    rank: u64,
    history: Vec<Value>,
    settled: Vec<Value>,
}

/// 那边来的别的几支，补上和现在这支一样的开头
fn their_branches(head: &Value, history: &[Value], root: &Path) -> Vec<Branch> {
    let all = head["branches"].as_array().into_iter().flatten();
    let mut all: Vec<Branch> = all
        .filter_map(|branch| {
            let same = history.get(..branch["same"].as_u64()? as usize)?;
            let history = [same, branch["rest"].as_array()?].concat();
            Some(Branch { id: String::new(), rank: branch["rank"].as_u64()?, settled: settled(&history, root), history })
        })
        .collect();
    all.sort_by_key(|branch| branch.rank);
    all
}

fn our_branches(id: &str, root: &Path) -> (u64, Vec<Branch>) {
    let (main, all) = crate::desk::others(id);
    let all =
        all.into_iter().map(|(rank, other)| Branch { rank, settled: settled(&other.history, root), history: other.history, id: other.id });
    (main, all.collect())
}

/// 那边来的一支在这里：new（没有）、more（ours 里第几支的后面）、same；整个包在哪一支里了的是 less
fn fit(theirs: &[Value], main: &[Value], ours: &[Branch]) -> (&'static str, usize) {
    if ["same", "less"].contains(&compare(theirs, Some(main))) {
        return ("less", 0);
    }
    let found = |wanted: &str| ours.iter().position(|branch| compare(theirs, Some(&branch.settled)) == wanted);
    ["same", "less", "more"].into_iter().find_map(|state| Some((state, found(state)?))).unwrap_or(("new", 0))
}

/// 把那边来的几支放进 session（已经是最后的样子）：先存各支、再记下
fn graft(
    session: &Session,
    theirs: &[Branch],
    their_main: u64,
    mut ours: Vec<Branch>,
    our_main: u64,
    ahead: bool,
    root: &Path,
) -> Result<usize, String> {
    if theirs.is_empty() {
        return Ok(0);
    }
    let main = settled(&session.history, root);
    let had: Vec<String> = ours.iter().map(|branch| branch.id.clone()).collect();
    let (mut put, mut added) = (Vec::new(), 0);
    for branch in theirs {
        let (state, at) = fit(&branch.settled, &main, &ours);
        let id = match state {
            "less" => continue,
            "same" => ours[at].id.clone(),
            "more" => {
                let mut old = Session::load(&ours[at].id).ok_or("有一支的存档不在了")?;
                old.history.extend_from_slice(&branch.history[old.history.len()..]);
                old.save()?;
                (ours[at].history, ours[at].settled) = (old.history, branch.settled.clone());
                added += 1;
                old.id
            }
            _ => {
                // 开头照这里的写：界面按一模一样认在哪分开的
                let same = branch.settled.iter().zip(&main).take_while(|(a, b)| self::same(a, b)).count();
                added += 1;
                crate::desk::archive_as(session, [&session.history[..same], &branch.history[same..]].concat())?
            }
        };
        put.push((id, branch.rank));
    }
    // 先后照聊得多的那边，另一边自己的排在后面
    let mut paths: Vec<(String, u64)> = Vec::new();
    let mut next = ours.iter().chain(theirs).map(|branch| branch.rank).chain([our_main, their_main]).max().unwrap_or(0) + 1;
    let mut later = |id: String| {
        next += 1;
        (id, next - 1)
    };
    if ahead {
        paths.extend(put);
        paths.extend(had.into_iter().filter(|id| !paths.iter().any(|path| path.0 == *id)).collect::<Vec<_>>().into_iter().map(&mut later));
    } else {
        paths.extend(ours.iter().map(|branch| (branch.id.clone(), branch.rank)));
        paths.extend(put.into_iter().filter(|(id, _)| !had.contains(id)).map(|(id, _)| later(id)));
    }
    let main = if ahead { their_main } else { our_main };
    if added > 0 || (ahead && main != our_main && !paths.is_empty()) {
        crate::desk::graft(&session.id, main, &paths)?;
    }
    Ok(added)
}

/// 附件目录里的完整路径
fn uploaded(path: &str) -> String {
    shown(&path.split('/').fold(home::dir().join("uploads"), |at, part| at.join(part)))
}

/// 出不了 root 的相对路径；不碰 .git
fn inside(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    let plain = path.components().all(|part| matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")));
    if relative.is_empty() || !plain || relative.contains('\0') || (cfg!(windows) && relative.contains(['\\', ':'])) {
        return Err("名字放不下".into());
    }
    // 中间有链接的会写到外面去
    let mut at = root.to_path_buf();
    for part in path.parent().into_iter().flat_map(Path::components) {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|metadata| metadata.is_symlink()) {
            return Err("那边这里是个链接".into());
        }
    }
    Ok(root.join(path))
}

#[derive(PartialEq, Debug)]
enum Have {
    No,
    Same,
    /// 不一样，这里的旧些
    Older,
    /// 不一样，这里改得更晚
    Newer,
}

fn have(path: &Path, file: &Value) -> Have {
    let Ok(metadata) = std::fs::symlink_metadata(path) else { return Have::No };
    let (here, there) = (seconds(metadata.modified()), file["mtime"].as_u64().unwrap_or(0));
    let alike = metadata.is_file() && Some(metadata.len()) == file["size"].as_u64();
    let same_text = || metadata.len() == 0 || file["hash"].as_str().is_some_and(|hash| digest(path).as_deref() == Some(hash));
    match alike && (here.abs_diff(there) <= 2 || same_text()) {
        true => Have::Same,
        false if here > there + 2 => Have::Newer,
        false => Have::Older,
    }
}

/// 这台的别的目录里有这段：同一台的两个目录之间带
fn elsewhere(id: &str) -> bool {
    let here = home::project_dir();
    let all = std::fs::read_dir(home::dir().join("projects")).into_iter().flatten().flatten();
    all.map(|item| item.path()).any(|project| project != here && project.join("sessions").join(format!("{id}.jsonl")).exists())
}

/// 那就另起一个编号；同一段带到同一个目录每次都是这个，再带一次是接上不是又一段
fn twin(id: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("{id} {}", home::project_key(&home::data_workspace())));
    uuid::Builder::from_random_bytes(digest[..16].try_into().unwrap()).into_uuid().to_string()
}

/// 带到这里用哪个编号
fn named(id: &str) -> String {
    if elsewhere(id) { twin(id) } else { id.to_string() }
}

/// 收到的一段会话：这里有没有、放下去会怎么样
struct Coming {
    head: Value,
    id: String,
    history: Vec<Value>,
    state: &'static str,
    ours: Option<Session>,
    /// 历史拿来比的样子：那边的、这里的
    main: Vec<Value>,
    had: Option<Vec<Value>>,
    theirs: Vec<Branch>,
    our_main: u64,
    our_branches: Vec<Branch>,
}

impl Coming {
    fn new(head: Value, to: &Path) -> Result<Coming, String> {
        let history = head["history"].as_array().cloned().ok_or("收到的不对")?;
        let id = named(text(&head, "id"));
        let ours = Session::load(&id);
        let theirs = their_branches(&head, &history, to);
        let (our_main, our_branches) = our_branches(&id, to);
        let (main, had) = (settled(&history, to), ours.as_ref().map(|ours| settled(&ours.history, to)));
        let state = match (compare(&main, had.as_deref()), &had) {
            // 那边改了一条重发，这里还停在改之前的
            ("apart", Some(had)) if theirs.iter().any(|branch| ["same", "more"].contains(&compare(&branch.settled, Some(had)))) => "moved",
            // 反过来：这里改过了，那边还是改之前的
            ("apart", _) if our_branches.iter().any(|branch| ["same", "less"].contains(&compare(&main, Some(&branch.settled)))) => "less",
            (state, _) => state,
        };
        Ok(Coming { head, id, history, state, ours, main, had, theirs, our_main, our_branches })
    }

    /// 这里的会换成、接上那边的
    fn ahead(&self) -> bool {
        !["same", "less"].contains(&self.state)
    }

    /// 有几支是这里没有的
    fn branches(&self) -> usize {
        let now = if self.ahead() { &self.main } else { self.had.as_deref().unwrap_or(&self.main) };
        let known = if self.state == "apart" { &[][..] } else { &self.our_branches[..] };
        self.theirs.iter().filter(|branch| ["new", "more"].contains(&fit(&branch.settled, now, known).0)).count()
    }

    /// 放好。above：一起带来的上级在这里的编号。返回它在这里的编号、多了几支、没照做的
    fn put(mut self, above: &str, to: &Path, staged: &Path) -> Result<(String, usize, Value), String> {
        let (ahead, state, history) = (self.ahead(), self.state, self.history);
        let head = &mut self.head;
        let mut session = match (state, self.ours) {
            ("same" | "less", Some(ours)) => ours,
            ("more", Some(mut ours)) => {
                // 这里的照旧，只接后面的：这边正在用着它也不丢
                ours.history.extend_from_slice(&history[ours.history.len()..]);
                ours.folds = head["folds"].as_object().cloned().unwrap_or_default();
                ours
            }
            ("moved", Some(mut ours)) => {
                ours.history = history;
                ours
            }
            (_, ours) => {
                let mut new = Session::new("");
                if ours.is_none() {
                    new.id = self.id;
                }
                (new.title, new.created, new.instructions) =
                    (text(&head, "title").into(), text(&head, "created").into(), text(&head, "instructions").into());
                // 上级没带来：记着是谁，带来了就排到它下面
                (new.parent, new.born) = match (above, text(&head, "parent")) {
                    ("", "") => (String::new(), 0),
                    ("", parent) => (named(parent), head["born"].as_i64().unwrap_or(0)),
                    (above, _) => (above.to_string(), head["born"].as_i64().unwrap_or(0)),
                };
                new.cwd = Some(text(&head, "cwd"))
                    .filter(|cwd| Path::new(cwd).starts_with(to) && Path::new(cwd).is_dir())
                    .map_or_else(|| shown(to), str::to_string);
                new.folds = head["folds"].as_object().cloned().unwrap_or_default();
                new.history = history;
                new
            }
        };
        if ahead {
            // 子 Agent 的记录先放：会话一出现就看得到
            for agent in head["agents"].as_array_mut().into_iter().flatten() {
                agent["session"] = json!(session.id);
                let name = text(agent, "id").to_string();
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    let dir = home::project_dir().join("agents").join(&session.id);
                    let _ = home::write_json(&dir.join(format!("{name}.json")), agent);
                }
            }
        }
        // 几支先放好再动正在用的：中间断了最多多出一支，不会丢
        let (our_main, our_branches) = if state == "apart" { (0, Vec::new()) } else { (self.our_main, self.our_branches) };
        let branches =
            graft(&session, &self.theirs, head["rank"].as_u64().unwrap_or(0), our_branches, our_main, ahead || state == "same", to)?;
        if ahead {
            session.save()?;
        }
        let mut missed = json!({});
        if state != "less" {
            let of = if above.is_empty() { staged.to_path_buf() } else { staged.join(text(head, "id")) };
            note_changes(&session.id, to, &head["changes"], &of);
            missed = crate::desk::adopt(&session.id, &head["prefs"])?;
        }
        Ok((session.id.clone(), branches, missed))
    }
}

fn root_of(kind: &str, project: &Path) -> Option<PathBuf> {
    match kind {
        "project" => Some(project.to_path_buf()),
        store => STORES.contains(&store).then(|| home::dir().join(store)),
    }
}

/// 收到的原文先放这里，对得上的再记进去；用完就删
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 改过哪些文件的记录：这里的文件和那头现在一样（都没有也算）才记
fn note_changes(session: &str, to: &Path, changes: &Value, staged: &Path) {
    for change in changes.as_array().into_iter().flatten() {
        let Ok(at) = inside(to, text(change, "path")) else { continue };
        let now = if at.is_file() { digest(&at) } else { None };
        if now.as_deref() != change["now"].as_str() || (now.is_none() && at.exists()) {
            continue;
        }
        let blob = change["blob"].as_u64().map(|n| staged.join(n.to_string()));
        // 该有原文没收到：先不记，下次再带
        let content = match (change["existed"] == false, blob) {
            (true, _) => None,
            (false, None) => Some(None),
            (false, Some(blob)) => match std::fs::read(blob) {
                Ok(bytes) => Some(Some(bytes)),
                Err(_) => continue,
            },
        };
        crate::changes::adopt(session, &shown(&at).replace('\\', "/"), content);
    }
}

fn take(dir: &str, list: bool, over: bool) -> Result<Value, String> {
    let to = place(dir);
    if to.exists() && !to.is_dir() {
        return Err(format!("{} 不是目录", to.display()));
    }
    home::set_workspace(home::find_workspace(&to));
    let mut input = BufReader::with_capacity(1 << 20, std::io::stdin().lock());
    let line = |input: &mut BufReader<_>| -> Result<Value, String> {
        let mut line = Vec::new();
        input.read_until(b'\n', &mut line).map_err(|error| format!("读不了标准输入：{error}"))?;
        serde_json::from_slice(&line).map_err(|_| "没有收全：那头断了".to_string())
    };
    let mut head = line(&mut input).map_err(|_| "标准输入里没有收到东西（要接在 edith --give 后面）")?;
    let files = head["files"].take();
    let mut pairs = vec![(text(&head, "root").to_string(), shown(&to))];
    for store in head["stores"].as_array().into_iter().flatten() {
        if let (Some(kind), Some(path)) = (store[0].as_str().filter(|kind| STORES.contains(kind)), store[1].as_str()) {
            pairs.push((path.to_string(), shown(&home::dir().join(kind))));
        }
    }
    for file in head["loose"].as_array().into_iter().flatten() {
        if let (Some(from), Some(path)) = (file[0].as_str(), file[1].as_str()) {
            pairs.push((from.to_string(), uploaded(path)));
        }
    }
    let mut kids = head["kids"].as_array_mut().map(std::mem::take).unwrap_or_default();
    // 换了编号的：对话里提到它们的跟着换（写的是前八位）
    for one in std::iter::once(&head).chain(&kids) {
        let id = uuid::Uuid::parse_str(text(one, "id")).map_err(|_| "收到的不对")?.to_string();
        let new = named(&id);
        pairs.push((id[..8].to_string(), new[..8].to_string()));
        pairs.push((id, new));
    }
    for one in std::iter::once(&mut head).chain(&mut kids) {
        for key in ["history", "agents", "instructions", "cwd", "branches"] {
            rewrite(&mut one[key], &pairs);
        }
    }
    let top = Coming::new(head, &to)?;
    let kids = kids.into_iter().map(|kid| Coming::new(kid, &to)).collect::<Result<Vec<_>, _>>()?;
    if list {
        let mut need = Vec::new();
        let mut count =
            std::collections::BTreeMap::from([("fresh", 0), ("older", 0), ("newer", 0), ("bytes", 0), ("newer_bytes", 0), ("attached", 0)]);
        for file in files.as_array().into_iter().flatten() {
            let (kind, path, size) = (text(file, "in"), text(file, "path"), file["size"].as_u64().unwrap_or(0));
            if kind == CHANGES {
                let Some((one, n)) = (match path.split_once('/') {
                    Some((id, n)) => kids.iter().find(|kid| text(&kid.head, "id") == id).map(|kid| (kid, n)),
                    None => Some((&top, path)),
                }) else {
                    continue;
                };
                let of = |change: &&Value| change["blob"].as_u64().is_some_and(|blob| blob.to_string() == n);
                let change = one.head["changes"].as_array().into_iter().flatten().find(of);
                let at = change.and_then(|change| inside(&to, text(change, "path")).ok());
                if one.state != "less" && at.is_some_and(|at| !crate::changes::recorded(&one.id, &shown(&at).replace('\\', "/"))) {
                    need.push(json!({ "id": format!("{kind}:{path}"), "what": "changes", "size": size }));
                }
                continue;
            }
            let Some(Ok(at)) = root_of(kind, &to).map(|root| inside(&root, path)) else { continue };
            let had = have(&at, file);
            let what = match had {
                Have::Same => continue,
                _ if kind != "project" => "attached",
                Have::No => "fresh",
                Have::Older => "older",
                Have::Newer => "newer",
            };
            *count.get_mut(what).unwrap() += 1;
            match what {
                "attached" => {}
                "newer" => *count.get_mut("newer_bytes").unwrap() += size,
                _ => *count.get_mut("bytes").unwrap() += size,
            }
            need.push(json!({ "id": format!("{kind}:{path}"), "what": what, "size": size }));
        }
        let fresh = kids.iter().filter(|kid| kid.ahead() || kid.branches() > 0).count();
        return Ok(json!({ "branches": top.branches(), "state": top.state, "id": top.id, "dir": shown(&to), "exists": to.is_dir(),
            "left": top.head["left"], "count": count, "need": need, "kids": { "all": kids.len(), "fresh": fresh } }));
    }

    std::fs::create_dir_all(&to).map_err(|error| format!("建不了 {}：{error}", to.display()))?;
    let (mut written, mut kept, mut replaced, mut failed) = (0, 0, 0, Vec::new());
    let aside = home::dir().join("trash").join(format!("{}-换掉的-{}", file_name(&to), chrono::Local::now().format("%Y%m%d%H%M%S%3f")));
    let staged = Staged(home::project_dir().join("changes").join(format!(".{}", uuid::Uuid::new_v4().simple())));
    loop {
        let file = line(&mut input).map_err(|_| format!("没有收全：带过来 {written} 个文件，会话还没放；再来一次，到了的不重传"))?;
        if file["end"] == true {
            break;
        }
        let (kind, path) = (text(&file, "in").to_string(), text(&file, "path").to_string());
        let mut body = (&mut input).take(file["size"].as_u64().unwrap_or(0));
        if kind == CHANGES {
            let (of, n) = path.split_once('/').unwrap_or(("", &path));
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && (of.is_empty() || uuid::Uuid::parse_str(of).is_ok()) {
                let _ = put(&staged.0.join(&path), &mut body, &file); // 没收全的下一行就读不出来
            }
            std::io::copy(&mut body, &mut std::io::sink()).map_err(|error| format!("读不了标准输入：{error}"))?;
            continue;
        }
        let at = root_of(&kind, &to).ok_or_else(|| "收到的不对".to_string()).and_then(|root| inside(&root, &path));
        let done = match at.map(|at| (have(&at, &file), at)) {
            Err(error) => Err(error),
            Ok((Have::Same, _)) => Ok(false),
            Ok((Have::Newer, _)) if !over && kind == "project" => {
                kept += 1;
                Ok(false)
            }
            Ok((had, at)) => {
                let old = kind == "project" && had != Have::No;
                let put = if old { set_aside(&at, &aside.join(&path)) } else { Ok(()) }.and_then(|()| put(&at, &mut body, &file));
                replaced += (old && put.is_ok()) as usize;
                put.map(|()| true)
            }
        };
        // 没写的那些也要读过去
        std::io::copy(&mut body, &mut std::io::sink()).map_err(|error| format!("读不了标准输入：{error}"))?;
        match done {
            Ok(true) => written += 1,
            Ok(false) => {}
            Err(error) => failed.push(format!("{path}：{error}")),
        }
    }

    // 上面的先放：下面的一出现就排得对
    let (state, title) = (top.state, text(&top.head, "title").to_string());
    let old = text(&top.head, "id").to_string();
    let (id, branches, mut missed) = top.put("", &to, &staged.0)?;
    let mut ids = std::collections::HashMap::from([(old, id.clone())]);
    let mut brought = 0;
    for kid in kids {
        let (old, fresh) = (text(&kid.head, "id").to_string(), kid.ahead());
        let above = ids.get(text(&kid.head, "parent")).cloned().unwrap_or_default();
        let (id, branches, lost) = kid.put(&above, &to, &staged.0)?;
        ids.insert(old, id);
        brought += (fresh || branches > 0) as usize;
        for (key, value) in lost.as_object().into_iter().flatten().filter(|(key, _)| missed.get(key).is_none()).collect::<Vec<_>>() {
            missed[key] = value.clone();
        }
    }
    Ok(
        json!({ "branches": branches, "state": state, "id": id, "title": title, "dir": shown(&to), "written": written, "kept": kept, "failed": failed,
        "missed": missed, "replaced": replaced, "kids": brought, "aside": if replaced > 0 { shown(&aside) } else { String::new() } }),
    )
}

/// 换掉之前留一份：同一块盘上只是多挂一个名字，不占地方
fn set_aside(at: &Path, to: &Path) -> Result<(), String> {
    let keep = || -> std::io::Result<()> {
        std::fs::create_dir_all(to.parent().unwrap())?;
        if std::fs::symlink_metadata(at)?.is_symlink() {
            return std::fs::rename(at, to);
        }
        std::fs::hard_link(at, to).or_else(|_| std::fs::copy(at, to).map(|_| ()))
    };
    keep().map_err(|error| format!("原来的留不下来，没换：{error}"))
}

/// 写到旁边、改好时间再换上：写到一半断了，原来的还在
fn put(at: &Path, body: &mut impl Read, file: &Value) -> Result<(), String> {
    let half = at.with_file_name(format!(".{}.edith-half", file_name(at).chars().take(60).collect::<String>()));
    let mut write = || -> std::io::Result<()> {
        std::fs::create_dir_all(at.parent().unwrap())?;
        let _ = std::fs::remove_file(&half);
        let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).open(&half)?;
        let size = std::io::copy(body, &mut handle)?;
        if Some(size) != file["size"].as_u64() {
            return Err(std::io::Error::other("没有收全"));
        }
        handle.set_modified(UNIX_EPOCH + Duration::from_secs(file["mtime"].as_u64().unwrap_or(0)))?;
        #[cfg(unix)]
        if file["exe"] == true {
            handle.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        }
        drop(handle);
        std::fs::rename(&half, at)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&half);
        error.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_whole_paths_only() {
        let swap = |text: &str| swap(text, "/a/b", "/新/地方");
        assert_eq!(swap("看 /a/b/c.rs、/a/b。/a/b"), "看 /新/地方/c.rs、/新/地方。/新/地方");
        for other in ["/a/bc", "/a/b-2/x", "/a/b.bak", "/x/a/b", "~/a/b", "/a/b_1"] {
            assert_eq!(swap(other), other);
        }
        assert_eq!(swap("在 /a/b. 里"), "在 /新/地方. 里");
        let pairs = [("C:\\p".to_string(), "/home/p".to_string()), ("C:\\p\\up".to_string(), "/up".to_string())];
        let mut entry = json!({ "content": "改 C:\\p\\src\\a.rs 和 C:\\p\\up\\1", "arguments": r#"{"path":"C:\\p\\src\\a.rs"}"#, "reasoning_content": "C:\\p" });
        rewrite(&mut entry, &pairs);
        let want = json!({ "content": "改 /home/p/src/a.rs 和 /up/1", "arguments": r#"{"path":"/home/p/src/a.rs"}"#, "reasoning_content": "C:\\p" });
        assert_eq!(entry, want);
        // 互相换的不会换两次
        let mut both = json!("/a/b /c");
        rewrite(&mut both, &[("/a/b".into(), "/c".into()), ("/c".into(), "/a/b".into())]);
        assert_eq!(both, json!("/c /a/b"));
    }

    #[test]
    fn stays_inside_and_compares() {
        let root = std::env::temp_dir().join(format!("edith-carry-{}", std::process::id()));
        std::fs::create_dir_all(root.join("real")).unwrap();
        for bad in ["", "../a", "a/../../b", "/etc/x", ".git/hooks/x", "a/.GIT/x", "."] {
            assert!(inside(&root, bad).is_err(), "{bad}");
        }
        assert!(inside(&root, "a/b.md").is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/", root.join("out")).unwrap();
            assert!(inside(&root, "out/x").is_err() && inside(&root, "real/x").is_ok());
        }
        let _ = std::fs::remove_dir_all(&root);
        let said = |text: &str| json!({ "role": "user", "content": text, "x_edith_at": text.len() });
        let mut ours = Session::new("/w");
        ours.history = vec![said("一"), said("二")];
        let state = |theirs: &[Value]| compare(theirs, Some(&ours.history));
        assert_eq!(compare(&[], None), "new");
        assert_eq!(state(&[said("一"), said("二")]), "same");
        assert_eq!(state(&[said("一")]), "less");
        assert_eq!(state(&[said("一"), said("二"), said("三")]), "more");
        assert_eq!(state(&[said("一"), said("三")]), "apart");
        let call = |arguments: &str| json!({ "role": "assistant", "tool_calls": [{ "id": "1", "function": { "name": "f", "arguments": arguments } }] });
        assert!(same(&call(r#"{"a": 1}"#), &call(r#"{"a":1}"#)) && !same(&call(r#"{"a":1}"#), &call(r#"{"a":2}"#)));
    }
}
