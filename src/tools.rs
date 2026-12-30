//! 大脑自带的工具（不靠能力就有的）：时间、列目录、读 / 写 / 改文件、按名字找、按内容搜、按关键词搜、跑命令、搜网页、看网页（web.rs）。
//! 工具定义和说明来自 friday-core 的 tool_defs + prompts-tools.md，执行用 tool_files / file_edit / file_search / shell_rules。

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use friday_core::file_edit::Edit;
use friday_core::tool_files::{self, Change, ToolError};
use friday_core::{file_search, launch, shell_rules, tool_defs};
use serde_json::{Map, Value};

use crate::home;

/// 大脑自带的工具（顺序就是给模型的顺序）
pub const BUILTINS: &[&str] = &[
    "get_current_time",
    "list_directory",
    "read_file",
    "find_files",
    "search_files",
    "search_keywords",
    "write_file",
    "edit_file",
    "run_shell",
    "web_search",
    "fetch_url",
];

/// 同 Friday v2.92：按需给的自带工具（搜网页、看网页：.51 上约四分之一的对话用到；在按需清单的「网页」组里）
pub const DEFERRED: &[&str] = &["web_search", "fetch_url"];
/// 同 Friday v2.92：不再给模型的（时间附在交来的话后面：mind::now_note）；旧名照样能调
pub const RETIRED: &[&str] = &["get_current_time"];

/// 自带工具的定义（全部的：设置里列的、执行时核对参数用）
pub fn specs() -> Vec<Value> {
    let builtins = tool_defs::builtins(&Default::default(), None);
    BUILTINS.iter().filter_map(|name| builtins.iter().find(|tool| tool.name == *name).map(|tool| tool.spec.clone())).collect()
}

/// 一直给模型的自带工具
pub fn given_specs() -> Vec<Value> {
    specs()
        .into_iter()
        .filter(|spec| spec["function"]["name"].as_str().is_some_and(|name| !DEFERRED.contains(&name) && !RETIRED.contains(&name)))
        .collect()
}

/// 按需给的自带工具
pub fn deferred_specs() -> Vec<Value> {
    specs().into_iter().filter(|spec| spec["function"]["name"].as_str().is_some_and(|name| DEFERRED.contains(&name))).collect()
}

/// 一次工具调用的结果
pub struct Outcome {
    pub ok: bool,
    pub text: String,
}

