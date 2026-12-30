//! 从这台的 Friday 搬过来（`import.list` / `import.take` 里 `from` 是 Friday 的那些）：对话、模型、在线服务、密钥、记忆、MCP 服务、插件、设置（friday_settings.rs）。
//! 它的技能、命令、子智能体本来就直接读（skills.rs 的 friday_data_dir），数据搬过地方的才拷。Friday 那边只读，不改。
//!
//! 对话以外的打成和 `edith --pack` 一样的包，照 `edith --unpack` 放（pack.rs）。对话一段一个存档（sessions.rs）：
//! - 编号照旧（小写），再搬一次认得出来；搬过以后又在 Friday 里接着聊的，接上后面那截，两边都聊过的不动；
//! - 只搬正在看的那一支；子智能体自己的运行记录不搬（它交回的在）；附件、生成的图拷进 `uploads`；
//! - Friday 没记每一步什么时候做的：只留成败和增删行数，画不出时间线。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use friday_core::chat_models::{BlockKind, ChatMessage, Conversation, ToolEvent};
use friday_core::{archive, conversations, engines, secret_store::Vault};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sha2::Digest;

use crate::import::guarded;
use crate::pack::{self, Packing};
use crate::sessions::{self, Session};
use crate::{carry, desk, friday_settings, home, mind, skills, sqlite};

/// 数据在哪：FRIDAY_DATA_DIR；设置里搬过的（默认位置的 storage.json 记着）；默认的
fn data() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("FRIDAY_DATA_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let usual = skills::friday_data_dir()?;
    let moved = home::read_json(&usual.join("storage.json")).unwrap_or_default();
    let moved = moved["root"].as_str().map(str::trim).filter(|root| !root.is_empty()).map(|root| Path::new(root).join("Data"));
    Some(moved.unwrap_or(usual)).filter(|dir| !guarded(dir) && dir.is_dir())
}

/// 归 edith-friday 管的那几样（定时任务、助手、聊天工具……）由它去搬（edith.tools 的 `bring.*`）：告诉它数据在哪、归它和桌面端管的设置是什么。
/// 助手的在哪：Mac 版放在数据目录旁边单独一处；数据搬过地方的、Qt 版放在数据目录里
pub fn places() -> Value {
    let Some(data) = data() else { return Value::Null };
    let beside = data.with_file_name("Friday-Assistant").join("Assistant");
    let assistant = if beside.is_dir() { beside } else { data.join("Assistant") };
    json!({ "data": data, "assistant": assistant, "prefs": friday_settings::others(friday_settings::read(&data)) })
}

// MARK: 对话以外的

/// 新对话默认用哪个
fn usual_engine(dir: &Path) -> String {
    friday_settings::read(dir).get("defaultEngineID").and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn bundle(dir: &Path, list: bool, wanted: Option<&HashSet<String>>) -> Value {
    let mut packing = Packing::new(list, wanted, true);
    let vault = Vault::load(dir);
    let usual = if list { String::new() } else { usual_engine(dir) };
    let mut used = HashSet::new();
    for engine in engines::load(&dir.join("engines.json")).iter().filter(|engine| engine.disabled != Some(true)) {
        let key = vault.get(&engine.api_key_secret).unwrap_or("");
        packing.model(json!(engine), key, engine.id == usual);
        used.insert(engine.api_key_secret.clone());
    }
    let services = pack::services(&dir.join("capabilities.json"));
    packing.services(&services, |name| vault.get(name).map(str::to_string));
    used.extend(services.iter().filter_map(pack::service_secret));
    // 模型、在线服务用的跟着它们走，剩下的单列
    for name in vault.names().iter().filter(|name| !used.contains(*name)) {
        packing.secret(name, vault.get(name).unwrap_or(""));
    }
    for item in sqlite::rows(&dir.join("memory.db"), "memories") {
        if item.get("state").is_some_and(|state| state == "active") && item.get("text").is_some_and(|text| text != "") {
            let mut item = json!(item);
            item["pinned"] = json!(item["pinned"] == 1);
            packing.memory(&item);
        }
    }
    packing.servers(&home::read_json(&dir.join("mcp.json")).unwrap_or_default());
    packing.plugins(&dir.join("Plugins"));
    packing.skills(vec![(dir.join("Skills"), "")]);
    packing.defs("command", vec![(dir.join("Commands"), "")]);
    packing.defs("agent", vec![(dir.join("Agents"), "")]);
    packing.done()
}

// MARK: 对话

/// 列的时候只看这几样，说过的话跳过去不解析
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Head {
    id: String,
    title: Option<String>,
    updated_at: Value,
    working_directory: Option<String>,
    nodes: Vec<Node>,
    messages: Option<Vec<Node>>,
}

#[derive(Deserialize)]
struct Node {}

/// 存档里的日期：文本，或者 2001 年起的秒数
fn millis(date: &Value) -> i64 {
    match date {
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text).map_or(0, |date| date.timestamp_millis()),
        date => date.as_f64().map_or(0, |seconds| ((seconds + 978_307_200.0) * 1000.0) as i64),
    }
}

