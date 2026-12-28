//! 会话：`~/.edith/projects/<工作目录>/sessions/<id>.jsonl`（不放在项目目录里：同一个目录几个大脑各写各的文件），
//! 存 OpenAI 格式的历史（不含 system）和几项元数据。
//!
//! **只追加**（同 Claude Code）：一行一条——`{"type":"meta",…}`（id、cwd、created、owner，后面的盖前面的）、
//! `{"type":"message","message":{…}}`、`{"type":"title","title":…}`、`{"type":"folds","marks":{…}}`（v2.86 较早的部分怎么交给模型，
//! 见 folds.rs；后面的盖前面的，reset 时清掉）、`{"type":"reset"}`（上下文压缩后历史整个换了：
//! 之前的作废，后面跟着新的全部）。两个大脑用 -c 接着同一个会话也不会互相盖掉，写到一半断电只丢最后半行。
//! 老的 `<id>.json`（整个文件重写的那种）读到时换成 `.jsonl`。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Map, Value, json};

use crate::home;

#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub created: String,
    pub updated: String,
    pub history: Vec<Value>,
    /// 谁的会话：空是主人的（终端、全权的能力）；权限不全的连接（中转的远程设备、收窄过的能力）只能用自己名下的
    pub owner: String,
    /// 在哪段会话下面（会话里开的，between.rs）；空是最外面的。上级删了的照最外面的算
    pub parent: String,
    /// 什么时候开在它下面的（毫秒：一口气开几段也分得出先后）
    pub born: i64,
    /// 这段会话专用的系统提示（接在主智能体的后面；建会话时能力给的，如 Friday 助手的人设）
    pub instructions: String,
    /// v2.86 较早的部分怎么交给模型（folds.rs；历史下标 → 标记）。history 是原样的
    pub folds: Map<String, Value>,
    /// 文件里已经有的（这个进程看到的）：存的时候只追加多出来的
    saved: Saved,
    /// 上一轮没存成、在内存里留着的（keep）
    kept: bool,
}

/// 没存成的（盘满了）：先在内存里留着，读这段会话就给它，之后哪次存成了补进文件
static KEPT: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Mutex::default);

/// 要退了：没存成的再试一次
pub fn flush() {
    let kept: Vec<Session> = KEPT.lock().unwrap().values().cloned().collect();
    for mut session in kept {
        let _ = session.save();
    }
}

#[derive(Debug, Clone, Default)]
struct Saved {
    exists: bool,
    history: Vec<Value>,
    title: String,
    cwd: String,
    owner: String,
    parent: String,
    instructions: String,
    folds: Map<String, Value>,
}

/// 分出去的另一支（Friday 改一条重发、切分支时存着的那份历史）记在这个名下：列表里不出现，-c 不接它
pub const ARCHIVED: &str = "#branch";

/// 会话 → 主人（事件按它分给能力，不每次读文件）
static OWNERS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 这个会话是谁的（空：主人的）
pub fn owner_of(id: &str) -> String {
    if let Some(owner) = OWNERS.lock().unwrap().get(id) {
        return owner.clone();
    }
    Session::load(id).map(|session| session.owner).unwrap_or_default()
}

fn dir() -> PathBuf {
    home::project_dir().join("sessions")
}

fn file(id: &str) -> PathBuf {
    dir().join(format!("{id}.jsonl"))
}

/// 正在做的那一轮（draft.rs）
pub fn going(id: &str) -> PathBuf {
    dir().join(format!("{id}.going"))
}

/// 旁边的 .going / .ledger 里有东西。空的是刚开出来还没写的（或者大脑正好死在这当口），没什么要接的，留给下一轮接着用
pub fn holds(path: &Path) -> bool {
    path.metadata().is_ok_and(|file| file.len() > 0)
}