thread_local! {
    /// 这一步（write_file / edit_file / run_shell）加了几行、删了几行：brain 在发 result 事件时取走（卡片上的「+N −M」）
    static LINES: std::cell::Cell<Option<[usize; 2]>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// 这一步交给模型看的图片（browser_screenshot；v2.96 起还有 read_file 读到的图片）：brain 跟在工具结果后面发给能看图的模型
    static IMAGES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// v2.96 这一步的模型看不看得到图（brain 调工具前设）：read_file 读到图片时据此说图跟在后面，还是叫它用 analyze_image
    static VISION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// 这一步没做成像是因为没有网，再做一次也不会做成两遍（搜网页、看网页、连 MCP 服务）：做不了的是什么。brain 看是不是真没网，是就等通了再做
    static AWAY: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub fn note_away(what: String) {
    AWAY.set(Some(what));
}

pub fn take_away() -> Option<String> {
    AWAY.take()
}

/// brain 调这一步的工具前设：模型看不看得到图
pub fn set_vision(vision: bool) {
    VISION.with(|cell| cell.set(vision));
}

/// v2.96 read_file 读到图片（同 Friday）：模型能看图就跟在工具结果后面交给它，看不了才叫它用 analyze_image
fn read_image(path: &str) -> Outcome {
    if let Err(why) = crate::pictures::check(path) {
        return Outcome::failed(format!("这张图看不了：{why}"));
    }
    note_media(path);
    if VISION.with(std::cell::Cell::get) {
        note_image(path);
        Outcome::ok("这是图片文件，图片跟在后面给你看了。")
    } else {
        Outcome::ok("这是图片文件。当前模型看不了图：要理解内容请调用 analyze_image。")
    }
}

thread_local! {
    /// 这一步读到的、写出来的图片、声音、视频（这台上的路径）：brain 随结果报出去，界面接在这一步下面放出来
    static MEDIA: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 一步最多报几个：解开一包素材、拆成一帧帧的，不把对话刷满
const MEDIA_MOST: usize = 9;

/// 是图片、声音还是视频（看后缀）；别的是 None
pub fn media_kind(path: &str) -> Option<&'static str> {
    if crate::pictures::named(path) {
        return Some("图片");
    }
    let kind = Path::new(path).extension()?.to_str()?.to_lowercase();
    match kind.as_str() {
        "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "aif" | "aiff" | "caf" => Some("音频"),
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => Some("视频"),
        _ => None,
    }
}

/// 这一步读到、写出来一个文件：能放给人看、听的才记
pub fn note_media(path: &str) {
    MEDIA.with_borrow_mut(|media| {
        if media_kind(path).is_some() && media.len() < MEDIA_MOST && !media.iter().any(|one| one == path) && Path::new(path).is_file() {
            media.push(path.to_string());
        }
    });
}

pub fn take_media() -> Vec<String> {
    MEDIA.take()
}

/// read_file 读到声音、视频（同 Friday）：放给用户，模型要知道内容用能听、能看的工具
fn read_media(kind: &str, path: &str) -> Outcome {
    note_media(path);
    let how =
        if kind == "视频" { "要理解内容请调用 analyze_video" } else { "要知道里面说了什么请调用 transcribe_audio" };
    Outcome::ok(format!("这是{kind}文件，已经放给用户了。{how}。"))
}

/// 这一步有张图要给模型看（这台上的路径）
pub fn note_image(path: &str) {
    IMAGES.with(|images| images.borrow_mut().push(path.to_string()));
}

/// 取走这个线程上记下的图片
pub fn take_images() -> Vec<String> {
    IMAGES.with(|images| std::mem::take(&mut *images.borrow_mut()))
}

/// 取走这个线程上一步记下的增删行数
pub fn take_lines() -> Option<[usize; 2]> {
    LINES.with(|lines| lines.take())
}

fn note_lines(added: usize, removed: usize) {
    LINES.with(|lines| lines.set(Some([added, removed])));
}

/// 去掉 Windows 的 \\?\ 前缀（UNC 的不动）
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

/// 一个文本文件现在的全文（没有、太大、不是文字的当空）
fn text_of(path: &str) -> String {
    let file = Path::new(path);
    if std::fs::metadata(file).is_ok_and(|meta| meta.len() <= 1 << 20) {
        std::fs::read(file).ok().and_then(|data| crate::charset::decode(&data)).map(|found| found.0).unwrap_or_default()
    } else {
        String::new()
    }
}

impl Outcome {
    fn ok(text: impl Into<String>) -> Self {
        Outcome { ok: true, text: text.into() }
    }

    fn failed(text: impl Into<String>) -> Self {
        Outcome { ok: false, text: text.into() }
    }
}

impl From<Result<String, ToolError>> for Outcome {
    fn from(result: Result<String, ToolError>) -> Self {
        match result {
            Ok(text) => Outcome::ok(text),
            Err(error) => Outcome::failed(error.message()),
        }
    }
}

/// 相对路径按工作目录、~ 按家目录
pub fn resolve(path: &str, cwd: &Path) -> PathBuf {
    let path = path.trim();
    if path == "~" {
        return home::user_home();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home::user_home().join(rest);
    }
    let given = Path::new(path);
    if given.is_absolute() { given.to_path_buf() } else { cwd.join(given) }
}

fn text<'a>(arguments: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn int(arguments: &Map<String, Value>, key: &str) -> Option<i64> {
    // 有的模型把数字写成字符串
    arguments.get(key).and_then(|value| value.as_i64().or_else(|| value.as_str().and_then(|text| text.trim().parse().ok())))
}

fn flag(arguments: &Map<String, Value>, key: &str) -> bool {
    arguments.get(key).and_then(|value| value.as_bool().or_else(|| value.as_str().map(|text| text == "true"))).unwrap_or(false)
}

/// 读过的文件：(会话, 路径) → 读的时候文件内容的 SHA-256。改已有的文件之前要读过、而且读完之后没被别人动过
/// （同 Claude Code：不加锁，撞上了才要它重读）
/// 会话读过的文件：会话 → {路径: 读到 / 写完时的 SHA-256}（只看过几段的后面跟着「 1-100,301-400/6000」：哪几行、一共多少行）；也存在 `<项目数据>/reads/<会话>.json`，-c / -r 接着时还认
static SEEN: LazyLock<Mutex<HashMap<String, HashMap<String, String>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn digest(path: &str) -> Option<String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).ok()?;
    Some(sha2::Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect())
}

fn reads_path(session: &str) -> PathBuf {
    home::project_dir().join("reads").join(format!("{session}.json"))
}

/// 这个会话读过的（内存里没有就从文件读）
fn seen(session: &str, path: &str) -> Option<String> {
    let mut all = SEEN.lock().unwrap();
    let entry = all
        .entry(session.to_string())
        .or_insert_with(|| home::read_json(&reads_path(session)).and_then(|value| serde_json::from_value(value).ok()).unwrap_or_default());
    entry.get(path).cloned()
}

