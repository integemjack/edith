//! 旧对话里明文写着的密钥（会自动收之前存下的、认错放过的）：找出来给人看，挑了的收进密钥库、对话里换成名字（secrets.scan / secrets.sweep）。
//! 看的是所有目录的会话和子 Agent 的记录。格式、上下文都像密钥的算 sure；「名字=值」这样的容易认错（测试代码里的假密码），由人挑。
//! 值不回给界面，只给遮住中间的样子和前后几个字。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use friday_core::secret_guard::{self, MINIMUM_KNOWN_LENGTH, reference};
use serde_json::{Value, json};

use crate::{home, mind, secrets};

/// 收进来的，来源记这个（同 Friday）
const SOURCE: &str = friday_core::secret_store::HISTORY_SOURCE;

/// 一个值：在哪些会话里
struct Found {
    name: String,
    sure: bool,
    known: bool,
    talks: Vec<String>,
    around: String,
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|item| item.path()).collect();
    all.sort();
    all
}

/// （哪段会话，文件）：会话的存档、它派出去的子 Agent 的记录
fn files() -> Vec<(String, PathBuf)> {
    let mut all = Vec::new();
    let name = |path: &Path| path.file_stem().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    for project in children(&home::dir().join("projects")) {
        let talks = children(&project.join("sessions"));
        // .json 是老格式的一整段
        let kinds = |path: &PathBuf| path.extension().is_some_and(|kind| kind == "jsonl" || kind == "json");
        all.extend(talks.into_iter().filter(kinds).map(|path| (name(&path), path)));
        for talk in children(&project.join("agents")).into_iter().filter(|path| path.is_dir()) {
            let records = children(&talk).into_iter().filter(|path| path.extension().is_some_and(|kind| kind == "json"));
            all.extend(records.map(|path| (name(&talk), path)));
        }
    }
    all
}

/// 每个字符串过一遍（加密的、签过名的、图片不动）；工具参数是 JSON 写成的字，里面的再各过一遍（转义过的才对得上）
fn walk(value: &mut Value, each: &mut dyn FnMut(&mut String)) {
    match value {
        Value::String(text) if text.starts_with("data:") => {}
        Value::String(text) => {
            each(text);
            if text.starts_with('{')
                && let Ok(inside) = serde_json::from_str::<Value>(text)
            {
                let mut new = inside.clone();
                walk(&mut new, each);
                if new != inside {
                    *text = new.to_string();
                }
            }
        }
        Value::Array(all) => all.iter_mut().for_each(|one| walk(one, each)),
        Value::Object(all) => {
            let open = all.iter_mut().filter(|(key, _)| !["signature", "encrypted_content"].contains(&key.as_str()));
            open.for_each(|(_, one)| walk(one, each));
        }
        _ => {}
    }
}

/// 只露出前后三个字；短的全遮
fn shown(value: &str) -> String {
    let all: Vec<char> = value.trim().chars().collect();
    match all.len() {
        0..=11 => "••••••".into(),
        n => format!("{}••••••{}", all[..3].iter().collect::<String>(), all[n - 3..].iter().collect::<String>()),
    }
}

fn id(value: &str) -> String {
    secret_guard::hash(value).chars().take(16).collect()
}

