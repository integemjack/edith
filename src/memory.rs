//! 记忆库（同 Friday 的 MEMORY.md，精简）：`~/.edith/memory.json`，用户说过要记住的偏好、事实、决定、纠正。
//! 模型用 save_memory 当场记、search_memory 按关键词查；常驻的、用户定的规矩（is_rule）每轮放进系统提示，子智能体也有。Friday 客户端的 设置 › 记忆 经网关直接改这份文件。
//! 一条：`{id（m + 4 位十六进制）, kind, text, project（空 = 到哪都适用，不然是工作目录）, pinned, source（said = 模型照用户的话记的；
//! user = 用户在设置里写的；import:<哪个工具> = 从那里拷来的）, state（active / archived）, uses, created_at, updated_at, last_used_at?, archived_at?, archive_reason?}`。
//! 几个大脑、网关都写它：每次改先读回最新的再改，写临时文件再换名。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value, json};

use crate::home;
use crate::tools::Outcome;

pub const SAVE: &str = "save_memory";
pub const SEARCH: &str = "search_memory";
/// 这个进程里的读改写一个个来（别的进程写的靠换名不读到半个）
static LOCK: Mutex<()> = Mutex::new(());

/// 记忆库文件（测试用别的）
pub struct Book(pub PathBuf);

pub fn book() -> Book {
    Book(home::dir().join("memory.json"))
}

fn load_from(path: &Path) -> Vec<Value> {
    home::read_json(path).and_then(|value| value.get("items").and_then(Value::as_array).cloned()).unwrap_or_default()
}

fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "fact" => "事实",
        "decision" => "决定",
        "correction" => "纠正",
        "experience" => "经验",
        "habit" => "习惯",
        "routine" => "惯例",
        _ => "偏好",
    }
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or("")
}

fn active(item: &Value) -> bool {
    text(item, "state") != "archived"
}

/// 带几条规矩（新的留下）、一条最长几个字：长篇的踩坑记录也带下面这些词，但不是规矩
const RULE_LIMIT: usize = 12;
const RULE_LENGTH: usize = 200;
const RULE_WORDS: [&str; 19] = [
    "不许",
    "不准",
    "不得",
    "禁止",
    "严禁",
    "永远不",
    "绝不",
    "绝对不",
    "一律不",
    "不要",
    "不能",
    "别再",
    "别用",
    "别碰",
    "别动",
    "never",
    "must not",
    "do not",
    "don't",
];

/// 用户自己说的（模型照他的话记的、设置里写的）；自动学的、从别的工具拷来的不算
pub fn said_by_user(item: &Value) -> bool {
    matches!(text(item, "source"), "" | "said" | "user")
}

/// 规矩（同 Friday v2.97 的 MemoryItem::isRule，Friday 仓库 qt/docs/MEMORY.md §2）：用户自己定的一句话禁令——他说的偏好、纠正，
/// 带「不许」「别再」这类词。得先知道才不会踩，不能等搜到
pub fn is_rule(item: &Value) -> bool {
    let words = text(item, "text").to_lowercase();
    said_by_user(item)
        && matches!(text(item, "kind"), "preference" | "correction")
        && words.chars().count() <= RULE_LENGTH
        && RULE_WORDS.iter().any(|word| words.contains(word))
}

fn pinned(item: &Value) -> bool {
    item["pinned"] == true
}

/// 这个项目和通用的里，每轮都带的：常驻的、规矩（常驻的不重复；先记的在前，新记一条只往后接）
fn always(items: &[Value], here: &str) -> [Vec<Value>; 2] {
    let near = |item: &&Value| active(item) && (text(item, "project").is_empty() || text(item, "project") == here);
    let mut rules: Vec<Value> = items.iter().filter(near).filter(|item| !pinned(item) && is_rule(item)).cloned().collect();
    rules.sort_by(|a, b| text(a, "updated_at").cmp(text(b, "updated_at")));
    rules.drain(..rules.len().saturating_sub(RULE_LIMIT));
    [items.iter().filter(near).filter(|item| pinned(item)).cloned().collect(), rules]
}