/// 记下这个会话看到的样子。span：这次看全了的是哪几行；自己写完之后不给（原来只看过几段的，改完还是只看过几段）
fn remember(session: &str, path: &str, span: Option<[usize; 3]>) {
    let Some(hash) = digest(path) else { return };
    let before = seen(session, path).unwrap_or_default();
    let (had, parts) = before.split_once(' ').unwrap_or((&before, ""));
    let part = match span {
        None if parts.is_empty() => String::new(),
        None => format!(" {parts}"),
        // 已经看全了、没变过：再看一段还是看全了
        Some(_) if had == hash && parts.is_empty() => String::new(),
        Some([start, end, total]) => covered(if had == hash { parts } else { "" }, start, end, total),
    };
    let mut all = SEEN.lock().unwrap();
    let entry = all.entry(session.to_string()).or_default();
    entry.insert(path.to_string(), hash + &part);
    if !session.is_empty() {
        let _ = home::write_json(&reads_path(session), &serde_json::json!(entry));
    }
}

/// 看过的几段加上这一段（写成「 1-100,301-400/6000」）；从头到尾都看过了是空的
fn covered(parts: &str, start: usize, end: usize, total: usize) -> String {
    let mut all: Vec<(usize, usize)> = parts
        .split('/')
        .next()
        .unwrap_or("")
        .split(',')
        .filter_map(|part| part.split_once('-'))
        .filter_map(|(from, to)| Some((from.parse().ok()?, to.parse().ok()?)))
        .collect();
    if end >= start {
        all.push((start, end));
    }
    all.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (from, to) in all {
        match merged.last_mut() {
            Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
            _ => merged.push((from, to)),
        }
    }
    if total == 0 || merged.first().is_some_and(|first| first.0 == 1 && first.1 >= total) {
        return String::new();
    }
    let list: Vec<String> = merged.iter().map(|(from, to)| format!("{from}-{to}")).collect();
    format!(" {}/{total}", list.join(","))
}

/// 同一个文件一次只有一个在改：检查没被动过、读出来、写回去是一整件事，两个子智能体同时改不会盖掉一个
fn turn_for(path: &str) -> std::sync::Arc<Mutex<()>> {
    static TURNS: LazyLock<Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<()>>>>> = LazyLock::new(Mutex::default);
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut turns = TURNS.lock().unwrap();
    // 没人在用的不留着
    turns.retain(|_, turn| std::sync::Arc::strong_count(turn) > 1);
    turns.entry(real).or_default().clone()
}

/// 改之前：文件已经存在的，这个会话要读过、读完之后没变过；不行返回说明
/// whole：整份重写的，要看全了
fn stale(session: &str, path: &str, whole: bool) -> Option<String> {
    let current = digest(path)?;
    let seen = seen(session, path);
    let (hash, parts) = seen.as_deref().map(|seen| seen.split_once(' ').unwrap_or((seen, ""))).unzip();
    match hash {
        None => Some(format!("{path} 已经存在，还没读过：先 read_file 看一遍再改")),
        Some(seen) if seen != current => {
            Some(format!("{path} 在你上次读过之后被改过（可能是别的大脑、命令或用户）：先 read_file 重读，再在新内容上改"))
        }
        Some(_) => parts.filter(|parts| whole && !parts.is_empty()).map(|parts| {
            let (lines, total) = parts.split_once('/').unwrap_or((parts, "?"));
            let shown = if lines.is_empty() { "只看了开头".to_string() } else { format!("只看过第 {lines} 行") };
            format!("{path} 一共 {total} 行，{shown}，没有写：整份重写会丢掉没看过的。改几处用 edit_file；真要整份换掉，先把其余的读完")
        }),
    }
}

/// 跑一个自带工具（不是自带的返回 None）。session：这一轮在哪个会话（记它读过哪些文件）
/// 路径写成正斜杠的文字（Windows 也是）
pub fn slash_path(path: &Path) -> String {
    tool_files::slash(path)
}