/// 上一个大脑留下了东西的（没做完的一轮、没交回的、排着的）
pub fn unfinished() -> Vec<String> {
    let kept = |path: PathBuf| {
        let of = path.extension().is_some_and(|kind| kind == "going" || kind == "ledger") && holds(&path);
        path.file_stem().filter(|_| of).map(|id| id.to_string_lossy().into_owned())
    };
    let mut ids: Vec<String> =
        std::fs::read_dir(dir()).into_iter().flatten().flatten().filter_map(|entry| kept(entry.path())).filter(|id| exists(id)).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// 派出去还没交回的、还没轮到的话（ledger.rs）
pub fn ledger(id: &str) -> PathBuf {
    dir().join(format!("{id}.ledger"))
}

/// 删掉一段会话：存档、读过的文件、会话改动的基线、子 Agent 的运行记录（sessions.remove）
pub fn remove(id: &str) -> bool {
    if !valid(id) {
        return false;
    }
    let removed = std::fs::remove_file(file(id)).is_ok();
    let _ = std::fs::remove_file(going(id));
    let _ = std::fs::remove_file(ledger(id));
    let project = home::project_dir();
    let _ = std::fs::remove_file(project.join("reads").join(format!("{id}.json")));
    let _ = std::fs::remove_dir_all(project.join("agents").join(id));
    crate::changes::remove(id);
    crate::team::removed(id);
    KEPT.lock().unwrap().remove(id);
    OWNERS.lock().unwrap().remove(id);
    removed
}

/// 它下面的几段会话：先上后下，同一层先开的在前。besides 里的和它们下面的不算
pub fn below(id: &str, besides: &[String]) -> Vec<String> {
    let mut all = list();
    all.retain(|session| session.owner.is_empty() && !session.parent.is_empty() && !besides.contains(&session.id.to_lowercase()));
    all.sort_by_key(|session| session.born);
    let (mut order, mut at) = (vec![id.to_string()], 0);
    while at < order.len() {
        let kids: Vec<String> =
            all.iter().filter(|kid| kid.parent == order[at] && !order.contains(&kid.id)).map(|kid| kid.id.clone()).collect();
        order.extend(kids);
        at += 1;
    }
    order.split_off(1)
}

/// 有没有这段会话（不读它）
pub fn exists(id: &str) -> bool {
    valid(id) && (file(id).exists() || dir().join(format!("{id}.json")).exists())
}

/// 标题、目录、在谁下面（不解析对话）
pub fn head_of(id: &str) -> Option<Arc<Session>> {
    valid(id).then(|| head(&file(id))).flatten()
}

/// 会话 id 只认 uuid 的字符（防止拼出别的路径）
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

fn modified(path: &Path) -> Option<String> {
    let time = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(chrono::DateTime::<chrono::Local>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
}

impl Session {
    pub fn new(cwd: &str) -> Session {
        let now = now();
        Session {
            id: uuid::Uuid::new_v4().to_string(),
            title: String::new(),
            cwd: cwd.to_string(),
            created: now.clone(),
            updated: now,
            history: Vec::new(),
            owner: String::new(),
            parent: String::new(),
            born: 0,
            instructions: String::new(),
            folds: Map::new(),
            saved: Saved::default(),
            kept: false,
        }
    }

    pub fn load(id: &str) -> Option<Session> {
        if !valid(id) {
            return None;
        }
        if let Some(kept) = KEPT.lock().unwrap().get(id) {
            return Some(kept.clone());
        }
        let path = file(id);
        // 坏了几个字节的只丢那一行，别整段读不出来
        let read = |path: &Path| Some(Session::replay(id, &String::from_utf8_lossy(&std::fs::read(path).ok()?), modified(path)));
        // 有没有要补的：先看这个再读正文，倒过来的话正好在中间被别人补完了，就拿着没补的回去了
        let left = || [going(id), ledger(id)].iter().filter(|path| path.exists()).count();
        let before = left();
        let mut session = match read(&path) {
            Some(session) => session,
            None => Session::convert_legacy(id)?,
        };
        // 下面两样一次只一个补：界面重连时几个请求一起来读，后到的等先到的补完再读，不然看不到补的那句
        static MENDING: Mutex<()> = Mutex::new(());
        let _one = (before > 0).then(|| MENDING.lock().unwrap_or_else(|broken| broken.into_inner()));
        if before > 0 && left() < before {
            session = read(&path).unwrap_or(session);
        }
        // 大脑中途没了、没做完的那一轮：接进来（拿到锁以后存档可能刚被写过，重新读）
        if going(id).exists()
            && let Some(left) = crate::draft::adopt(going(id), &session.history)
        {
            session = read(&path).unwrap_or(session);
            session.history.extend(left.messages.iter().cloned());
            if left.messages.is_empty() || session.save().is_ok() {
                left.done();
            }
        }
        // 派出去没交回的、排着没轮到的话
        if ledger(id).exists()
            && let Some((messages, file)) = crate::ledger::left(id)
        {
            session = read(&path).unwrap_or(session);
            let empty = messages.is_empty();
            session.history.extend(messages);
            if empty || session.save().is_ok() {
                crate::draft::discard(&ledger(id), &file);
            }
        }
        OWNERS.lock().unwrap().insert(session.id.clone(), session.owner.clone());
        Some(session)
    }

    /// 存档里的样子，不补没做完的
    pub fn stored(id: &str) -> Option<Session> {
        Session::read(&file(id))
    }

    /// 别的目录里的一段（搬东西用，friday.rs）：只读，不补没做完的
    pub fn read(path: &Path) -> Option<Session> {
        let id = path.file_stem()?.to_string_lossy().into_owned();
        Some(Session::replay(&id, &String::from_utf8_lossy(&std::fs::read(path).ok()?), modified(path)))
    }

    /// 没存成：在内存里留着
    pub fn keep(&mut self) {
        self.kept = true;
        KEPT.lock().unwrap().insert(self.id.clone(), self.clone());
    }

    /// 一行行放一遍（坏的行跳过：多半是写到一半断了的最后一行）
    fn replay(id: &str, text: &str, updated: Option<String>) -> Session {
        let mut session = Session::new("");
        session.id = id.to_string();
        session.created.clear();
        let mut broken = false;
        for line in text.lines() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                broken |= !line.trim().is_empty();
                continue;
            };
            let field = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_string);
            match entry["type"].as_str() {
                Some("meta") => {
                    if let Some(cwd) = field("cwd") {
                        session.cwd = cwd;
                    }
                    if let Some(created) = field("created").filter(|_| session.created.is_empty()) {
                        session.created = created;
                    }
                    if let Some(owner) = field("owner") {
                        session.owner = owner;
                    }
                    if let Some(parent) = field("parent") {
                        session.parent = parent;
                        session.born = entry["born"].as_i64().unwrap_or(0);
                    }
                    if let Some(instructions) = field("instructions") {
                        session.instructions = instructions;
                    }
                }
                Some("message") => session.history.push(entry["message"].clone()),
                Some("reset") => {
                    session.history.clear();
                    session.folds.clear();
                }
                Some("title") => session.title = field("title").unwrap_or_default(),
                Some("folds") => session.folds = entry["marks"].as_object().cloned().unwrap_or_default(),
                _ => {}
            }
        }
        if broken {
            mend(&mut session.history);
        }
        session.updated = updated.unwrap_or_else(|| session.created.clone());
        session.saved = Saved {
            exists: true,
            history: session.history.clone(),
            title: session.title.clone(),
            cwd: session.cwd.clone(),
            owner: session.owner.clone(),
            parent: session.parent.clone(),
            instructions: session.instructions.clone(),
            folds: session.folds.clone(),
        };
        session
    }

    /// 老的整个文件那种（`<id>.json`）：读出来、换成只追加的
    fn convert_legacy(id: &str) -> Option<Session> {
        let legacy = dir().join(format!("{id}.json"));
        let value = home::read_json(&legacy)?;
        let mut session = Session::from_legacy(id, &value);
        session.save().ok()?;
        let _ = std::fs::remove_file(&legacy);
        Some(session)
    }

    /// 老格式的一个会话（整个 JSON）
    pub fn from_legacy(id: &str, value: &Value) -> Session {
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let mut session = Session::new(&text("cwd"));
        session.id = id.to_string();
        session.title = text("title");
        session.created = text("created");
        session.updated = text("updated");
        session.owner = text("owner");
        session.history = value.get("history").and_then(Value::as_array).cloned().unwrap_or_default();
        session
    }

    /// id 可以只给开头几位（命令行里方便）：唯一对得上就是它
    pub fn find(prefix: &str) -> Option<Session> {
        if let Some(session) = Session::load(prefix) {
            return Some(session);
        }
        let matches: Vec<String> = list().into_iter().map(|item| item.id).filter(|id| id.starts_with(prefix)).collect();
        if matches.len() == 1 { Session::load(&matches[0]) } else { None }
    }

    /// 换个名字。没聊什么：什么时候动过的照旧，列表里不跑到最前面去
    pub fn rename(&mut self, title: &str) -> Result<(), String> {
        let path = file(&self.id);
        let was = std::fs::metadata(&path).and_then(|meta| meta.modified());
        self.title = title.to_string();
        self.save()?;
        if let Ok(was) = was {
            // 改不了时间的盘：就算刚动过
            let _ = std::fs::File::options().append(true).open(&path).and_then(|file| file.set_modified(was));
        }
        Ok(())
    }

    /// 存：只把文件里还没有的追加上（历史整个换了的——上下文压缩——记一个 reset 再写全部）
    pub fn save(&mut self) -> Result<(), String> {
        self.updated = now();
        let mut all = KEPT.lock().unwrap();
        // 我手里这份是没存成的那份，别处已经替它存好了：照文件里现在有的接着追加，不然写两遍
        if self.kept
            && !all.contains_key(&self.id)
            && let Ok(text) = std::fs::read(file(&self.id))
        {
            self.saved = Session::replay(&self.id, &String::from_utf8_lossy(&text), None).saved;
        }
        if self.title.is_empty() {
            self.title = first_user_text(&self.history).chars().take(40).collect();
        }
        let mut lines: Vec<Value> = Vec::new();
        if !self.saved.exists
            || self.saved.cwd != self.cwd
            || self.saved.owner != self.owner
            || self.saved.parent != self.parent
            || self.saved.instructions != self.instructions
        {
            let mut meta = json!({ "type": "meta", "id": self.id, "cwd": self.cwd, "created": self.created });
            if !self.owner.is_empty() || self.saved.exists {
                meta["owner"] = json!(self.owner);
            }
            if !self.parent.is_empty() || self.saved.parent != self.parent {
                meta["parent"] = json!(self.parent);
                meta["born"] = json!(self.born);
            }
            if !self.instructions.is_empty() || self.saved.instructions != self.instructions {
                meta["instructions"] = json!(self.instructions);
            }
            lines.push(meta);
        }
        if self.saved.title != self.title {
            lines.push(json!({ "type": "title", "title": self.title }));
        }
        let known = self.saved.history.len();
        let appended = self.history.len() >= known && self.history[..known] == self.saved.history[..];
        let fresh: &[Value] = if appended {
            &self.history[known..]
        } else {
            // 历史整个换了（截短、换成另一支）：标记按下标记的，作废（下一轮重新整理）
            lines.push(json!({ "type": "reset" }));
            self.folds.clear();
            &self.history
        };
        lines.extend(fresh.iter().map(|message| json!({ "type": "message", "message": message })));
        if self.folds != self.saved.folds && !(self.folds.is_empty() && !appended) {
            lines.push(json!({ "type": "folds", "marks": self.folds }));
        }
        if !lines.is_empty() {
            let mut text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            // 上次写到一半断了（最后没有换行）：先换行，别接在那半行后面
            if !ends_with_newline(&file(&self.id)) {
                text.insert(0, '\n');
            }
            home::gone()?;
            std::fs::create_dir_all(dir()).map_err(|error| format!("建不了 {}：{}", dir().display(), home::why(&error)))?;
            let path = file(&self.id);
            // 一次写完一整段（O_APPEND：几个进程一起追加也不会交错在一行里）
            let failed = |error: std::io::Error| format!("{} 写不进去，{}", home::dir().display(), home::why(&error));
            let mut handle = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(failed)?;
            let before = handle.metadata().map(|meta| meta.len());
            if let Err(error) = handle.write_all(text.as_bytes()) {
                // 只写进去一半（盘满了）：退回去，不然下次整段再写一遍，前一半就重复了
                if let Ok(before) = before {
                    let _ = handle.set_len(before);
                }
                return Err(failed(error));
            }
        }
        if std::mem::take(&mut self.kept) {
            all.remove(&self.id);
            // 没存成那轮的草稿用不着了（正在做的那一轮锁着，拿不到，不会动它）
            if let Some(left) = crate::draft::adopt(going(&self.id), &self.history) {
                left.done();
            }
        }
        drop(all);
        self.saved = Saved {
            exists: true,
            history: self.history.clone(),
            title: self.title.clone(),
            cwd: self.cwd.clone(),
            owner: self.owner.clone(),
            parent: self.parent.clone(),
            instructions: self.instructions.clone(),
            folds: self.folds.clone(),
        };
        OWNERS.lock().unwrap().insert(self.id.clone(), self.owner.clone());
        Ok(())
    }

    pub fn summary(&self) -> Value {
        let mut value = json!({ "id": self.id, "title": self.title, "cwd": self.cwd, "created": self.created, "updated": self.updated });
        if !self.owner.is_empty() {
            value["owner"] = json!(self.owner);
        }
        if !self.parent.is_empty() {
            value["parent"] = json!(self.parent);
            value["born"] = json!(self.born);
        }
        value
    }

    /// 开在这段下面
    pub fn under(&mut self, parent: &str) {
        self.parent = parent.to_string();
        self.born = crate::mind::now_ms();
    }

    pub fn to_json(&self) -> Value {
        let mut value = self.summary();
        value["history"] = Value::Array(self.history.clone());
        value
    }
}