/// 系统提示里已经带着的那几条的编号：能力管的 UserPromptSubmit 钩子要附记忆时不用再给
pub fn given() -> Vec<String> {
    always(&book().load(), &project_key()).iter().flatten().map(|item| text(item, "id").to_string()).collect()
}

/// 一个关键词对上多少：整个在里面是 1；中文连着写的（「提交署名」）看两个字两个字的有多少在里面，不到三分之一不算
fn hit(word: &str, haystack: &str) -> f64 {
    if haystack.contains(word) {
        return 1.0;
    }
    let letters: Vec<char> = word.chars().collect();
    let pairs: Vec<String> =
        letters.windows(2).filter(|pair| pair.iter().all(|c| !c.is_ascii())).map(|pair| pair.iter().collect()).collect();
    let found = pairs.iter().filter(|pair| haystack.contains(pair.as_str())).count();
    if found * 3 < pairs.len() || found == 0 { 0.0 } else { found as f64 / pairs.len() as f64 }
}

fn project_key() -> String {
    crate::tools::slash_path(&home::workspace())
}

/// 新编号：m + 4 位十六进制，和已有的不撞
fn new_id(items: &[Value]) -> String {
    loop {
        let id = format!("m{}", &uuid::Uuid::new_v4().simple().to_string()[..4]);
        if !items.iter().any(|item| text(item, "id") == id) {
            return id;
        }
    }
}

/// 工作目录从 from 改到了 to：只对那个项目的几条跟过来
pub fn rebase(from: &str, to: &str) -> Result<(), String> {
    let (_hold, _guard) = (home::hold(), LOCK.lock().unwrap());
    let mut items = book().load();
    let mut moved = false;
    for item in &mut items {
        if let Some(project) = crate::moved::within(text(item, "project"), from, to) {
            (item["project"], moved) = (json!(project), true);
        }
    }
    if moved { book().store(&items) } else { Ok(()) }
}

/// 一行给模型看的：「- [偏好] 正文 [m1a2b]（2026-10-24，常驻）」，规矩的正文前面标出来
fn line(item: &Value, here: &str) -> String {
    let mut notes = vec![text(item, "updated_at").get(..10).unwrap_or("").to_string()];
    let project = text(item, "project");
    if !project.is_empty() && project != here {
        notes.push(format!("项目 {project}"));
    }
    if pinned(item) {
        notes.push("常驻".into());
    }
    notes.retain(|note| !note.is_empty());
    let mark = if is_rule(item) { "【必须遵守】" } else { "" };
    format!("- [{}] {mark}{} [{}]（{}）", kind_label(text(item, "kind")), text(item, "text"), text(item, "id"), notes.join("，"))
}

impl Book {
    pub fn load(&self) -> Vec<Value> {
        load_from(&self.0)
    }

    fn store(&self, items: &[Value]) -> Result<(), String> {
        // 在、但读不懂：读出来是空的，写回去就全没了
        if self.0.exists() && home::read_json(&self.0).is_none_or(|value| !value["items"].is_array()) {
            return Err(format!("{} 读不懂，没有改", self.0.display()));
        }
        home::write_json(&self.0, &json!({ "items": items }))
    }