/// 这台已有的会话各在哪（所有目录的）
fn known() -> HashMap<String, PathBuf> {
    let projects = std::fs::read_dir(home::dir().join("projects")).into_iter().flatten().flatten();
    let files = projects.filter_map(|project| std::fs::read_dir(project.path().join("sessions")).ok()).flatten().flatten();
    let files = files.map(|file| file.path()).filter(|path| path.extension().is_some_and(|kind| kind == "jsonl"));
    files.filter_map(|path| Some((path.file_stem()?.to_string_lossy().into_owned(), path))).collect()
}

fn key(id: &str) -> String {
    pack::hash(&format!("session|{}", id.to_lowercase()))
}

/// Friday 那边后来又聊过（搬过来的存档，文件时间就是那边最后聊的时间）
fn later(updated: i64, ours: &Path) -> bool {
    let changed = std::fs::metadata(ours).and_then(|about| about.modified());
    let changed = changed.map_or(0, |time| chrono::DateTime::<chrono::Utc>::from(time).timestamp_millis());
    updated > changed + 2000
}

/// 存档里的每一段：先只认个头，要用的再整个解析——存档有几百兆的，一次全解析出来要占几倍的内存
fn heads(text: &str) -> Vec<(Head, &RawValue)> {
    let all: Vec<&RawValue> = serde_json::from_str(text).unwrap_or_default();
    let mut all: Vec<(Head, &RawValue)> = all.into_iter().filter_map(|raw| Some((serde_json::from_str(raw.get()).ok()?, raw))).collect();
    all.retain(|(talk, _): &(Head, _)| !talk.id.is_empty() && !(talk.nodes.is_empty() && talk.messages.as_ref().is_none_or(Vec::is_empty)));
    all.sort_by_key(|(talk, _)| std::cmp::Reverse(millis(&talk.updated_at)));
    all
}

fn archive_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("conversations.json")).unwrap_or_default()
}

fn whole(raw: &RawValue) -> Option<Conversation> {
    conversations::normalize(vec![serde_json::from_str(raw.get()).ok()?], &[]).pop()
}

fn talks(dir: &Path) -> Vec<Value> {
    let text = archive_text(dir);
    let (mut all, known) = (heads(&text), known());
    all.retain(|(talk, raw)| {
        let Some(ours) = known.get(&talk.id.to_lowercase()) else { return true };
        // 真又聊过的少：这时才整个读出来比
        later(millis(&talk.updated_at), ours) && {
            let (Some(theirs), Some(ours)) = (whole(raw), Session::read(ours)) else { return false };
            carry::compare(&history(&theirs, &mut |media| Some(stored(dir, media)?.1)), Some(&ours.history)) == "more"
        }
    });
    let one = |(talk, _): &(Head, _)| {
        let day = chrono::DateTime::from_timestamp_millis(millis(&talk.updated_at)).unwrap_or_default().with_timezone(&chrono::Local);
        let at = talk.working_directory.as_deref().filter(|at| !at.is_empty()).unwrap_or("~");
        let title = talk.title.as_deref().filter(|title| !title.is_empty()).unwrap_or("新对话");
        json!({ "id": key(&talk.id), "kind": "session", "name": title, "text": format!("{} · {at}", day.format("%Y-%m-%d %H:%M")) })
    };
    all.iter().map(one).collect()
}

