//! 大脑没了也要留住的：派出去还没交回的（out，子智能体的 id）、收下了还没轮到的话（next，照进历史的样子；轮到了、草稿里还没有的那句
//! 排在最前面——开头要先等能力起来，可能好几秒）。
//! 一段会话一份 `sessions/<id>.ledger`，大脑一直锁着，两样都空了就删。大脑中途没了会留下来，谁先读这段会话谁接进历史
//! （[`left`]），不然用户排着的话没了、主智能体一直当派出去的还在跑。同 draft.rs；锁不了的盘不记。
//! 还接得着做的（again.rs），大脑起来时整份接过来（[`held`]）；inputs 和 next 一条对一条，是排着时的原样。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};

struct Ledger {
    file: File,
    kept: Kept,
}

/// 攒到这么长就从头写
const MOST: u64 = 1 << 20;

static LEDGERS: LazyLock<Mutex<HashMap<String, Ledger>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 派出去了几个
pub fn sent(session: &str, ids: &[String]) {
    change(session, |ledger| ledger.out.extend_from_slice(ids));
}

/// 交回了几个
pub fn back(session: &str, ids: &[String]) {
    change(session, |ledger| ledger.out.retain(|id| !ids.contains(id)));
}

/// 还没轮到的话现在是这些：照进历史的样子、排着时的原样
pub fn waiting(session: &str, words: Vec<(Value, Value)>) {
    change(session, |ledger| (ledger.next, ledger.inputs) = words.into_iter().unzip());
}

#[derive(Default)]
struct Kept {
    out: Vec<String>,
    next: Vec<Value>,
    inputs: Vec<Value>,
}

fn change(session: &str, edit: impl FnOnce(&mut Kept)) {
    let mut all = LEDGERS.lock().unwrap();
    let (file, mut kept) = all.remove(session).map(|ledger| (Some(ledger.file), ledger.kept)).unwrap_or_default();
    edit(&mut kept);
    let path = crate::sessions::ledger(session);
    if kept.out.is_empty() && kept.next.is_empty() {
        if let Some(file) = file {
            crate::draft::discard(&path, &file);
        }
        return;
    }
    let file = file.or_else(|| {
        let file = File::options().create(true).truncate(false).read(true).write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        Some(file)
    });
    let Some(mut file) = file else { return };
    // 每改一次往后接一行，读的认最后一行完整的（换行写在前面：上次只写进去半行的不连累这行）。
    // 改写原来那段的话，正好在中间被杀，就什么都不剩了。攒多了才从头来；记不下来（盘满了）不耽误干活
    let text = format!("\n{}", json!({ "out": kept.out, "next": kept.next, "inputs": kept.inputs }));
    let _ = match file.seek(SeekFrom::End(0)) {
        Ok(long) if long > MOST => file.set_len(0).and_then(|_| file.rewind()),
        end => end.map(drop),
    }
    .and_then(|_| file.write_all(text.as_bytes()));
    all.insert(session.to_string(), Ledger { file, kept });
}

/// 上一个大脑留下的一份（没人在用）
pub struct Held {
    file: File,
    pub out: Vec<String>,
    /// 照进历史的样子、排着时的原样（老版本记的没有）
    pub words: Vec<(Value, Value)>,
}

pub fn held(session: &str) -> Option<Held> {
    let (kept, file) = read(session)?;
    let list = |key: &str| kept[key].as_array().cloned().unwrap_or_default();
    let words = list("next").into_iter().zip(list("inputs").into_iter().chain(std::iter::repeat(Value::Null))).collect();
    Some(Held { file, out: ids(&kept), words })
}

impl Held {
    /// 接过来接着记：派出去的还剩 out，排着的下次 waiting 时改写（之前没了，留下的还是原来那份）
    pub fn take(self, session: &str, out: Vec<String>) {
        LEDGERS.lock().unwrap().insert(session.to_string(), Ledger { file: self.file, kept: Kept { out, ..Kept::default() } });
    }
}

fn ids(kept: &Value) -> Vec<String> {
    kept["out"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn read(session: &str) -> Option<(Value, File)> {
    // 每次读会话都来看一眼：平常没有这个文件
    let mut file = File::options().read(true).write(true).open(crate::sessions::ledger(session)).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    let _ = file.read_to_end(&mut text);
    Some((last(&String::from_utf8_lossy(&text)), file))
}

/// 上一个大脑留下的：要接进历史的几条、和留下的那份（存好了再 discard）
pub fn left(session: &str) -> Option<(Vec<Value>, File)> {
    let (kept, file) = read(session)?;
    let lost = crate::team::lost(session, &ids(&kept));
    crate::team::forget(session);
    let mut messages: Vec<Value> = lost.map(|note| json!({ "role": "user", "content": note })).into_iter().collect();
    messages.extend(kept["next"].as_array().into_iter().flatten().cloned());
    Some((messages, file))
}

/// 最后一行写完整了的
fn last(text: &str) -> Value {
    text.lines().rev().find_map(|line| serde_json::from_str(line).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 改着的时候随便哪一刻被杀，留下的都读得出来（Windows 上锁着的别人读不了，不测）
    #[test]
    #[cfg(unix)]
    fn never_empty_while_it_is_rewritten() {
        let _one = crate::home::own_home();
        let root = std::env::temp_dir().join(format!("edith-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        crate::home::set_workspace(root.join("work"));
        let id = "7f0c2f4e-2b0a-4c7e-9d5e-1a2b3c4d5e93";
        let path = crate::sessions::ledger(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        sent(id, &["a".to_string()]);
        std::thread::scope(|scope| {
            let writing = scope.spawn(|| {
                for round in 0..300 {
                    let word = json!({ "role": "user", "content": "排着的话".repeat(1 + round % 9 * 40) });
                    waiting(id, vec![(word, json!({ "turn": "t" }))]);
                }
            });
            while !writing.is_finished() {
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                assert_eq!(last(&text)["out"], json!(["a"]), "{text}");
            }
        });
        // 最后那行只写进去半截：认前面那行，接着写也不受连累
        let mut file = File::options().append(true).open(&path).unwrap();
        file.write_all(b"\n{\"next\":[],\"ou").unwrap();
        let read = || last(&std::fs::read_to_string(&path).unwrap());
        assert_eq!((read()["next"].as_array().unwrap().len(), &read()["inputs"][0]["turn"]), (1, &json!("t")));
        waiting(id, Vec::new());
        assert_eq!((read()["next"].as_array().unwrap().len(), &read()["out"]), (0, &json!(["a"])));
        back(id, &["a".to_string()]);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