pub fn run(
    name: &str,
    arguments: &Map<String, Value>,
    cwd: &Path,
    cancel: &AtomicBool,
    session: &str,
    private_ok: bool,
) -> Option<Outcome> {
    if !BUILTINS.contains(&name) {
        return None;
    }
    // 工具名对、参数用的是别家的叫法（file_path、old_string）
    let arguments = &friday_core::tool_aliases::canonical_arguments(name, arguments);
    // 必填参数缺了：照 Friday 的说法告诉模型。建一个空文件（__init__.py）不算缺
    let spec = specs().into_iter().find(|spec| spec["function"]["name"] == name)?;
    let mut missing = tool_defs::missing_required(&spec, arguments);
    if name == "write_file" && arguments.get("content").is_some_and(Value::is_string) {
        let target = resolve(text(arguments, "path").unwrap_or("."), cwd);
        missing.retain(|key| key != "content" || std::fs::metadata(&target).is_ok_and(|info| info.len() > 0));
    }
    if !missing.is_empty() {
        return Some(Outcome::failed(format!("缺少参数：{}", missing.join("、"))));
    }
    // Windows 上的工作目录可能带 \\?\ 前缀（canonicalize 出来的）：工具给模型看的、会话改动记的路径、命令前后的扫描都用不带前缀的
    let plain = strip_verbatim(cwd);
    let cwd = plain.as_path();
    // 干到一半工作目录没了（改名、盘拔了）：里面的一概不动，写文件会在原处另建一个空的
    if !["get_current_time", "web_search", "fetch_url"].contains(&name)
        && !cwd.is_dir()
        && (name == "run_shell" || resolve(text(arguments, "path").unwrap_or("."), cwd).starts_with(cwd))
    {
        return Some(Outcome::failed(format!(
            "工作目录 {} 现在找不到了（改名、删了，或者盘没接上），什么都没做。别换到别的目录接着干，先告诉用户",
            cwd.display()
        )));
    }
    let working = tool_files::slash(cwd);
    let path = |key: &str| tool_files::slash(&resolve(text(arguments, key).unwrap_or("."), cwd));
    let output = |result: Result<tool_files::Output, ToolError>| match result {
        Ok(output) => Outcome::ok(output.text),
        Err(error) => Outcome::failed(error.message()),
    };
    Some(match name {
        "get_current_time" => Outcome::ok(crate::clock::said()),
        "list_directory" => output(tool_files::list_directory(&path("path"), &working)),
        "read_file" => {
            let target = path("path");
            if crate::pictures::named(&target) && Path::new(&target).is_file() {
                return Some(read_image(&target));
            }
            if let Some(kind) = media_kind(&target).filter(|_| Path::new(&target).is_file()) {
                return Some(read_media(kind, &target));
            }
            let read = tool_files::read_file(&target, int(arguments, "offset"), int(arguments, "limit"), &working);
            if let Ok(read) = &read {
                remember(session, &target, read.span);
            }
            output(read)
        }
        "write_file" | "edit_file" => {
            let target = path("path");
            let turn = turn_for(&target);
            let _turn = turn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let whole = name == "write_file";
            if whole && Path::new(&target).is_dir() {
                return Some(Outcome::failed(format!("{target} 是个目录：path 要写到里面的文件名")));
            }
            if let Some(refusal) = tool_files::special(&target).or_else(|| stale(session, &target, whole)) {
                return Some(Outcome::failed(refusal));
            }
            let edit = if whole { None } else { Some(change(arguments)) };
            if let Some(Err(error)) = edit {
                return Some(Outcome::failed(format!("{error}。没有改")));
            }
            // 会话改动：第一次动它之前的样子记成基线（changes.rs）
            crate::changes::before_write(session, &target);
            let before = text_of(&target);
            let outcome = match edit {
                Some(Ok(edit)) => output(tool_files::edit_file(&target, &edit, &working)),
                _ => write_whole(&target, &arguments["content"]),
            };
            if outcome.ok {
                remember(session, &target, if whole { Some([1, usize::MAX, usize::MAX]) } else { None });
                crate::changes::after_write(session, &target);
                // 同时跑着的命令（并行的子智能体）不把它算成命令改的
                friday_core::file_changes::note_written(&target, &tool_files::slash(&home::user_home()));
                let counts = friday_core::line_diff::count_text(&before, &text_of(&target));
                note_lines(counts.added, counts.removed);
            }
            outcome
        }
        "find_files" => file_search::find_files(text(arguments, "pattern").unwrap_or(""), &path("path"), &working).into(),
        "search_files" => file_search::search_files(
            text(arguments, "pattern").unwrap_or(""),
            &path("path"),
            text(arguments, "glob").filter(|glob| !glob.is_empty()),
            flag(arguments, "ignore_case"),
            &working,
        )
        .into(),
        "search_keywords" => file_search::search_keywords(
            text(arguments, "keywords").unwrap_or(""),
            &path("path"),
            text(arguments, "glob").filter(|glob| !glob.is_empty()),
            flag(arguments, "match_case"),
            flag(arguments, "match_any"),
            &working,
        )
        .into(),
        "web_search" => crate::web::search(
            text(arguments, "query").unwrap_or(""),
            text(arguments, "time_range").unwrap_or(""),
            text(arguments, "language").unwrap_or(""),
            int(arguments, "count").unwrap_or(8).max(1) as usize,
        ),
        "fetch_url" => crate::web::fetch(text(arguments, "url").unwrap_or(""), int(arguments, "offset"), private_ok),
        "run_shell" => {
            // 会话改动：执行前后各看一遍，命令动了的文件记基线（changes.rs）
            let command = text(arguments, "command").unwrap_or("");
            let home_dir = tool_files::slash(&home::user_home());
            crate::changes::before_shell(session);
            let also: Vec<String> = match session {
                "" => Vec::new(),
                _ => crate::desk::chosen_prefs(session)
                    .dirs
                    .unwrap_or_default()
                    .iter()
                    .map(|dir| tool_files::slash(Path::new(dir)))
                    .collect(),
            };
            let (snapshot, spare) = std::thread::scope(|scope| {
                let spare = scope.spawn(|| match session {
                    "" => Default::default(),
                    _ => crate::changes::spare(command, &working, &also, &home_dir),
                });
                let snapshot = friday_core::file_changes::before_with(command, &working, &also, &home_dir, &working);
                (snapshot, spare.join().unwrap_or_default())
            });
            let outcome = run_shell(command, int(arguments, "timeout_seconds"), cwd, cancel);
            let (counts, changed) = friday_core::file_changes::after(&snapshot);
            crate::changes::note_shell(session, &changed, &spare);
            changed.iter().for_each(|one| note_media(&one.path));
            if let Some(counts) = counts {
                note_lines(counts.added, counts.removed);
            }
            outcome
        }
        _ => return None,
    })
}