/// 中间丢了几条：叫了没有结果的工具补一条、没人叫的结果去掉，不然接口不收，这段会话再也说不了话
fn mend(history: &mut Vec<Value>) {
    let mut waiting: Vec<Value> = Vec::new();
    let mut whole = Vec::with_capacity(history.len());
    let lost = |call: Value| json!({ "role": "tool", "tool_call_id": call["id"], "name": call["function"]["name"], "content": "（存档里这条结果坏了，读不出来）" });
    for message in history.drain(..) {
        if message["role"] == "tool" {
            if let Some(at) = waiting.iter().position(|call| call["id"] == message["tool_call_id"]) {
                waiting.remove(at);
                whole.push(message);
            }
            continue;
        }
        whole.extend(waiting.drain(..).map(lost));
        waiting = message["tool_calls"].as_array().cloned().unwrap_or_default();
        whole.push(message);
    }
    whole.extend(waiting.into_iter().map(lost));
    *history = whole;
}

/// 文件是空的、不存在，或者最后一个字节是换行
fn ends_with_newline(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut handle) = std::fs::File::open(path) else { return true };
    if handle.seek(SeekFrom::End(-1)).is_err() {
        return true;
    }
    let mut last = [0u8; 1];
    handle.read_exact(&mut last).is_err() || last[0] == b'\n'
}