/// 一个附件：在 Friday 那边的哪、拷到这边的哪（同一个每次都是同一处）。出不了它的 Media
fn stored(dir: &Path, media: &Value) -> Option<(PathBuf, PathBuf)> {
    let relative = Path::new(media["relativePath"].as_str()?);
    let plain = relative.components().all(|part| matches!(part, std::path::Component::Normal(_)));
    let from = dir.join("Media").join(relative);
    if !plain || !from.is_file() {
        return None;
    }
    let id: String = sha2::Sha256::digest(media["relativePath"].as_str()?).iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    Some((from, home::dir().join("uploads").join(id).join(relative.file_name()?)))
}

fn text<'a>(extra: &'a Map<String, Value>, key: &str) -> &'a str {
    extra.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 一段对话 → 存档的历史（正在看的那一支）。place：附件放在这边的哪
fn history(talk: &Conversation, place: &mut dyn FnMut(&Value) -> Option<PathBuf>) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    for at in archive::path_indices(talk) {
        let message = &talk.nodes[at];
        if message.extra.get("hookBlocked") == Some(&json!(true)) {
            continue;
        }
        if message.role == "user" {
            all.extend(said(message, place));
        } else {
            answered(message, place, &mut all);
        }
    }
    all
}

fn said(message: &ChatMessage, place: &mut dyn FnMut(&Value) -> Option<PathBuf>) -> Option<Value> {
    let (mut words, mut files) = (Vec::new(), Vec::new());
    for block in &message.blocks {
        match &block.kind {
            BlockKind::Text(text) => words.push(text.as_str()),
            BlockKind::Media(media) => files.extend(place(media).map(|path| path.display().to_string())),
            _ => {}
        }
    }
    let words = words.join("\n\n");
    // 打的是「/命令」：交给模型的是展开的那段
    let whole = text(&message.extra, "commandPrompt");
    let mut content = if whole.is_empty() { words.clone() } else { whole.to_string() };
    if !files.is_empty() {
        content += &format!("\n\n（附件，在这台机器上：{}）", files.join("、"));
    }
    if content.trim().is_empty() {
        return None;
    }
    let mut one = json!({ "role": "user", "content": content, mind::AT: millis(message.extra.get("createdAt").unwrap_or(&Value::Null)) });
    if !whole.is_empty() {
        one[mind::TYPED] = json!(words);
    }
    Some(one)
}