/// write_file：content 该是文字，有的模型写 .json 时直接给了对象——照它的意思存，别存成空的
fn write_whole(path: &str, content: &Value) -> Outcome {
    let (content, note) = match content {
        Value::String(content) => (content.clone(), ""),
        Value::Object(_) | Value::Array(_) => (
            serde_json::to_string_pretty(content).unwrap_or_default() + "\n",
            "（content 给的是 JSON 不是文字：按键名排序、两格缩进存的；在意顺序和样子就把它写成文字再写一次）",
        ),
        other => (other.to_string(), ""),
    };
    match tool_files::write_file(path, &content) {
        Ok(output) => Outcome::ok(output.text + note),
        Err(error) => Outcome::failed(error.message()),
    }
}

/// edit_file 要改什么。少给一段的不猜：少了 new_text 当成空的就把那段删了
fn change(arguments: &Map<String, Value>) -> Result<Change, String> {
    let piece = |item: &Map<String, Value>, key: &str| match item.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(value @ (Value::Number(_) | Value::Bool(_))) => Ok(value.to_string()),
        Some(Value::Object(_) | Value::Array(_)) => Err(format!("{key} 要是文字")),
        _ if key == "new_text" => Err("少了 new_text（要删掉这段就写空的 \"\"）".to_string()),
        _ => Err(format!("少了 {key}")),
    };
    let one = |item: &Map<String, Value>| -> Result<Edit, String> {
        Ok(Edit { old_text: piece(item, "old_text")?, new_text: piece(item, "new_text")?, replace_all: flag(item, "replace_all") })
    };
    // 有的模型把数组写成了一段文字、只有一处时不套数组
    let edits = match arguments.get("edits") {
        Some(Value::String(text)) if !text.trim().is_empty() => {
            let parsed: Value =
                serde_json::from_str(text).map_err(|error| format!("edits 要是数组，给的这段文字也读不成 JSON（{error}）"))?;
            let wrapped = Map::from_iter([("edits".to_string(), parsed)]);
            friday_core::tool_aliases::canonical_arguments("edit_file", &wrapped)["edits"].clone()
        }
        Some(value) => value.clone(),
        None => Value::Null,
    };
    let edits = match edits {
        Value::Array(items) => items,
        item @ Value::Object(_) => vec![item],
        _ => Vec::new(),
    };
    if edits.is_empty() {
        let one = one(arguments)?;
        return Ok(Change::One { old_text: one.old_text, new_text: one.new_text, replace_all: one.replace_all });
    }
    let several: Result<Vec<Edit>, String> = edits
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item = item.as_object().ok_or("要是 {old_text, new_text}".to_string());
            item.and_then(one).map_err(|error| format!("edits 第 {} 处{error}", index + 1))
        })
        .collect();
    several.map(Change::Several)
}

/// 命令打的字：开头和结尾各留这么多字节，中间的不留（几十 MB 的输出全攒着要一两 GB 内存，反正最后也只交开头和结尾）
const SPOOL: usize = 1 << 20;

#[derive(Default)]
struct Spool {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: u64,
    /// 结果已经交了：再来的不留
    closed: bool,
}

impl Spool {
    fn push(&mut self, data: &[u8]) {
        if self.closed {
            return;
        }
        let (first, rest) = data.split_at(data.len().min(SPOOL - self.head.len()));
        self.head.extend_from_slice(first);
        self.tail.extend_from_slice(rest);
        if self.tail.len() > SPOOL * 2 {
            let extra = self.tail.len() - SPOOL;
            self.tail.drain(..extra);
            self.dropped += extra as u64;
        }
    }

    fn text(&self) -> String {
        if self.dropped == 0 {
            return crate::charset::output(&[&self.head[..], &self.tail[..]].concat());
        }
        // 同 tool_files::truncate 的样子；短一点，不会再被它截一次
        let most = tool_files::MAX_OUTPUT - 200;
        let (head, tail) = (crate::charset::output(&self.head), crate::charset::output(&self.tail));
        let from = tail.char_indices().rev().nth(most / 4 - 1).map_or(0, |(at, _)| at);
        let all = (self.head.len() + self.tail.len()) as u64 + self.dropped;
        format!(
            "{}\n…（已截断：一共 {}，只有开头和结尾；要看中间就写到文件里再分段读，或者缩小输出范围）…\n{}",
            head.chars().take(most * 3 / 4).collect::<String>(),
            tool_files::byte_count(all as i64),
            &tail[from..]
        )
    }
}