/// 认出来的那处前后几个字；一起认出来的别的也遮着
fn around(text: &str, value: &str, all: &[String]) -> String {
    let mut masked = text.replace(value, "\u{1}");
    for other in all.iter().filter(|other| *other != value) {
        masked = masked.replace(other.as_str(), "••••••");
    }
    let (before, after) = masked.split_once('\u{1}').unwrap_or(("", ""));
    let cut = |long: bool| if long { "…" } else { "" };
    let (more, rest) = (cut(before.chars().count() > 28), cut(after.chars().count() > 16));
    let before: String = before.chars().rev().take(28).collect::<Vec<_>>().into_iter().rev().collect();
    let after: String = after.chars().take(16).collect();
    format!("{more}{before}{}{after}{rest}", shown(value)).replace('\u{1}', "••••••").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 一个文件里：认出来的（talks 只有它这一段），会话的标题
fn read(talk: &str, path: &Path, known: &[(String, String)]) -> (BTreeMap<String, Found>, Option<String>) {
    let guard = secret_guard::shared();
    let (mut found, mut title): (BTreeMap<String, Found>, Option<String>) = Default::default();
    let Ok(text) = std::fs::read_to_string(path) else { return (found, title) };
    let lines: Vec<&str> = if path.extension().is_some_and(|kind| kind == "jsonl") { text.lines().collect() } else { vec![&text] };
    for line in lines {
        let Ok(mut entry) = serde_json::from_str::<Value>(line) else { continue };
        if entry["type"] == "title" {
            title = entry["title"].as_str().map(str::to_string);
        }
        walk(&mut entry, &mut |text| {
            if text.len() < 6 {
                return;
            }
            let mut here: Vec<(String, String, bool, bool)> = known
                .iter()
                .filter(|(value, _)| text.contains(value.as_str()))
                .map(|(value, name)| (value.clone(), name.clone(), true, true))
                .collect();
            let mut all = guard.detect(text, false);
            if text.starts_with('{') {
                all.retain(|one| !one.value.contains('\\')); // 转义过的不是原来的值，里面那遍会认
            }
            let sure: HashSet<String> =
                if all.is_empty() { HashSet::new() } else { guard.detect(text, true).into_iter().map(|one| one.value).collect() };
            for one in all {
                if !here.iter().any(|had| had.0 == one.value) {
                    let certain = sure.contains(&one.value) || one.value.starts_with("-----BEGIN");
                    here.push((one.value, one.name, certain, false));
                }
            }
            let values: Vec<String> = here.iter().map(|one| one.0.clone()).collect();
            for (value, name, sure, known) in here {
                let around = || around(text, &value, &values);
                let one = found.entry(value.clone()).or_insert_with(|| Found {
                    name,
                    sure,
                    known,
                    talks: vec![talk.to_string()],
                    around: around(),
                });
                one.sure |= sure;
            }
        });
    }
    (found, title)
}

/// 值 → 在哪；会话 → 标题。认起来慢（每秒一两兆），几个核一起
fn look() -> (BTreeMap<String, Found>, BTreeMap<String, String>) {
    let vault = secrets::vault();
    let known: Vec<(String, String)> = vault
        .names()
        .into_iter()
        .filter_map(|name| Some((vault.get(&name)?.to_string(), name)))
        .filter(|(value, _)| value.chars().count() >= MINIMUM_KNOWN_LENGTH)
        .collect();
    let files = files();
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::new());
    let cores = std::thread::available_parallelism().map_or(1, |cores| (cores.get() * 3 / 4).max(1));
    std::thread::scope(|scope| {
        for _ in 0..cores.min(files.len()) {
            scope.spawn(|| {
                while let Some((talk, path)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let one = read(talk, path, &known);
                    if !one.0.is_empty() || one.1.is_some() {
                        done.lock().unwrap().push((path, talk, one));
                    }
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|one| one.0);
    let (mut found, mut titles): (BTreeMap<String, Found>, BTreeMap<String, String>) = Default::default();
    for (_, talk, (here, title)) in done {
        titles.extend(title.map(|title| (talk.clone(), title)));
        for (value, new) in here {
            let Some(one) = found.get_mut(&value) else {
                found.insert(value, new);
                continue;
            };
            one.sure |= new.sure;
            if !one.talks.contains(talk) {
                one.talks.push(talk.clone());
            }
        }
    }
    (found, titles)
}

/// 上次找到的：（id，值，名字）。收的时候照它，不用再找一遍
static LAST: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

/// `{found: [{id, name, shown, around, sure, known, talks, title}]}`：拿得准的在前
pub fn scan() -> Value {
    let (found, titles) = look();
    *LAST.lock().unwrap() = found.iter().map(|(value, one)| (id(value), value.clone(), one.name.clone())).collect();
    let mut all: Vec<(&String, &Found)> = found.iter().collect();
    all.sort_by_key(|(_, one)| (!one.sure, one.known, one.name.clone()));
    let item = |(value, one): (&String, &Found)| {
        // 前后几个字是从头一段里取的，说的也是它
        let mut title = one.talks.first().and_then(|talk| titles.get(talk)).cloned().unwrap_or_default();
        for value in found.keys() {
            title = title.replace(value.as_str(), &shown(value));
        }
        json!({ "id": id(value), "name": one.name, "shown": shown(value), "around": one.around, "sure": one.sure, "known": one.known,
            "talks": one.talks.len(), "title": title })
    };
    json!({ "found": all.into_iter().map(item).collect::<Vec<_>>() })
}

/// 一段字里换掉；短的只换认出来的那几处（「123456」在别处可能就是个数）
fn swap(text: &mut String, chosen: &[(String, String)]) -> bool {
    let mut changed = false;
    for (value, name) in chosen.iter().filter(|(value, _)| text.contains(value.as_str())).collect::<Vec<_>>() {
        if value.chars().count() >= MINIMUM_KNOWN_LENGTH {
            *text = text.replace(value.as_str(), &reference(name));
            changed = true;
            continue;
        }
        // 同一个值一次只报一处：换掉再认，直到没有
        while let Some(one) = secret_guard::shared().detect(text, false).into_iter().find(|one| one.value == *value) {
            text.replace_range(one.start..one.end, &reference(name));
            changed = true;
        }
    }
    changed
}

/// 有人正在用：这个大脑在干活的；别的目录的大脑看不到，一分钟内写过的就算
fn busy(talk: &str, path: &Path) -> bool {
    let fresh = || std::fs::metadata(path).and_then(|data| data.modified()).is_ok_and(|at| at.elapsed().unwrap_or_default().as_secs() < 60);
    mind::working(talk).is_some() || (!path.starts_with(home::project_dir()) && fresh())
}

/// 换一个文件；改过回 true。时间不变（会话按它排先后）
fn rewrite(path: &Path, chosen: &[(String, String)]) -> Result<bool, String> {
    let failed = |error: std::io::Error| format!("写不了 {}：{error}", path.display());
    let text = std::fs::read_to_string(path).map_err(failed)?;
    let before = std::fs::metadata(path).map_err(failed)?;
    let lined = path.extension().is_some_and(|kind| kind == "jsonl");
    let mut changed = false;
    let mut one = |line: &str| -> Option<Value> {
        let mut entry = serde_json::from_str::<Value>(line).ok()?;
        let mut here = false;
        walk(&mut entry, &mut |text| here |= swap(text, chosen));
        changed |= here;
        here.then_some(entry)
    };
    let new = if lined {
        let line = |line: &str| match one(line) {
            Some(entry) => format!("{entry}{}", if line.ends_with('\n') { "\n" } else { "" }),
            None => line.to_string(),
        };
        text.split_inclusive('\n').map(line).collect::<String>()
    } else {
        one(&text).map(|entry| format!("{entry:#}")).unwrap_or_default()
    };
    if !changed {
        return Ok(false);
    }
    let half = path.with_extension(format!("{}.half", uuid::Uuid::new_v4().simple()));
    let put = || -> std::io::Result<()> {
        std::fs::write(&half, &new)?;
        std::fs::set_permissions(&half, before.permissions())?;
        std::fs::File::options().write(true).open(&half)?.set_modified(before.modified()?)?;
        // 换的这会儿别的大脑又写了：不盖，说一声
        if std::fs::metadata(path)?.len() != text.len() as u64 {
            return Err(std::io::Error::other("它正在写，等会儿再来一次"));
        }
        std::fs::rename(&half, path)
    };
    put().map_err(|error| {
        let _ = std::fs::remove_file(&half);
        failed(error)
    })?;
    Ok(true)
}

/// 挑了的收进库、对话里换成名字 → `{secrets, talks, busy, failed}`：busy 是正在干活、没动的会话有几段
pub fn sweep(ids: &[String]) -> Result<Value, String> {
    let had = secrets::vault().names().len();
    let mut chosen: Vec<(String, String)> = Vec::new();
    for (_, value, name) in LAST.lock().unwrap().iter().filter(|one| ids.contains(&one.0)) {
        chosen.push((value.clone(), secrets::keep(name, value, SOURCE)?));
    }
    if chosen.len() < ids.len() {
        return Err("找到的过时了，再找一次".into());
    }
    let new = secrets::vault().names().len().saturating_sub(had);
    // 长的先换：短的可能是它的一截
    chosen.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
    let (mut talks, mut left, mut failed) = (HashSet::new(), HashSet::new(), Vec::new());
    if !chosen.is_empty() {
        for (talk, path) in files() {
            if busy(&talk, &path) {
                // 里面有挑了的才算
                if std::fs::read_to_string(&path).is_ok_and(|text| chosen.iter().any(|(value, _)| text.contains(value.as_str()))) {
                    left.insert(talk);
                }
                continue;
            }
            match rewrite(&path, &chosen) {
                Ok(true) => _ = talks.insert(talk),
                Ok(false) => {}
                Err(problem) => failed.push(problem),
            }
        }
    }
    Ok(json!({ "secrets": new, "talks": talks.len(), "busy": left.len(), "failed": failed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_and_swaps() {
        let _home = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        home::set_workspace(root.join("work"));
        let put = |path: &str, text: String| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9000);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
            path
        };
        // 拼起来写：源码里不放像真的一样的
        let token = format!("ghp_{}", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5");
        let line = |text: &str| format!("{}\n", json!({ "type": "message", "message": { "role": "user", "content": text } }));
        let title = format!("{}\n", json!({ "type": "title", "title": format!("用 {token} 推") }));
        let talk = "0b1d2c3e-0000-4000-8000-000000000001";
        let one = put(
            &format!("projects/p-1/sessions/{talk}.jsonl"),
            format!("{title}{}{}半行", line(&format!("令牌 {token}。")), line("没有的")),
        );
        let record = json!({ "id": "a", "task": format!("TOKEN={token} 再来"), "out": "DB_PASSWORD=Tr0ub4dor9x" });
        let two = put(&format!("projects/p-2/agents/{talk}/a.json"), record.to_string());
        put("secrets.json", json!({ "OLD": "known-value-77" }).to_string());
        let three = put("projects/p-2/sessions/0b1d2c3e-0000-4000-8000-000000000002.jsonl", line("用 known-value-77 连"));
        // 工具参数里转义过的私钥
        let key = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmU".repeat(4)
        );
        let call = json!({ "path": "id", "content": key }).to_string();
        let calls = json!({ "type": "message", "message": { "role": "assistant", "tool_calls": [{ "function": { "name": "write_file", "arguments": call } }] } });
        let four = put("projects/p-1/sessions/0b1d2c3e-0000-4000-8000-000000000003.jsonl", format!("{calls}\n"));
        // 别的目录的大脑刚写过的：不动
        let five = put("projects/p-2/sessions/0b1d2c3e-0000-4000-8000-000000000004.jsonl", line(&format!("又是 {token}")));
        std::fs::File::options().write(true).open(&five).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
        let old = std::fs::metadata(&one).unwrap().modified().unwrap();

        let seen = scan();
        assert!(
            !seen.to_string().contains(&token) && !seen.to_string().contains("Tr0ub4dor9x") && !seen.to_string().contains("known-value-77"),
            "{seen}"
        );
        let all = seen["found"].as_array().unwrap();
        let brief: Vec<_> = all
            .iter()
            .map(|one| (one["name"].as_str().unwrap(), one["sure"] == true, one["known"] == true, one["talks"].as_u64().unwrap()))
            .collect();
        let expected =
            [("GITHUB_TOKEN", true, false, 2), ("PRIVATE_KEY", true, false, 1), ("OLD", true, true, 1), ("DB_PASSWORD", false, false, 1)];
        assert_eq!(brief, expected, "{seen}");

        // 只收拿得准的；没挑的不动
        let ids: Vec<String> = all.iter().filter(|one| one["sure"] == true).map(|one| one["id"].as_str().unwrap().into()).collect();
        let done = sweep(&ids).unwrap();
        assert_eq!(done, json!({ "secrets": 2, "talks": 3, "busy": 1, "failed": [] }));
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        assert!(!read(&one).contains(&token) && read(&one).contains("令牌 ${secret:GITHUB_TOKEN}。") && read(&one).ends_with("半行"));
        assert!(read(&two).contains("${secret:GITHUB_TOKEN}") && read(&two).contains("Tr0ub4dor9x"));
        assert!(read(&three).contains("用 ${secret:OLD} 连"));
        let kept = std::fs::metadata(&one).unwrap().modified().unwrap();
        assert!(kept.duration_since(old).unwrap_or_default().as_secs() < 2, "时间变了，会话会乱序");
        let vault = secrets::vault();
        assert_eq!((vault.get("GITHUB_TOKEN"), vault.auto()["GITHUB_TOKEN"].source.as_str()), (Some(token.as_str()), SOURCE));
        let calls: Value = serde_json::from_str(&read(&four)).unwrap();
        let call: Value = serde_json::from_str(calls["message"]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!((&call["path"], &call["content"]), (&json!("id"), &json!("${secret:PRIVATE_KEY}")));
        assert_eq!(vault.get("PRIVATE_KEY"), Some(key.as_str()));
        // 剩没挑的、那段正忙的；等它歇了再收，还是原来的名字
        let rest = scan();
        assert_eq!(rest["found"].as_array().unwrap().len(), 2, "{rest}");
        std::fs::File::options().write(true).open(&five).unwrap().set_modified(old).unwrap();
        assert!(sweep(&ids).is_err(), "过时的要重新找");
        let token_id = vec![id(&token)];
        assert_eq!(sweep(&token_id).unwrap(), json!({ "secrets": 0, "talks": 1, "busy": 0, "failed": [] }));
        assert!(read(&five).contains("又是 ${secret:GITHUB_TOKEN}"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn short_ones_only_where_recognized() {
        let _home = home::own_home();
        let mut text = "密码是 Ab12cd，编号 Ab12cd9 和 Ab12cd".to_string();
        assert!(swap(&mut text, &[("Ab12cd".into(), "PASSWORD".into())]), "{text}");
        assert_eq!(text, "密码是 ${secret:PASSWORD}，编号 Ab12cd9 和 Ab12cd");
    }
}