/// 一条回答：一步一步拆成「说的、叫的工具」和各个结果
fn answered(message: &ChatMessage, place: &mut dyn FnMut(&Value) -> Option<PathBuf>, all: &mut Vec<Value>) {
    let blank = || json!({ "role": "assistant", "content": "" });
    let add = |one: &mut Value, key: &str, more: &str| {
        let had = one[key].as_str().unwrap_or("");
        one[key] = json!(if had.is_empty() { more.to_string() } else { format!("{had}\n\n{more}") });
    };
    let start = all.len();
    let (mut one, mut results, mut steps, mut elsewhere) = (blank(), Vec::new(), Vec::new(), Vec::new());
    for block in &message.blocks {
        // 叫过工具了：后面说的是下一段
        if !results.is_empty() && !matches!(&block.kind, BlockKind::Tool(_)) {
            all.push(std::mem::replace(&mut one, blank()));
            all.append(&mut results);
        }
        match &block.kind {
            BlockKind::Thinking(text) if !text.trim().is_empty() => add(&mut one, "reasoning_content", text),
            BlockKind::Text(text) if !text.trim().is_empty() => add(&mut one, "content", text),
            BlockKind::Media(media) => {
                if let Some(line) = shown(media, place) {
                    add(&mut one, "content", &line);
                }
            }
            BlockKind::Tool(tool) => {
                let ok = tool.status == "succeeded";
                let result = Some(text(&tool.extra, "modelResult")).filter(|text| !text.is_empty()).unwrap_or(&tool.result);
                // Claude Code 自己跑的：只显示，不是我们叫的
                if tool.extra.get("external") == Some(&json!(true)) {
                    let offset = one["content"].as_str().unwrap_or("").chars().count();
                    elsewhere.push(json!({ "id": tool.id, "name": tool.name, "input": tool.arguments, "output": result, "offset": offset,
                        "status": if ok { "success" } else { "failed" } }));
                    continue;
                }
                if !one["tool_calls"].is_array() {
                    one["tool_calls"] = json!([]);
                }
                one["tool_calls"].as_array_mut().unwrap().push(json!({ "id": tool.id, "type": "function",
                    "function": { "name": tool.name, "arguments": arguments(tool) } }));
                let result = if tool.status == "denied" { format!("用户没批准。{result}") } else { result.to_string() };
                results.push(json!({ "role": "tool", "tool_call_id": tool.id, "name": tool.name, "content": result }));
                let mut step = json!({ "type": "tool", "call": tool.id, "ok": ok });
                let lines = |key: &str| tool.extra.get(key).and_then(Value::as_u64).unwrap_or(0);
                if lines("linesAdded") + lines("linesRemoved") > 0 {
                    step["lines"] = json!({ "added": lines("linesAdded"), "removed": lines("linesRemoved") });
                }
                let media = || tool.extra.get("media").and_then(Value::as_array).into_iter().flatten();
                if !tool.name.starts_with("generate_") {
                    let files: Vec<String> = media().filter_map(|media| Some(place(media)?.display().to_string())).collect();
                    if !files.is_empty() {
                        step["media"] = json!(files);
                    }
                }
                steps.push(step);
                // 画出来的图在工具的卡片里：接着写成一行图
                if tool.name.starts_with("generate_") {
                    let made: Vec<String> = media().filter_map(|media| shown(media, place)).collect();
                    if !made.is_empty() {
                        all.push(std::mem::replace(&mut one, blank()));
                        all.append(&mut results);
                        add(&mut one, "content", &made.join("\n\n"));
                    }
                }
            }
            _ => {}
        }
    }
    if !elsewhere.is_empty() {
        one[mind::EXTERNAL_TOOLS] = json!(elsewhere);
    }
    if one != blank() {
        all.push(one);
    }
    all.append(&mut results);
    let (stopped, error) = (message.extra.get("stoppedByUser") == Some(&json!(true)), text(&message.extra, "error"));
    if stopped || !error.is_empty() {
        let at = message.extra.get("finishedAt").or(message.extra.get("createdAt")).map_or(0, millis);
        steps.push(json!({ "type": "end", "at": at, "stopped": stopped, "error": (!error.is_empty()).then_some(error) }));
    }
    // 一个字都没回的记在问的那句上
    let from = if all[start..].iter().any(|one| one["role"] == "assistant") { start } else { start.saturating_sub(1) };
    let last = all[from..].iter().rposition(|one| one["role"] == "assistant");
    if let Some(stats) = message.stats.as_ref().and_then(|stats| spent(&stats.extra))
        && let Some(at) = last
    {
        all[from + at][mind::STATS] = json!({ "turn": stats });
    }
    mind::close(&mut all[from..], steps);
}