    /// 记一条（save_memory；replaces 改掉那条）：同一句话、同一个项目的已有那条就更新它（归档了的恢复）
    pub fn save(&self, text_value: &str, kind: &str, project: &str, replaces: Option<&str>, source: &str) -> Result<Value, String> {
        let (_hold, _guard) = (home::hold(), LOCK.lock().unwrap());
        let mut items = self.load();
        let kind = if ["preference", "fact", "decision", "correction", "experience", "habit", "routine"].contains(&kind) {
            kind
        } else {
            "preference"
        };
        let stamp = now();
        let existing = items.iter().position(|item| match replaces {
            Some(id) => text(item, "id") == id,
            None => text(item, "text") == text_value && text(item, "project") == project,
        });
        if replaces.is_some() && existing.is_none() {
            return Err(format!("没有编号 {} 的记忆", replaces.unwrap_or("")));
        }
        let item = match existing {
            Some(index) => {
                let item = &mut items[index];
                item["text"] = json!(text_value);
                item["kind"] = json!(kind);
                item["project"] = json!(project);
                item["state"] = json!("active");
                item["updated_at"] = json!(stamp);
                if let Some(object) = item.as_object_mut() {
                    object.remove("archived_at");
                    object.remove("archive_reason");
                }
                item.clone()
            }
            None => {
                let item = json!({
                    "id": new_id(&items), "kind": kind, "text": text_value, "project": project, "pinned": false, "source": source,
                    "state": "active", "uses": 0, "created_at": stamp, "updated_at": stamp,
                });
                items.push(item.clone());
                item
            }
        };
        self.store(&items)?;
        Ok(item)
    }

    /// 一次记好几条（import.rs：别的工具里的，查过重了）：(正文, kind, project, source)
    pub fn add_all(&self, all: Vec<(String, &str, String, String, bool)>) -> Result<(), String> {
        let (_hold, _guard) = (home::hold(), LOCK.lock().unwrap());
        let (mut items, stamp) = (self.load(), now());
        for (text, kind, project, source, pinned) in all {
            items.push(json!({
                "id": new_id(&items), "kind": kind, "text": text, "project": project, "pinned": pinned, "source": source,
                "state": "active", "uses": 0, "created_at": stamp, "updated_at": stamp,
            }));
        }
        self.store(&items)
    }

    /// 按关键词找（search_memory）：每个关键词对上一次算一分，规矩翻倍（只搜一个词时大家一样多，规矩不能排在踩坑记录后面），
    /// 分高的、新的在前；scope 不是 all 时只看这个项目的和通用的，一条没有再找全部项目
    pub fn search(&self, query: &str, kind: Option<&str>, all_projects: bool, count: usize, project: &str) -> (Vec<Value>, bool) {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let items: Vec<Value> =
            self.load().into_iter().filter(active).filter(|item| kind.is_none_or(|kind| text(item, "kind") == kind)).collect();
        let rank = |scoped: bool| -> Vec<Value> {
            let mut scored: Vec<(f64, Value)> = items
                .iter()
                .filter(|item| !scoped || text(item, "project").is_empty() || text(item, "project") == project)
                .filter_map(|item| {
                    let haystack = text(item, "text").to_lowercase();
                    let score = if words.is_empty() { 1.0 } else { words.iter().map(|word| hit(word, &haystack)).sum() };
                    let score = if is_rule(item) { score * 2.0 } else { score };
                    (score > 0.0).then(|| (score, item.clone()))
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| text(&b.1, "updated_at").cmp(text(&a.1, "updated_at"))));
            scored.into_iter().take(count).map(|(_, item)| item).collect()
        };
        let found = rank(!all_projects);
        if found.is_empty() && !all_projects {
            let wider = rank(false);
            let widened = !wider.is_empty();
            return (wider, widened);
        }
        (found, false)
    }

    /// 设置页的列表（在用的，或者归档了的）：每个词都有的，新的在前，最多 limit 条；回 (这些, 一共几条, 归档了几条)
    pub fn list(&self, query: &str, archived: bool, limit: usize) -> (Vec<Value>, usize, usize) {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let hit = |item: &Value| words.iter().all(|word| text(item, "text").to_lowercase().contains(word.as_str()));
        let (used, put_away): (Vec<Value>, Vec<Value>) = self.load().into_iter().partition(active);
        let count = put_away.len();
        let when = if archived { "archived_at" } else { "updated_at" };
        let mut items: Vec<Value> = if archived { put_away } else { used }.into_iter().filter(hit).collect();
        items.sort_by(|a, b| text(b, when).cmp(text(a, when)));
        let total = items.len();
        items.truncate(limit);
        (items, total, count)
    }