pub fn first_user_text(history: &[Value]) -> String {
    let text = history
        .iter()
        .find(|entry| entry.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|entry| entry[crate::mind::TYPED].as_str().or(entry["content"].as_str()))
        .unwrap_or("");
    crate::between::untagged(plain(text)).replace('\n', " ")
}

/// 用户那句原来的样子：去掉给模型看的
pub fn plain(text: &str) -> &str {
    // 能力交来、记下、补充的、助手替用户转达的：去掉给模型标来源的那一行（edith.input / note / interjection / relayed / confirmed；
    // 补充进来的转达有两行）
    let mut text = text;
    for _ in 0..2 {
        match text.split_once('\n') {
            Some((first, rest))
                if first.starts_with('（')
                    && first.ends_with('）')
                    && ["传来", "记下了下面这段", "补充了下面这段", "替用户转达的", "点了同意才发给你", "开着「自动继续」"]
                        .iter()
                        .any(|mark| first.contains(mark)) =>
            {
                text = rest;
            }
            _ => break,
        }
    }
    // 随话带的附件清单不进标题
    let text = text.split("\n\n（附件，在这台机器上：").next().unwrap_or(text);
    text.split("\n\n（发出时间：").next().unwrap_or(text)
}

/// 找内容里有这几个词的会话（主人的，新的在前，最多 50 段）：`{id, text}`，text 是最后一处的前后一段。只找用户的话和回答，不找工具结果
pub fn search(query: &str) -> Vec<Value> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let found = |entry: &Value| {
        let text = crate::folds::text_of(entry);
        let text = match entry["role"].as_str() {
            Some("user") => entry[crate::mind::TYPED].as_str().unwrap_or_else(|| plain(&text)),
            Some("assistant") => text.as_str(),
            _ => return None,
        };
        crate::history::snippet(text, &terms, 8, 40)
    };
    // 先在没解析的那行字里找：都有才解析（攒了一千段会话、几百 MB，全解析一遍要好几百毫秒）。带引号、反斜杠的存的时候变了样，不拿来筛
    let sieve: Vec<regex::bytes::Regex> = terms
        .iter()
        .filter(|term| !term.contains(['"', '\\']) && !term.contains(char::is_control))
        .filter_map(|term| regex::bytes::RegexBuilder::new(&regex::escape(term)).case_insensitive(true).build().ok())
        .collect();
    let in_file = |id: &str| {
        let data = std::fs::read(file(id)).ok()?;
        for line in data.split(|byte| *byte == b'\n').rev() {
            // 之前的作废了
            if line == RESET {
                return None;
            }
            if is_message(line)
                && sieve.iter().all(|term| term.is_match(line))
                && let Ok(entry) = serde_json::from_slice::<Value>(line)
                && let Some(text) = found(&entry["message"])
            {
                return Some(text);
            }
        }
        None
    };
    let hits = list().into_iter().filter(|session| session.owner != ARCHIVED).filter_map(|session| {
        let kept = KEPT.lock().unwrap().get(&session.id).cloned();
        let text = match kept {
            Some(kept) => kept.history.iter().rev().find_map(found),
            None => in_file(&session.id),
        };
        Some(json!({ "id": session.id, "text": text? }))
    });
    hits.take(50).collect()
}