/// 跑命令：Unix 用登录时的 shell（$SHELL，没有用 /bin/sh），Windows 用 PowerShell；标准输出和错误按到达顺序合在一起；
/// 超时或被停下时整组进程一起结束
pub fn run_shell(command: &str, timeout: Option<i64>, cwd: &Path, cancel: &AtomicBool) -> Outcome {
    if command.trim().is_empty() {
        return Outcome::failed("command 是空的");
    }
    if let Some(refusal) = shell_rules::self_kill_refusal(command, "edith", std::process::id() as i64) {
        return Outcome::failed(refusal);
    }
    let timeout = Duration::from_secs(shell_rules::timeout_seconds(timeout) as u64);
    let mut process = shell_command(command);
    process.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).env("EDITH", "1");
    // 没有人坐在终端前面：要编辑器的（git commit 不带说明、rebase -i）、要翻页的、要在终端里问密码的马上报错或直接打出来，不干等。
    // 命令里自己写了的（EDITOR=… git …、-c core.editor）照它的
    for (name, value) in [("GIT_TERMINAL_PROMPT", "0"), ("PAGER", "cat"), ("GIT_PAGER", "cat"), ("TERM", "dumb")] {
        process.env(name, value);
    }
    for name in ["EDITOR", "VISUAL"] {
        process.env(name, NO_EDITOR);
    }
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        // 自己一个进程组：超时时连它起的子进程一起结束
        process.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match launch::spawn(&mut process) {
        Ok(child) => child,
        Err(error) => return Outcome::failed(format!("起不了命令行：{error}")),
    };
    let output = Arc::new(Mutex::new(Spool::default()));
    let mut readers = Vec::new();
    let pipes: Vec<Box<dyn Read + Send>> = [
        child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    for mut pipe in pipes {
        let output = output.clone();
        readers.push(std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(count) = pipe.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                output.lock().unwrap().push(&buffer[..count]);
            }
        }));
    }
    let started = Instant::now();
    // 为什么没有退出码
    let mut why = String::new();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(unix)]
                if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
                    why = format!("（被信号 {signal} 结束了）");
                }
                break status.code().map(i64::from);
            }
            Ok(None) => {}
            Err(_) => break None,
        }
        let stopped = cancel.load(Ordering::Relaxed);
        if stopped || started.elapsed() >= timeout {
            why = if stopped {
                "（用户停下了）".into()
            } else {
                let longer = if timeout.as_secs() < 600 { "要更久就把 timeout_seconds 调大（最多 600），" } else { "" };
                format!("（跑了 {} 秒还没完，已经结束它。{longer}一直开着的用 run_in_terminal）", timeout.as_secs())
            };
            kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    // 命令自己完了，它放到后台的（`服务 &`）可能还占着输出，等它放手就没有头了：再收一小会儿就走。
    // 读的线程留着接着读（读了就扔）：不读的话后台那个写满了会卡住，关掉的话它一写就死
    let settled = Instant::now();
    while readers.iter().any(|reader| !reader.is_finished())
        && settled.elapsed() < Duration::from_millis(500)
        && !cancel.load(Ordering::Relaxed)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let left = readers.iter().any(|reader| !reader.is_finished());
    let text = {
        let mut output = output.lock().unwrap();
        output.closed = true;
        output.text()
    };
    let mut result = shell_rules::result(code, &text);
    if !why.is_empty() {
        result = result.replacen("（超时或被终止）", &why, 1);
    }
    if left && code.is_some() {
        result.push_str("\n（它放到后台的还在跑，后面的输出这里看不到：要看输出、要能停，用 run_in_terminal 开）");
    }
    result.push_str(&shell_rules::hint(command, "edith"));
    Outcome { ok: code == Some(0), text: result }
}

/// 当编辑器用的：说一声就失败（git 会接着说提交没做成）
const NO_EDITOR: &str = "sh -c 'echo 这里开不了编辑器：提交说明用 -m 写在命令里，不改说明就加 -c core.editor=true >&2; exit 1'";

/// PowerShell 跑命令前先做的：
/// - 自带的两个模块（cat、ls、echo 都在里面）写明加载。不写它用到时自己挨个翻装过的模块找，装了 Azure 那种大包的机器上每条命令要十几秒，写明了不到 0.1 秒；
/// - 输出用 UTF-8。不说的话按系统的老代码页，中文不是问号就是乱码（下面当 UTF-8 读）
const POWERSHELL_FIRST: &str = "Import-Module Microsoft.PowerShell.Management, Microsoft.PowerShell.Utility -ErrorAction SilentlyContinue\n\
    try { [Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}\n";