    /// 改一条（同 Friday 的 设置 › 记忆）：用户改过字的算用户写的，用过几次重新数
    pub fn change(&self, id: &str, words: Option<&str>, pinned: Option<bool>) -> Result<(), String> {
        self.edit(id, |items, index| {
            let item = &mut items[index];
            if let Some(words) = words {
                (item["text"], item["source"], item["uses"], item["updated_at"]) = (json!(words), json!("user"), json!(0), json!(now()));
            }
            if let Some(pinned) = pinned {
                item["pinned"] = json!(pinned);
            }
        })
    }

    /// 归档 / 恢复。恢复的从现在重新数：不清掉的话，下次整理又照旧的成败、多久没用给归档回去
    pub fn put_away(&self, id: &str, archived: bool) -> Result<(), String> {
        self.edit(id, |items, index| {
            let item = &mut items[index];
            if active(item) != archived {
                return;
            }
            if archived {
                (item["state"], item["archived_at"], item["archive_reason"]) = (json!("archived"), json!(now()), json!("手动归档"));
                return;
            }
            (item["state"], item["uses"], item["last_used_at"]) = (json!("active"), json!(0), json!(now()));
            for key in ["archived_at", "archive_reason", "wins", "losses"] {
                item.as_object_mut().unwrap().remove(key);
            }
        })
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        self.edit(id, |items, index| drop(items.remove(index)))
    }

    fn edit(&self, id: &str, change: impl FnOnce(&mut Vec<Value>, usize)) -> Result<(), String> {
        let (_hold, _guard) = (home::hold(), LOCK.lock().unwrap());
        let mut items = self.load();
        let index = items.iter().position(|item| text(item, "id") == id).ok_or(format!("没有编号 {id} 的记忆"))?;
        change(&mut items, index);
        self.store(&items)
    }

    /// 用过了：uses + 1、记下时间（模型查到的）
    fn note_used(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let (_hold, _guard) = (home::hold(), LOCK.lock().unwrap());
        let mut items = self.load();
        let stamp = now();
        for item in items.iter_mut().filter(|item| ids.iter().any(|id| id == text(item, "id"))) {
            item["uses"] = json!(item.get("uses").and_then(Value::as_u64).unwrap_or(0) + 1);
            item["last_used_at"] = json!(stamp);
        }
        let _ = self.store(&items);
    }
}

fn prompt_text(key: &str, pairs: &[(&str, String)]) -> String {
    let args: friday_core::prompts::Args = pairs.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
    friday_core::prompts::text(key, &args, None)
}

/// 系统提示里的那段：怎么用记忆库，常驻的那几条，用户定的规矩（记忆库是空的就只说怎么记）
pub fn prompt() -> String {
    let here = project_key();
    let [pinned, rules] =
        always(&book().load(), &here).map(|items| items.iter().map(|item| line(item, &here)).collect::<Vec<_>>().join("\n"));
    let rules = if rules.is_empty() { rules } else { prompt_text("edith.memory.rules", &[("rules", rules)]) };
    let list = [pinned, rules].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n");
    prompt_text("edith.memory", &[("pinned", list)])
}

pub fn specs() -> Vec<Value> {
    let property = |key: &str| json!({ "type": "string", "description": prompt_text(key, &[]) });
    vec![
        json!({ "type": "function", "function": {
            "name": SEARCH,
            "description": prompt_text("edith.tool.search_memory", &[]),
            "parameters": { "type": "object", "properties": {
                "query": property("edith.tool.search_memory.query"),
                "kind": property("edith.tool.search_memory.kind"),
                "scope": property("edith.tool.search_memory.scope"),
                "count": { "type": "integer", "description": prompt_text("edith.tool.search_memory.count", &[]) },
            }, "required": ["query"] },
        }}),
        json!({ "type": "function", "function": {
            "name": SAVE,
            "description": prompt_text("edith.tool.save_memory", &[]),
            "parameters": { "type": "object", "properties": {
                "text": property("edith.tool.save_memory.text"),
                "kind": property("edith.tool.save_memory.kind"),
                "scope": property("edith.tool.save_memory.scope"),
                "replaces": property("edith.tool.save_memory.replaces"),
            }, "required": ["text"] },
        }}),
    ]
}