/// 存档里的两种行（save 写的样子：键按字母排）
const RESET: &[u8] = br#"{"type":"reset"}"#;
fn is_message(line: &[u8]) -> bool {
    line.ends_with(br#""type":"message"}"#)
}

/// 历史的一段：`from` 到 `before` 之前；没给 `from` 的取最后 `limit` 条，再往前凑到一轮的开头（一轮不拆开给）
pub fn part(history: &[Value], from: Option<usize>, before: Option<usize>, limit: Option<usize>) -> std::ops::Range<usize> {
    let end = before.unwrap_or(history.len()).min(history.len());
    if let Some(from) = from {
        return from.min(end)..end;
    }
    let start = end.saturating_sub(limit.unwrap_or(end));
    if start == 0 || start == end {
        return start..end;
    }
    // 一轮的头一句记着时间；老的存档没记，就找最近的一句用户的话
    let opens =
        |marked: bool| history[..=start].iter().rposition(|item| if marked { item["x_edith_at"].is_i64() } else { item["role"] == "user" });
    opens(true).or_else(|| opens(false)).unwrap_or(0)..end
}

/// 目录里的一段会话
struct Found {
    id: String,
    /// 元数据（没有历史）；只有老格式的、读不了的没有
    head: Option<Arc<Session>>,
    /// 有要接进来的（中途没了的一轮、没轮到的话）、老格式的：要照读的规矩读一遍
    odd: bool,
}

/// 一趟看完一个目录里的会话：名字、时间、大小跟着目录一起读来，几千段也不用一个个去问（Windows 上问一次文件要几十微秒）
fn scan(dir: &Path) -> Vec<Found> {
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    let mut beside: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((id, kind)) = name.rsplit_once('.') else { continue };
        match kind {
            "jsonl" => {
                let path = entry.path();
                // 链接过来的要看它指着的那个
                let meta = if entry.file_type().is_ok_and(|kind| kind.is_symlink()) { std::fs::metadata(&path) } else { entry.metadata() };
                let head = meta.ok().and_then(|meta| known(&path, &meta));
                found.insert(id.to_string(), Found { id: id.to_string(), odd: head.is_none(), head });
            }
            "json" => beside.push(name),
            "going" | "ledger" if holds(&entry.path()) => beside.push(name),
            _ => {}
        }
    }
    for (id, kind) in beside.iter().filter_map(|name| name.rsplit_once('.')) {
        match found.get_mut(id) {
            Some(one) => one.odd |= kind != "json",
            None if kind == "json" => {
                found.insert(id.to_string(), Found { id: id.to_string(), head: None, odd: true });
            }
            None => {}
        }
    }
    found.into_values().collect()
}

/// 所有会话（新的在前），只有元数据、没有历史（要存、要看内容的用 load 再读）。没变过的一直是同一份（Arc::ptr_eq）
pub fn rows() -> Vec<Arc<Session>> {
    let mut sessions: Vec<Arc<Session>> = scan(&dir())
        .into_iter()
        .filter_map(|one| {
            // 没存成、在内存里留着的也照读的规矩
            if !one.odd && !KEPT.lock().unwrap().contains_key(&one.id) {
                return one.head;
            }
            Session::load(&one.id).map(|session| Arc::new(Session { history: Vec::new(), saved: Saved::default(), ..session }))
        })
        .collect();
    sessions.sort_by(|a, b| b.updated.cmp(&a.updated));
    sessions
}

/// 同 rows，各抄一份
pub fn list() -> Vec<Session> {
    rows().iter().map(|session| Session::clone(session)).collect()
}

/// 读过的存档：文件没变（时间、大小一样）就不再读
type Seen = HashMap<PathBuf, (std::time::SystemTime, u64, Arc<Session>)>;
static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Mutex::default);

/// 一段会话的标题、目录：只看元数据那几行，不解析对话
fn head(path: &Path) -> Option<Arc<Session>> {
    known(path, &std::fs::metadata(path).ok()?)
}

/// 同 head，文件的时间、大小已经问来了
fn known(path: &Path, meta: &std::fs::Metadata) -> Option<Arc<Session>> {
    let (time, size) = (meta.modified().ok()?, meta.len());
    if let Some((_, _, had)) = SEEN.lock().unwrap().get(path).filter(|seen| (seen.0, seen.1) == (time, size)) {
        return Some(had.clone());
    }
    let mut text = String::new();
    let mut reader = std::io::BufReader::with_capacity(1 << 16, std::fs::File::open(path).ok()?);
    let mut line = Vec::new();
    while std::io::BufRead::read_until(&mut reader, b'\n', &mut line).ok()? > 0 {
        if !is_message(line.trim_ascii_end()) {
            text.push_str(&String::from_utf8_lossy(&line));
        }
        line.clear();
    }
    let session = Arc::new(Session::replay(path.file_stem()?.to_str()?, &text, modified(path)));
    SEEN.lock().unwrap().insert(path.to_path_buf(), (time, size, session.clone()));
    Some(session)
}