fn shell_command(command: &str) -> Command {
    if cfg!(windows) {
        let mut process = Command::new("powershell.exe");
        process.args(["-NoProfile", "-NonInteractive", "-Command", &format!("{POWERSHELL_FIRST}{command}")]);
        process
    } else {
        let shell = std::env::var("SHELL").ok().filter(|shell| !shell.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let mut process = Command::new(shell);
        process.arg("-c").arg(command);
        process
    }
}

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &child.id().to_string()]).output();
    }
    let _ = child.kill();
}

/// 平台的说法（提示词里的平台参数）
pub fn shell_title() -> String {
    if cfg!(windows) {
        return "PowerShell".into();
    }
    let shell = std::env::var("SHELL").unwrap_or_default();
    Path::new(&shell)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "sh".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 读到的、命令写出来的图片、声音、视频报给界面；文字、删掉的、没动的不报；一下子很多个只报几个
    #[test]
    fn tells_what_can_be_seen_and_heard() {
        let _home = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("旧")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", root.with_extension("h")) };
        let does = |name: &str, arguments: Value| {
            take_media();
            let outcome = run(name, arguments.as_object().unwrap(), &root, &AtomicBool::new(false), "media", false).unwrap();
            let start = tool_files::slash(&std::fs::canonicalize(&root).unwrap());
            let given = tool_files::slash(&root);
            let names = |path: String| path.replace(&start, "").replace(&given, "");
            (outcome.ok, outcome.text, take_media().into_iter().map(names).collect::<Vec<_>>())
        };
        for (name, says) in [("说话.MP3", "transcribe_audio"), ("片子.mov", "analyze_video")] {
            std::fs::write(root.join(name), [0, 159, 146, 150]).unwrap();
            let (ok, text, media) = does("read_file", json!({ "path": name }));
            assert!(ok && text.contains("已经放给用户了") && text.contains(says), "{text}");
            assert_eq!(media, [format!("/{name}")]);
        }
        image::DynamicImage::new_rgb8(4, 3).save(root.join("图.png")).unwrap();
        assert_eq!(does("read_file", json!({ "path": "图.png" })).2, ["/图.png"]);
        std::fs::write(root.join("坏.png"), "不是图").unwrap();
        assert!(does("read_file", json!({ "path": "坏.png" })).2.is_empty());
        assert!(!does("read_file", json!({ "path": "没有.mp4" })).0);
        std::fs::write(root.join("旧/原来的.wav"), [0, 1, 2]).unwrap();
        let copy = |from: &str, to: &str| if cfg!(windows) { format!("Copy-Item {from} {to}") } else { format!("cp {from} {to}") };
        let made = does("run_shell", json!({ "command": format!("{}; echo 好 > 说明.txt", copy("片子.mov", "新的.mp4")) }));
        assert_eq!((made.0, made.2), (true, vec!["/新的.mp4".to_string()]), "{}", made.1);
        let gone = if cfg!(windows) { "Remove-Item 新的.mp4" } else { "rm 新的.mp4" };
        assert!(does("run_shell", json!({ "command": gone })).2.is_empty());
        let many = (0..12).map(|n| copy("图.png", &format!("帧{n}.png"))).collect::<Vec<_>>().join("; ");
        assert_eq!(does("run_shell", json!({ "command": many })).2.len(), MEDIA_MOST);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 改文件：几个子智能体同时改一个文件谁也不盖掉谁；只看过一段的不让整份重写；少给一段的不猜
    #[test]
    fn edits_do_not_lose_anything() {
        let _home = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", root.join("h")) };
        let does = |session: &str, name: &str, arguments: Value| {
            run(name, arguments.as_object().unwrap(), &root, &AtomicBool::new(false), session, false).unwrap()
        };
        let lines = |mark: &str| (0..8).map(|n| format!("{mark}{n}\n")).collect::<String>();
        std::fs::write(root.join("a.txt"), lines("旧")).unwrap();
        std::thread::scope(|scope| {
            for n in 0..8 {
                let does = &does;
                scope.spawn(move || {
                    let me = format!("edits-{n}");
                    for _ in 0..200 {
                        does(&me, "read_file", json!({ "path": "a.txt" }));
                        let edit = json!({ "path": "a.txt", "old_text": format!("旧{n}"), "new_text": format!("新{n}") });
                        if does(&me, "edit_file", edit).ok {
                            return;
                        }
                    }
                    panic!("第 {n} 个一直没改成");
                });
            }
        });
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), lines("新"));
        // 看过两段、中间没看：不让整份重写；补上就行
        let me = "edits-part";
        let whole = || does(me, "write_file", json!({ "path": "a.txt", "content": "短\n" }));
        does(me, "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 3 }));
        does(me, "read_file", json!({ "path": "a.txt", "offset": 6 }));
        assert!(whole().text.contains("只看过第 1-3,6-8 行"), "{}", whole().text);
        // 改一处不受影响；改完还是没看全
        assert!(does(me, "edit_file", json!({ "file_path": "a.txt", "old_string": "新0", "new_string": "0" })).ok);
        assert!(!whole().ok);
        does(me, "read_file", json!({ "path": "a.txt", "offset": 4, "limit": 2 }));
        assert!(whole().ok);
        let kept = || std::fs::read_to_string(root.join("a.txt")).unwrap();
        for (name, arguments) in [
            ("edit_file", json!({ "path": "a.txt", "old_text": "短" })),
            ("edit_file", json!({ "path": "a.txt", "edits": [{ "old_text": "短", "new_text": "长" }, { "old_text": "长" }] })),
            ("write_file", json!({ "path": "a.txt", "content": "" })),
            ("write_file", json!({ "path": ".", "content": "x" })),
        ] {
            assert!(!does(me, name, arguments).ok && kept() == "短\n");
        }
        assert!(does(me, "edit_file", json!({ "path": "a.txt", "edits": r#"[{"old_text":"短","new_text":1}]"# })).ok && kept() == "1\n");
        assert!(does(me, "write_file", json!({ "path": "b.json", "content": { "a": 1 } })).ok);
        assert_eq!(std::fs::read_to_string(root.join("b.json")).unwrap(), "{\n  \"a\": 1\n}\n");
        assert!(does(me, "write_file", json!({ "path": "__init__.py", "content": "" })).ok && root.join("__init__.py").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("b.json", root.join("link")).unwrap();
            does(me, "read_file", json!({ "path": "link" }));
            assert!(does(me, "write_file", json!({ "path": "link", "content": "真的\n" })).ok);
            assert!(root.join("link").is_symlink());
            assert_eq!(std::fs::read_to_string(root.join("b.json")).unwrap(), "真的\n");
            assert!(Command::new("mkfifo").arg(root.join("pipe")).status().unwrap().success());
            for (name, arguments) in [("read_file", json!({ "path": "pipe" })), ("write_file", json!({ "path": "pipe", "content": "x" }))] {
                assert!(does(me, name, arguments).text.contains("不是普通文件"));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 放到后台的不拖住：命令自己完了就回来，后台那个照样活着；没人坐在终端前面，编辑器马上失败
    #[cfg(unix)]
    #[test]
    fn a_background_child_does_not_hold_the_command() {
        let root = std::env::temp_dir().join(format!("edith-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let shell = |command: &str, seconds: i64| run_shell(command, Some(seconds), &root, &AtomicBool::new(false));
        let started = Instant::now();
        let done = shell("(sleep 1.5; echo 晚了; echo 活着 > 活着) & echo 起来了", 30);
        assert!(done.ok && done.text.contains("起来了") && done.text.contains("放到后台的还在跑"), "{}", done.text);
        assert!(started.elapsed() < Duration::from_millis(1400), "{:?}", started.elapsed());
        std::thread::sleep(Duration::from_millis(1800));
        assert!(root.join("活着").exists(), "没人读它的输出，它也不该死");
        let done = shell("echo 开头; sleep 30", 1);
        assert!(!done.ok && done.text.contains("跑了 1 秒还没完") && done.text.contains("开头"), "{}", done.text);
        let done = shell("$EDITOR x", 30);
        assert!(!done.ok || done.text.contains("开不了编辑器"), "{}", done.text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nothing_is_done_when_the_directory_is_gone() {
        let root = std::env::temp_dir().join(format!("edith-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let gone = root.join("改了名");
        let does =
            |name: &str, arguments: Value| run(name, arguments.as_object().unwrap(), &gone, &AtomicBool::new(false), "", false).unwrap();
        for (name, arguments) in [
            ("run_shell", json!({ "command": "touch 不该有" })),
            ("write_file", json!({ "path": "a.txt", "content": "x" })),
            ("write_file", json!({ "path": gone.join("a.txt"), "content": "x" })),
            ("list_directory", json!({ "path": "." })),
        ] {
            let done = does(name, arguments);
            assert!(!done.ok && done.text.contains("现在找不到了"), "{name}：{}", done.text);
        }
        // 别处的照样能看：好去找它改成了什么名字
        assert!(!gone.exists() && does("list_directory", json!({ "path": root })).ok);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_flood_of_output_keeps_both_ends() {
        let mut spool = Spool::default();
        spool.push("头一行\n".as_bytes());
        assert_eq!(spool.text(), "头一行\n");
        for _ in 0..1000 {
            spool.push(&[b'x'; 8192]);
        }
        spool.push("\n最后一行".as_bytes());
        assert!(spool.head.len() + spool.tail.len() <= SPOOL * 3);
        let text = spool.text();
        assert!(text.starts_with("头一行\n") && text.ends_with("\n最后一行") && text.contains("一共 8.2 MB"), "{}", &text[..60]);
        assert_eq!(tool_files::truncate(&text), text);
    }
}