/// 跑 save_memory / search_memory
pub fn run(name: &str, arguments: &Map<String, Value>) -> Option<Outcome> {
    let argument = |key: &str| arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty());
    let here = project_key();
    Some(match name {
        SAVE => {
            let Some(words) = argument("text") else { return Some(Outcome { ok: false, text: "缺少参数：text".into() }) };
            let project = if argument("scope") == Some("project") { here.clone() } else { String::new() };
            match book().save(words, argument("kind").unwrap_or("preference"), &project, argument("replaces"), "said") {
                Ok(item) => Outcome {
                    ok: true,
                    text: format!("记下了{}：{} [{}]", kind_label(text(&item, "kind")), text(&item, "text"), text(&item, "id")),
                },
                Err(error) => Outcome { ok: false, text: error },
            }
        }
        SEARCH => {
            let count = arguments.get("count").and_then(Value::as_u64).unwrap_or(8).clamp(1, 20) as usize;
            let book = book();
            let (found, widened) =
                book.search(argument("query").unwrap_or(""), argument("kind"), argument("scope") == Some("all"), count, &here);
            book.note_used(&found.iter().map(|item| text(item, "id").to_string()).collect::<Vec<_>>());
            let text = if found.is_empty() {
                "记忆库里没有对得上的（换几个关键词再查）".to_string()
            } else {
                let lines: Vec<String> = found.iter().map(|item| line(item, &here)).collect();
                let head = if widened { "这个项目里没有，下面是别的项目的：\n" } else { "" };
                format!("{head}{}", lines.join("\n"))
            };
            Outcome { ok: true, text }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, text: &str, kind: &str, source: &str, project: &str) -> Value {
        json!({ "id": id, "text": text, "kind": kind, "source": source, "project": project, "state": "active", "updated_at": id })
    }

    #[test]
    fn rules_are_short_bans_the_user_set() {
        let rule = |text: &str, kind: &str, source: &str| is_rule(&item("m1", text, kind, source, ""));
        assert!(rule("不许使用我的 iMac", "preference", "said") && rule("ctest 永远不加 -j", "correction", "user"));
        assert!(rule("Never push to main", "preference", ""));
        // 没有禁止的词、事实、自动学的、拷来的、长篇的都不算
        assert!(!rule("回复用中文", "preference", "said") && !rule("测试机不能关机", "fact", "said"));
        assert!(!rule("提交不要带署名", "preference", "auto:turn") && !rule("提交不要带署名", "preference", "import:Claude Code"));
        assert!(!rule(&format!("{}不要", "长".repeat(RULE_LENGTH)), "preference", "said"));
    }

    #[test]
    fn rules_are_always_there() {
        let ids = |all: &[Value], here: &str| {
            always(all, here).map(|items| items.iter().map(|item| text(item, "id").to_string()).collect::<Vec<_>>())
        };
        let mut kept = item("m3", "不要改回全局身份", "preference", "said", "");
        kept["pinned"] = json!(true);
        let mut gone = item("m4", "别再用 npm", "preference", "said", "");
        gone["state"] = json!("archived");
        let mut all = vec![
            item("m2", "不要用 npm", "preference", "said", "/w"),
            item("m1", "不许使用我的 iMac", "preference", "said", ""),
            kept,
            gone,
            item("m5", "回复用中文", "preference", "said", ""),
        ];
        assert_eq!(
            (ids(&all, "/w"), ids(&all, "/other")),
            ([vec!["m3".into()], vec!["m1".into(), "m2".into()]], [vec!["m3".into()], vec!["m1".into()]])
        );
        // 太多了留新的，新的接在后面
        all.extend((0..RULE_LIMIT).map(|n| item(&format!("m9{n:02}"), "这台机器不要碰", "preference", "said", "")));
        let [_, rules] = ids(&all, "/w");
        assert_eq!((rules.len(), rules.first().unwrap().as_str(), rules.last().unwrap().as_str()), (RULE_LIMIT, "m900", "m911"));
        assert!(line(&all[1], "").starts_with("- [偏好] 【必须遵守】不许使用我的 iMac [m1]"));
    }

    #[test]
    fn search_puts_rules_first() {
        let home = std::env::temp_dir().join(format!("edith-memory-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let book = Book(home.join("memory.json"));
        let mut all =
            vec![item("m00", "不许使用用户的 iMac（MLX 构建机）：不 ssh、不在上面跑构建、测试、下载、排障", "preference", "said", "")];
        all.extend((10..22).map(|n| item(&format!("m{n}"), &format!("iMac 上的第 {n} 个坑"), "experience", "auto:turn", "")));
        all.push(item("m30", "提交说明用中文，不加署名", "decision", "auto:turn", ""));
        all.push(item("m31", "周报每周五发", "fact", "auto:turn", ""));
        book.store(&all).unwrap();
        let first = |query: &str| book.search(query, None, false, 8, "").0.first().map(|item| text(item, "id").to_string());
        for query in ["iMac", "iMac ssh 地址", "imac 连接 排障"] {
            assert_eq!(first(query).as_deref(), Some("m00"), "{query}");
        }
        // 连着写的中文也找得到；只沾一点边的不算
        assert_eq!(
            (first("提交署名").as_deref(), first("署名规则").as_deref(), first("发周报").as_deref()),
            (Some("m30"), Some("m30"), Some("m31"))
        );
        assert_eq!((first("说明书目录结构图"), first("回复语言")), (None, None));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn save_search_and_replace() {
        let home = std::env::temp_dir().join(format!("edith-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let book = Book(home.join("memory.json"));
        let item = book.save("提交一律用 integemjack 身份", "preference", "", None, "said").unwrap();
        let id = text(&item, "id").to_string();
        assert!(id.starts_with('m') && id.len() == 5, "{id}");
        book.save("这个项目用 cargo test 测", "fact", "/w", None, "said").unwrap();
        let (found, widened) = book.search("提交 身份", None, false, 8, "/other");
        assert_eq!((found.len(), widened), (1, false));
        // 别的项目的：这个项目里没有时再找全部
        let (found, widened) = book.search("cargo", None, false, 8, "/other");
        assert_eq!((found.len(), widened), (1, true));
        // 改掉那条，不另记
        book.save("提交用 integemjack 身份，不加署名", "preference", "", Some(&id), "said").unwrap();
        assert_eq!(book.load().len(), 2);
        assert!(book.save("x", "fact", "", Some("m0000"), "said").is_err());
        // 设置页的：每个词都要有，改字、设常驻、删
        assert_eq!(
            (book.list("提交 署名", false, 9).1, book.list("提交 cargo", false, 9).1, book.list("", false, 1)),
            (1, 0, (vec![book.list("", false, 9).0[0].clone()], 2, 0))
        );
        book.change(&id, Some("提交不加署名"), Some(true)).unwrap();
        let item = book.list("提交", false, 9).0.remove(0);
        assert_eq!((text(&item, "text"), text(&item, "source"), item["pinned"].as_bool()), ("提交不加署名", "user", Some(true)));
        // 归档了的不查、不带；恢复的重新数
        book.edit(&id, |items, index| (items[index]["wins"], items[index]["uses"]) = (json!(2), json!(5))).unwrap();
        book.put_away(&id, true).unwrap();
        assert_eq!((book.list("", false, 9).1, book.list("提交", true, 9).1, book.list("", false, 9).2), (1, 1, 1));
        assert!(book.search("提交", None, true, 8, "").0.is_empty());
        book.put_away(&id, false).unwrap();
        let item = book.list("提交", false, 9).0.remove(0);
        assert_eq!((item["uses"].as_u64(), item["wins"].is_null(), item["archived_at"].is_null()), (Some(0), true, true));
        book.remove(&id).unwrap();
        assert_eq!((book.list("", false, 9).1, book.remove(&id).is_err()), (1, true));
        let _ = std::fs::remove_dir_all(&home);
    }
}