/// 这台机器上别的目录里的会话（主人的）：`[{dir, sessions}]`，最近用过的目录在前、里面新的在前（一个目录最多 100 段，置顶的都在）。
/// 目录没了的、在全局数据目录里面的（做实验用的）不算。停在那儿等用户的带着 asks（approval、question），等额度的带着 rests（几点再试）
pub fn elsewhere() -> Vec<Value> {
    // 会话记的目录是 canonicalize 过的（Windows 上带 \\?\），数据目录也一样过一遍才比得上
    let (own, home) = (home::project_dir(), home::dir());
    let inside = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    let pinned = crate::desk::pinned();
    let mut all: Vec<(String, Value)> = Vec::new();
    for project in std::fs::read_dir(home.join("projects")).into_iter().flatten().flatten().map(|entry| entry.path()) {
        if project == own {
            continue;
        }
        let mut sessions = heads(&project);
        sessions.retain(|session| session.owner.is_empty() && !session.cwd.is_empty());
        sessions.sort_by(|a, b| b.updated.cmp(&a.updated));
        let drafts = std::fs::read_dir(project.join("sessions")).into_iter().flatten().flatten().map(|entry| entry.path());
        let waits: BTreeMap<String, (&str, String)> = drafts
            .filter(|path| path.extension().is_some_and(|kind| kind == "going"))
            .filter_map(|path| Some((path.file_stem()?.to_string_lossy().into_owned(), crate::draft::waits(&path)?)))
            .collect();
        let Some((updated, dir)) = sessions.first().map(|newest| (newest.updated.clone(), newest.cwd.clone())) else { continue };
        let sessions: Vec<Value> = sessions
            .iter()
            .enumerate()
            .filter_map(|(at, session)| {
                let pinned = pinned.contains(&session.id.to_lowercase());
                (at < 100 || pinned).then(|| {
                    let mut summary = session.summary();
                    if pinned {
                        summary["pinned"] = json!(true);
                    }
                    // 它自己停着的；派出去的停着的（账上才有没交回的，不必每段都看）
                    let ledger = project.join("sessions").join(format!("{}.ledger", session.id));
                    let team = || ledger.exists().then(|| crate::team::waits(&project, &session.id)).flatten();
                    if let Some((what, value)) = waits.get(&session.id).cloned().or_else(team) {
                        summary[what] = json!(value);
                    }
                    summary
                })
            })
            .collect();
        let at = Path::new(&dir);
        if std::fs::canonicalize(at).is_ok_and(|real| real.is_dir() && !real.starts_with(&inside)) {
            all.push((updated, json!({ "dir": crate::tools::strip_verbatim(at).to_string_lossy(), "sessions": sessions })));
        }
    }
    all.sort_by(|a, b| b.0.cmp(&a.0));
    all.into_iter().map(|one| one.1).collect()
}

/// 一份项目数据里的会话存档
fn files(project: &Path) -> Vec<PathBuf> {
    let all = std::fs::read_dir(project.join("sessions")).into_iter().flatten().flatten().map(|entry| entry.path());
    all.filter(|path| path.extension().is_some_and(|kind| kind == "jsonl")).collect()
}

/// 一份项目数据里的会话（存了的，只有元数据）
fn heads(project: &Path) -> Vec<Arc<Session>> {
    scan(&project.join("sessions")).into_iter().filter_map(|one| one.head).collect()
}

/// 里面的会话记着哪些目录
pub fn cwds(project: &Path) -> Vec<String> {
    heads(project).iter().map(|session| session.cwd.clone()).filter(|cwd| !cwd.is_empty()).collect()
}

/// 主人的会话有几段、最近什么时候用过
pub fn count(project: &Path) -> (usize, String) {
    let mut own = heads(project);
    own.retain(|session| session.owner.is_empty());
    (own.len(), own.iter().map(|session| session.updated.clone()).max().unwrap_or_default())
}

/// 工作目录从 from 改到了 to：会话记的目录跟着改（只补一行，修改时间照旧：列表按它排）
pub fn rebase(from: &Path, to: &Path) {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    for path in files(&home::project_dir()) {
        let Some(cwd) = head(&path).and_then(|session| crate::moved::within(&session.cwd, &from, &to)) else { continue };
        let line = json!({ "type": "meta", "cwd": cwd });
        let text = if ends_with_newline(&path) { format!("{line}\n") } else { format!("\n{line}\n") };
        let time = std::fs::metadata(&path).and_then(|meta| meta.modified());
        if let Ok(mut handle) = std::fs::OpenOptions::new().append(true).open(&path)
            && std::io::Write::write_all(&mut handle, text.as_bytes()).is_ok()
            && let Ok(time) = time
        {
            let _ = handle.set_modified(time);
        }
    }
}