/// 画出来的、做出来的：图写成一行图，别的写成链接
fn shown(media: &Value, place: &mut dyn FnMut(&Value) -> Option<PathBuf>) -> Option<String> {
    let path = place(media)?.display().to_string().replace(' ', "%20");
    let name = media["fileName"].as_str().unwrap_or("文件").replace(['[', ']'], "");
    Some(format!("{}[{name}]({path})", if media["kind"] == "image" { "!" } else { "" }))
}

/// 参数要是一个 JSON 对象，接口才收
fn arguments(tool: &ToolEvent) -> String {
    match serde_json::from_str::<Value>(&tool.arguments) {
        Ok(Value::Object(_)) => tool.arguments.clone(),
        _ if tool.arguments.trim().is_empty() => "{}".into(),
        _ => json!({ "arguments": tool.arguments }).to_string(),
    }
}

/// 这一轮用了多少（`x_edith_stats` 的 turn）
fn spent(stats: &Map<String, Value>) -> Option<Value> {
    let number = |key: &str| stats.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let (made, speed, first) = (number("tokenCount"), number("tokensPerSecond"), number("firstTokenSeconds"));
    (made > 0.0).then(|| {
        json!({ "model": text(stats, "engineName"), "requests": 1, "promptTokens": number("promptTokenCount") as i64, "generatedTokens": made as i64,
            "cachedTokens": number("cachedTokenCount") as i64, "generateTime": if speed > 0.0 { made / speed } else { 0.0 }, "promptTime": first,
            "waits": i64::from(first > 0.0) })
    })
}

/// 那个目录早没了：对话放到家目录，不然哪都列不出来。没插上的盘不算，插上就有了
fn lost(at: &Path) -> bool {
    let disk = at.strip_prefix("/Volumes").ok().and_then(|rest| rest.iter().next()).map(|name| Path::new("/Volumes").join(name));
    let disk = disk.or_else(|| at.ancestors().last().map(Path::to_path_buf));
    !at.is_dir() && disk.is_some_and(|disk| disk.is_dir())
}

/// 搬一段。返回放好了没有（两边都聊过的、没有新的不动）
fn bring(dir: &Path, talk: &Conversation, ours: Option<&PathBuf>, engines: &[engines::EngineConfig]) -> Result<bool, String> {
    let id = talk.id.to_lowercase();
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err("编号不对".into());
    }
    let mut files = Vec::new();
    let history = history(talk, &mut |media| {
        let (from, to) = stored(dir, media)?;
        files.push((from, to.clone()));
        Some(to)
    });
    let (updated, had) = (talk.updated_at.as_ref().map_or(0, millis), ours.and_then(|path| Session::read(path)));
    if history.is_empty() || (had.is_some() && carry::compare(&history, had.as_ref().map(|had| &had.history[..])) != "more") {
        return Ok(false);
    }
    // 附件先放好：对话一出现图就在
    for (from, to) in files.iter().filter(|(_, to)| !to.exists()) {
        let copied = std::fs::create_dir_all(to.parent().unwrap()).and_then(|()| std::fs::copy(from, to));
        copied.map_err(|error| format!("附件拷不过来，{}", home::why(&error)))?;
    }
    let at = carry::place(Some(text(&talk.extra, "workingDirectory").trim()).filter(|at| !at.is_empty()).unwrap_or("~"));
    let at = if lost(&at) { carry::place("~") } else { at };
    let path = ours.cloned().unwrap_or_else(|| {
        let project = home::project_key(&home::find_workspace(&at));
        home::dir().join("projects").join(project).join("sessions").join(format!("{id}.jsonl"))
    });
    let mut lines = Vec::new();
    let more = had.is_some();
    if !more {
        let created = chrono::DateTime::from_timestamp_millis(talk.created_at.as_ref().map_or(updated, millis)).unwrap_or_default();
        let created = created.with_timezone(&chrono::Local).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        let title = talk.title.as_deref().filter(|title| !["", "新对话"].contains(title)).map(str::to_string);
        let title = title.unwrap_or_else(|| sessions::first_user_text(&history).chars().take(40).collect());
        lines.push(json!({ "type": "meta", "id": id, "cwd": crate::tools::strip_verbatim(&at), "created": created }));
        lines.push(json!({ "type": "title", "title": title }));
    }
    let known = had.map_or(0, |had| had.history.len());
    lines.extend(history[known..].iter().map(|message| json!({ "type": "message", "message": message })));
    let all: String = lines.iter().map(|line| format!("{line}\n")).collect();
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(path.parent().unwrap())?;
        // 新的先写在旁边：写到一半不会成一段残的
        let half = path.with_extension("half");
        let to = if more { &path } else { &half };
        let mut file = std::fs::OpenOptions::new().create(true).append(more).write(!more).truncate(!more).open(to)?;
        file.write_all(if more { format!("\n{all}") } else { all }.as_bytes())?;
        if updated > 0 {
            let _ = file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(updated as u64));
        }
        drop(file);
        if more { Ok(()) } else { std::fs::rename(&half, &path) }
    };
    write().map_err(|error| home::why(&error))?;
    if !more {
        let engine = engines.iter().find(|engine| engine.id == text(&talk.extra, "engineID"));
        desk::adopt(
            &id,
            &json!({ "mode": talk.extra.get("permissionMode"), "thinking": talk.extra.get("thinking"), "team": talk.extra.get("teamMode"),
            "engine": engine.map(|engine| json!({ "title": engine.title, "model": engine.model, "baseURL": engine.base_url })) }),
        )?;
        if talk.extra.get("pinned") == Some(&json!(true)) {
            desk::pin(&id, true)?;
        }
    }
    Ok(true)
}

