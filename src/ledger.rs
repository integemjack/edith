//! 大脑没了也要留住的：派出去还没交回的（out，子智能体的 id）、收下了还没轮到的话（next，照进历史的样子）。
//! 一段会话一份 `sessions/<id>.ledger`，大脑一直锁着，两样都空了就删。大脑中途没了会留下来，谁先读这段会话谁接进历史
//! （[`left`]），不然用户排着的话没了、主智能体一直当派出去的还在跑。同 draft.rs；锁不了的盘不记。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};

struct Ledger {
    file: File,
    out: Vec<String>,
    next: Vec<Value>,
}

static LEDGERS: LazyLock<Mutex<HashMap<String, Ledger>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 派出去了几个
pub fn sent(session: &str, ids: &[String]) {
    change(session, |out, _| out.extend_from_slice(ids));
}

/// 交回了几个
pub fn back(session: &str, ids: &[String]) {
    change(session, |out, _| out.retain(|id| !ids.contains(id)));
}

/// 还没轮到的话现在是这些
pub fn waiting(session: &str, messages: Vec<Value>) {
    change(session, |_, next| *next = messages);
}

fn change(session: &str, edit: impl FnOnce(&mut Vec<String>, &mut Vec<Value>)) {
    let mut all = LEDGERS.lock().unwrap();
    let mut ledger = all.remove(session);
    let (mut out, mut next) =
        ledger.as_mut().map(|ledger| (std::mem::take(&mut ledger.out), std::mem::take(&mut ledger.next))).unwrap_or_default();
    edit(&mut out, &mut next);
    let path = crate::sessions::ledger(session);
    if out.is_empty() && next.is_empty() {
        if let Some(ledger) = ledger {
            crate::draft::discard(&path, &ledger.file);
        }
        return;
    }
    let file = ledger.map(|ledger| ledger.file).or_else(|| {
        let file = File::options().create(true).truncate(false).read(true).write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        Some(file)
    });
    let Some(mut file) = file else { return };
    let text = json!({ "out": out, "next": next }).to_string();
    // 记不下来（盘满了）不耽误干活
    let _ = file.set_len(0).and_then(|_| file.rewind()).and_then(|_| file.write_all(text.as_bytes()));
    all.insert(session.to_string(), Ledger { file, out, next });
}

/// 上一个大脑留下的：要接进历史的几条、和留下的那份（存好了再 discard）
pub fn left(session: &str) -> Option<(Vec<Value>, File)> {
    // 每次读会话都来看一眼：平常没有这个文件
    let mut file = File::options().read(true).write(true).open(crate::sessions::ledger(session)).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    let _ = file.read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text);
    let kept: Value = serde_json::from_str(&text).unwrap_or_default();
    let ids: Vec<String> = kept["out"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let mut messages: Vec<Value> =
        crate::team::lost(session, &ids).map(|note| json!({ "role": "user", "content": note })).into_iter().collect();
    messages.extend(kept["next"].as_array().into_iter().flatten().cloned());
    Some((messages, file))
}