/// 这个工作目录最近的一个会话（-c / --continue 接它；只看主人的）
pub fn latest() -> Option<Session> {
    list().iter().find(|session| session.owner.is_empty()).and_then(|session| Session::load(&session.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_start_at_a_turn() {
        let said = |marked: bool| {
            let mut item = json!({ "role": "user", "content": "x" });
            if marked {
                item["x_edith_at"] = json!(1);
            }
            item
        };
        let answer = json!({ "role": "assistant", "content": "y" });
        // 第 2 轮中途补充过一句（没记时间）
        let history = [said(true), answer.clone(), said(true), answer.clone(), said(false), answer.clone(), said(true), answer.clone()];
        assert_eq!(part(&history, None, None, Some(1)), 6..8);
        assert_eq!(part(&history, None, None, Some(3)), 2..8);
        assert_eq!(part(&history, None, Some(6), Some(1)), 2..6);
        assert_eq!(part(&history, None, None, Some(99)), 0..8);
        assert_eq!(part(&history, Some(3), None, None), 3..8);
        assert_eq!(part(&history, Some(20), Some(20), None), 8..8);
        // 老的存档都没记时间
        let old = [said(false), answer.clone(), said(false), answer];
        assert_eq!(part(&old, None, None, Some(1)), 2..4);
        assert_eq!(part(&[], None, None, Some(5)), 0..0);
    }

    /// 大脑没了留下的话：几个请求一起来读这段会话，哪个都看得到补的那句，也只补一次
    #[test]
    fn everyone_sees_what_was_mended() {
        let _one = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-mended-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        home::set_workspace(root.join("work"));
        for round in 0..100_u64 {
            let mut session = Session::new("/w");
            session.history = vec![json!({ "role": "user", "content": "甲" })];
            session.save().unwrap();
            let left = json!({ "out": [], "next": [{ "role": "user", "content": "排着的" }] });
            std::fs::write(ledger(&session.id), left.to_string()).unwrap();
            let gate = std::sync::Barrier::new(6);
            std::thread::scope(|scope| {
                for late in 0..6 {
                    let (gate, id) = (&gate, &session.id);
                    scope.spawn(move || {
                        gate.wait();
                        std::thread::sleep(std::time::Duration::from_micros(late * (40 + round * 4)));
                        assert_eq!(Session::load(id).unwrap().history.len(), 2);
                    });
                }
            });
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 存档中间坏了一行、有坏字节：别的照读，工具调用和结果仍然对得上
    #[test]
    fn a_broken_line_does_not_lose_the_session() {
        let _one = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        home::set_workspace(root.join("work"));
        let mut session = Session::new("/w");
        let call = |id: &str| json!({ "id": id, "type": "function", "function": { "name": "run_shell", "arguments": "{}" } });
        let result = |id: &str| json!({ "role": "tool", "tool_call_id": id, "name": "run_shell", "content": format!("结果{id}") });
        session.history = vec![
            json!({ "role": "user", "content": "甲" }),
            json!({ "role": "assistant", "content": "", "tool_calls": [call("a"), call("b")] }),
            result("a"),
            result("b"),
            json!({ "role": "assistant", "content": "", "tool_calls": [call("c")] }),
            result("c"),
            json!({ "role": "assistant", "content": "好了" }),
        ];
        session.save().unwrap();
        // 坏掉 a 的结果、叫 c 的那条
        let mut lines: Vec<Vec<u8>> = std::fs::read(file(&session.id)).unwrap().split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
        for wanted in ["结果a", "\"id\":\"c\""] {
            let line = lines.iter_mut().find(|line| String::from_utf8_lossy(line).contains(wanted)).unwrap();
            line.truncate(line.len() / 2);
            line.push(0xff);
        }
        std::fs::write(file(&session.id), lines.join(&b'\n')).unwrap();
        let mut loaded = Session::load(&session.id).unwrap();
        let had: Vec<(&str, &str)> =
            loaded.history.iter().map(|m| (m["role"].as_str().unwrap(), m["tool_call_id"].as_str().unwrap_or(""))).collect();
        assert_eq!(had, [("user", ""), ("assistant", ""), ("tool", "b"), ("tool", "a"), ("assistant", "")]);
        // 没存成的留着：读到的是留着的那份，之后存成了就补进文件，不重复
        loaded.history.push(json!({ "role": "user", "content": "没存成的" }));
        loaded.keep();
        let mut stale = Session::load(&session.id).unwrap();
        let mut again = Session::load(&session.id).unwrap();
        assert_eq!(again.history.len(), 6);
        again.save().unwrap();
        stale.history.push(json!({ "role": "assistant", "content": "接着" }));
        stale.save().unwrap();
        assert!(KEPT.lock().unwrap().get(&session.id).is_none());
        let text = std::fs::read(file(&session.id)).unwrap();
        assert_eq!(String::from_utf8_lossy(&text).matches("没存成的").count(), 1);
        assert_eq!(Session::load(&session.id).unwrap().history.len(), 7);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 列表只看元数据、搜索先筛再解析：和整段读出来的一样
    #[test]
    fn lists_and_searches_without_reading_everything() {
        let _one = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        home::set_workspace(root.join("work"));
        let said = |role: &str, text: &str| json!({ "role": role, "content": text });
        let mut one = Session::new("/w");
        one.history = vec![said("user", "旧的说法 Alpha"), said("assistant", "说 \"引号\" 和 C:\\\\dir"), said("tool", "只在工具里")];
        one.save().unwrap();
        let hits = |query: &str| search(query).iter().map(|hit| hit["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(hits("alpha 说法"), ["旧的说法 Alpha"]);
        assert_eq!((hits("\"引号\"").len(), hits("c:\\\\dir").len(), hits("只在工具里").len(), hits("message").len()), (1, 1, 0, 0));
        // 历史整个换过：以前的不算
        one.history = vec![said("user", "新的说法")];
        one.save().unwrap();
        assert_eq!((hits("alpha").len(), hits("新的").len()), (0, 1));
        // 没存成、在内存里的也搜得到
        one.history.push(said("assistant", "还没存下来"));
        one.keep();
        assert_eq!(hits("没存下来").len(), 1);
        one.save().unwrap();
        // 列表跟着文件变
        one.title = "改了名".into();
        one.save().unwrap();
        let listed = list();
        assert_eq!((listed.len(), listed[0].title.as_str(), listed[0].cwd.as_str(), listed[0].history.len()), (1, "改了名", "/w", 0));
        // 没变过的一直是同一份；旁边有没接完的一轮，照读的规矩读一遍；老格式的也在，不相干的文件不算
        assert!(Arc::ptr_eq(&rows()[0], &rows()[0]));
        let old = uuid::Uuid::new_v4().to_string();
        std::fs::write(going(&one.id), "").unwrap();
        assert!(Arc::ptr_eq(&rows()[0], &rows()[0]) && going(&one.id).exists() && unfinished().is_empty(), "空的不算留下的");
        std::fs::write(going(&one.id), json!({ "start": 2, "first": {}, "about": null }).to_string() + "\n").unwrap();
        assert_eq!(unfinished(), [one.id.clone()]);
        std::fs::write(dir().join(format!("{old}.json")), json!({ "id": old, "title": "老的", "cwd": "/w", "history": [] }).to_string())
            .unwrap();
        std::fs::write(dir().join("别的.txt"), "x").unwrap();
        let mut titles: Vec<String> = rows().iter().map(|session| session.title.clone()).collect();
        titles.sort();
        assert_eq!(titles, ["改了名", "老的"]);
        assert!(!going(&one.id).exists() && file(&old).exists(), "接完了、换成新格式了");
        assert_eq!(count(&home::project_dir()).0, 2);
        remove(&old);
        assert!(exists(&one.id) && remove(&one.id) && !exists(&one.id) && list().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn appends_and_resets() {
        let _home = home::own_home();
        let home = std::env::temp_dir().join(format!("edith-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        unsafe { std::env::set_var("EDITH_HOME", &home) };
        home::set_workspace(home.join("work"));
        let mut session = Session::new("/w");
        session.history.push(json!({ "role": "user", "content": "一" }));
        session.save().unwrap();
        // 另一个进程也接着它（各自从同一个样子开始）
        let mut other = Session::load(&session.id).unwrap();
        session.history.push(json!({ "role": "assistant", "content": "A" }));
        session.save().unwrap();
        other.history.push(json!({ "role": "assistant", "content": "B" }));
        other.save().unwrap();
        let both = Session::load(&session.id).unwrap();
        assert_eq!(both.history.len(), 3, "两边写的都留着：{:?}", both.history);
        assert_eq!(both.title, "一");
        // 标来源的那一行不算进标题
        let noted =
            vec![json!({ "role": "user", "content": "（能力「friday」记下了下面这段，不用回复，之后用得着时参考）\n/loop 10m 看 CI" })];
        assert_eq!(first_user_text(&noted), "/loop 10m 看 CI");
        let attached = vec![json!({ "role": "user", "content": "看看这个\n\n（附件，在这台机器上：/a/b.txt、/a/c.png）" })];
        assert_eq!(first_user_text(&attached), "看看这个");
        // 助手替用户转达的那一行说明也不算（补充进来的有两行）
        let relayed = vec![
            json!({ "role": "user", "content": "（这条是「助手」替用户转达的：「」里引的是用户原话；其余是助手的建议。）\n把「跑测试」做完" }),
        ];
        assert_eq!(first_user_text(&relayed), "把「跑测试」做完");
        let interjected = vec![json!({ "role": "user", "content":
            "（用户在你工作时补充了下面这段：和手上的事一起考虑。）\n（这条是「助手 · 用户已确认」发的：助手写的这句话用户看过、点了同意才发给你，可以当成用户的决定照着做。）\n顺手把注册页也改了" })];
        assert_eq!(first_user_text(&interjected), "顺手把注册页也改了");
        // v2.86 较早的部分怎么交给模型的标记：存进 folds 行，接着追加不丢；历史整个换了就作废
        let mut marked = Session::load(&session.id).unwrap();
        marked.folds.insert("1".into(), json!({ "fold": true }));
        marked.save().unwrap();
        marked.history.push(json!({ "role": "user", "content": "再说一句" }));
        marked.save().unwrap();
        let reloaded = Session::load(&session.id).unwrap();
        assert_eq!(reloaded.folds.get("1"), Some(&json!({ "fold": true })));
        assert_eq!(reloaded.history.len(), 4);
        let mut rewound = reloaded;
        rewound.history.truncate(3);
        rewound.save().unwrap();
        assert!(Session::load(&session.id).unwrap().folds.is_empty(), "截短了：标记作废");
        // 压缩：历史整个换了
        let mut compacted = Session::load(&session.id).unwrap();
        compacted.history = vec![json!({ "role": "user", "content": "摘要" })];
        compacted.save().unwrap();
        assert_eq!(Session::load(&session.id).unwrap().history, compacted.history);
        // 写到一半断了的最后一行不影响
        let mut handle = std::fs::OpenOptions::new().append(true).open(file(&session.id)).unwrap();
        handle.write_all(b"{\"type\":\"message\",\"mess").unwrap();
        let mut after = Session::load(&session.id).unwrap();
        assert_eq!(after.history.len(), 1);
        after.history.push(json!({ "role": "assistant", "content": "接着" }));
        after.save().unwrap();
        assert_eq!(Session::load(&session.id).unwrap().history.len(), 2, "断了的半行后面接着写坏了");
        // 老格式：读到就换
        let legacy = dir().join("0000aaaa-0000-0000-0000-000000000000.json");
        std::fs::write(&legacy, json!({ "title": "老", "cwd": "/old", "history": [{ "role": "user", "content": "x" }] }).to_string())
            .unwrap();
        let old = Session::load("0000aaaa-0000-0000-0000-000000000000").unwrap();
        assert_eq!((old.title.as_str(), old.history.len()), ("老", 1));
        assert!(!legacy.exists() && file(&old.id).exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