// MARK: 列、搬

/// 能搬的，写法同 import.list。quiet：自己找的那次——密钥不一样的、这边也改过的设置不列，免得没人看着就换了
pub fn list(quiet: bool) -> Vec<Value> {
    let Some(dir) = data() else { return Vec::new() };
    let mut all = talks(&dir);
    all.extend(pack::items(&bundle(&dir, true, None)).unwrap_or_default());
    all.extend(friday_settings::items(&dir));
    all.retain(|item| !quiet || (item["kind"] != "key" && item["careful"] != true));
    for item in &mut all {
        item["from"] = json!("Friday");
        item["file"] = json!("");
        for own in ["mark", "url", "here"] {
            item.as_object_mut().unwrap().remove(own);
        }
    }
    all
}

/// 搬挑了的：各几个、没成的
pub fn take(wanted: &HashSet<String>) -> Value {
    let Some(dir) = data() else { return json!({}) };
    // 模型先放好：对话要认它用的是哪个
    let mut done = pack::unpack(&bundle(&dir, false, Some(wanted)), "import:Friday").unwrap_or_else(|error| json!({ "failed": [error] }));
    let mut count = 0;
    if talks(&dir).iter().any(|item| item["id"].as_str().is_some_and(|id| wanted.contains(id))) {
        let (known, engines) = (known(), engines::load(&dir.join("engines.json")));
        let text = archive_text(&dir);
        let all = heads(&text).into_iter().filter(|(talk, _)| wanted.contains(&key(&talk.id)));
        for talk in all.filter_map(|(_, raw)| whole(raw)) {
            match bring(&dir, &talk, known.get(&talk.id.to_lowercase()), &engines) {
                Ok(put) => count += i32::from(put),
                Err(error) => {
                    let title = talk.title.as_deref().unwrap_or("新对话");
                    done["failed"].as_array_mut().unwrap().push(json!(format!("对话「{title}」：{error}")));
                }
            }
        }
    }
    done["session"] = json!(count);
    let (count, failed) = friday_settings::take(&dir, wanted);
    done["setting"] = json!(count);
    done["failed"].as_array_mut().unwrap().extend(failed.into_iter().map(Value::from));
    done
}
