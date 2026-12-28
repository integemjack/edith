//! 从 Friday 搬设置（friday.rs 的一部分）。Mac 版存在系统的偏好设置里，Qt 版存在数据目录的 settings.ini，键名一样。
//! 归大脑管的在这搬，写进 config.json；归 edith-friday、桌面端管的由它们自己搬，值经 `friday::places` 的 `prefs` 带过去。
//! 它没改过的、和这边一样的不列；这边也改过的标 `careful`（先不勾，自己找的那次不列）。「都不问」不带；提示词两边不一样，也不带。

use std::collections::HashSet;
use std::path::Path;

use friday_core::engines::{self, EngineConfig};
use serde_json::{Map, Value, json};

use crate::{desk, home, pack, staff};

/// 它改过的设置：键（带分组的写成「voiceMode.patience」）和值。FRIDAY_DATA_DIR 定了数据在哪的，不看系统里的
pub fn read(dir: &Path) -> Map<String, Value> {
    if let Ok(text) = std::fs::read_to_string(dir.join("settings.ini")) {
        return ini(&text);
    }
    if !cfg!(target_os = "macos") || std::env::var_os("FRIDAY_DATA_DIR").is_some_and(|dir| !dir.is_empty()) {
        return Map::new();
    }
    let output = friday_core::launch::output(std::process::Command::new("/usr/bin/defaults").args(["export", "com.example.Friday", "-"]));
    output.map(|output| plist(&String::from_utf8_lossy(&output.stdout))).unwrap_or_default()
}

/// 不归大脑管的那几样
pub fn others(all: Map<String, Value>) -> Map<String, Value> {
    let known = ["colorTheme", "sidebarSortMode", "compactTranscript", "showMenuBarIcon", "autoUpdate", "downloadSource", "shortcuts.talk"];
    all.into_iter().filter(|(key, _)| known.contains(&&**key) || key.starts_with("voiceMode.") || key.starts_with("builtinHook.")).collect()
}

// MARK: 读

/// `defaults export` 给的 XML。日期、二进制的用不着，是空的
fn plist(text: &str) -> Map<String, Value> {
    let mut rest = text.find("<dict").map_or("", |at| &text[at..]);
    match element(&mut rest) {
        Some(Value::Object(all)) => all,
        _ => Map::new(),
    }
}

/// 下一个元素；到头了、碰到收尾的标签是 None
fn element(rest: &mut &str) -> Option<Value> {
    let (_, inside) = rest.split_once('<')?;
    let (tag, after) = inside.split_once('>')?;
    *rest = after;
    let empty = tag.ends_with('/');
    let name = tag.trim_end_matches('/').split_whitespace().next()?;
    Some(match name {
        "true" | "false" => json!(name == "true"),
        "array" | "dict" if empty => {
            if name == "dict" {
                json!({})
            } else {
                json!([])
            }
        }
        "array" => Value::Array(std::iter::from_fn(|| element(rest)).collect()),
        "dict" => {
            let mut all = Map::new();
            while let Some(key) = element(rest) {
                all.insert(key.as_str()?.to_string(), element(rest)?);
            }
            Value::Object(all)
        }
        _ if name.starts_with('/') => return None,
        _ if empty => json!(""),
        _ => {
            let (text, after) = rest.split_once('<')?;
            *rest = after.split_once('>')?.1;
            match name {
                "integer" | "real" => serde_json::from_str(text.trim()).unwrap_or_default(),
                "key" | "string" => json!(
                    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
                ),
                _ => Value::Null,
            }
        }
    })
}

/// QSettings 写的
fn ini(text: &str) -> Map<String, Value> {
    let (mut all, mut group) = (Map::new(), String::new());
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            group = if name == "General" { String::new() } else { format!("{name}.") };
        } else if let Some((key, value)) = line.split_once('=') {
            all.insert(format!("{group}{}", key.replace('\\', ".")), ini_value(value));
        }
    }
    all
}

/// 逗号隔开的是列表；带逗号的、有怪字的用引号括着；只有一样的列表和一个字串分不出来
fn ini_value(text: &str) -> Value {
    let (mut all, mut one, mut quoted, mut chars) = (Vec::new(), String::new(), false, text.trim().chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => all.push(json!(std::mem::take(&mut one).trim())),
            '\\' => match chars.next() {
                Some('x') => {
                    let mut code = 0;
                    while let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)).filter(|_| code < 0x1000) {
                        code = code * 16 + digit;
                        chars.next();
                    }
                    one.extend(char::from_u32(code));
                }
                Some('n') => one.push('\n'),
                other => one.extend(other),
            },
            _ => one.push(c),
        }
    }
    let one = one.trim();
    if !all.is_empty() {
        all.push(json!(one));
        return Value::Array(all);
    }
    match one {
        "true" | "false" => json!(one == "true"),
        "@Invalid()" => Value::Null,
        _ => one.parse::<i64>().map_or_else(|_| json!(one), |number| json!(number)),
    }
}

/// 列表；只有一样的读出来是个字串
fn list(value: &Value) -> Vec<String> {
    let one = value.as_str().filter(|one| !one.is_empty()).map(str::to_string);
    value.as_array().into_iter().flatten().filter_map(|one| one.as_str().map(str::to_string)).chain(one).collect()
}

// MARK: 归大脑管的

/// 一样：config.json 里的键、叫什么、它那边是什么
struct One {
    key: &'static str,
    name: &'static str,
    text: String,
    value: Value,
    /// 说的那几个模型这边一个也没有（还没搬）
    waits: bool,
}

/// 没改过时是什么
fn usual(key: &str) -> Value {
    match key {
        "defaultPermissionMode" => json!("auto"),
        "quotaFallback" => json!("switch"),
        "subAgentEngineID" => json!(""),
        "confirmPaidCalls" => json!(false),
        _ => json!([]),
    }
}

/// 列表不管先后
fn same(a: &Value, b: &Value) -> bool {
    match (a.as_array(), b.as_array()) {
        (Some(a), Some(b)) => a.iter().collect::<HashSet<_>>() == b.iter().collect(),
        _ => a == b,
    }
}

fn all(dir: &Path, config: &Value) -> Vec<One> {
    let prefs = read(dir);
    let mut all = Vec::new();
    if prefs.is_empty() {
        return all;
    }
    let said = |key: &str| prefs.get(key).cloned().unwrap_or_default();
    let mut add = |key, name, text: String, value| all.push(One { key, name, text, value, waits: false });
    if said("defaultPermissionMode") == "plan" {
        add("defaultPermissionMode", "新会话的权限", "计划".into(), json!("plan"));
    }
    if prefs.contains_key("userStopsOff") {
        let off = list(&said("userStopsOff"));
        let off: Vec<_> = home::stop_list().into_iter().filter(|(key, ..)| off.iter().any(|one| one == key)).collect();
        let names: Vec<_> = off.iter().map(|(_, title, _)| *title).collect();
        add("userStopsOff", "哪些事停下来交给你", format!("不停：{}", names.join("、")), off.iter().map(|(key, ..)| *key).collect());
    }
    if said("confirmPaidCalls") == true {
        add("confirmPaidCalls", "用按量计费的生图、生视频前先问", "开".into(), json!(true));
    }
    if said("quotaFallback") == "wait" {
        add("quotaFallback", "额度用完时", "等恢复".into(), json!("wait"));
    }
    let off = list(&said("disabledTools"));
    if !off.is_empty() {
        add("disabledTools", "关掉的工具", off.join("、"), json!(off));
    }
    // 说到模型的：换成这边同一个的编号
    let (theirs, ours) = (engines::load(&dir.join("engines.json")), desk::listed(config));
    let find = |id: &str| theirs.iter().find(|engine| engine.id == id && engine.disabled != Some(true));
    let at = |engine: &EngineConfig| pack::model_key(&engine.base_url, &engine.model);
    let here = |engine: &EngineConfig| ours.iter().find(|one| at(one) == at(engine)).map(|one| one.id.clone());
    let off: Vec<_> = list(&said("disallowedSubAgentEngines")).iter().filter_map(|id| find(id)).collect();
    if !off.is_empty() {
        let (text, value) = (format!("{} 个", off.len()), off.iter().filter_map(|engine| here(engine)).collect::<Vec<_>>());
        all.push(One {
            key: "disallowedSubAgentEngines",
            name: "子智能体不用哪些模型",
            text,
            waits: value.is_empty(),
            value: json!(value),
        });
    }
    let id = said("subAgentEngineID").as_str().unwrap_or("").to_string();
    let (key, name) = ("subAgentEngineID", "子智能体用哪个模型");
    if id == staff::AUTO {
        all.push(One { key, name, text: "按活挑".into(), value: json!(id), waits: false });
    } else if let Some(engine) = find(&id) {
        let value = here(engine);
        all.push(One { key, name, text: engine.title.clone(), waits: value.is_none(), value: json!(value) });
    }
    // 等着模型的，这边已经选过就算了
    all.retain(|one| {
        let usual = usual(one.key);
        let now = if config[one.key].is_null() { &usual } else { &config[one.key] };
        if one.waits { same(now, &usual) } else { !same(now, &one.value) && !same(&usual, &one.value) }
    });
    all
}

fn config() -> Value {
    home::read_json(&home::dir().join("config.json")).unwrap_or_default()
}

fn id(one: &One) -> String {
    pack::hash(&format!("setting|{}", one.key))
}

/// 能搬的，写法同 `import.list`
pub fn items(dir: &Path) -> Vec<Value> {
    let config = config();
    let one = |one: &One| {
        let careful = !config[one.key].is_null() && !same(&config[one.key], &usual(one.key));
        json!({ "id": id(one), "kind": "setting", "name": one.name, "text": one.text, "project": "", "careful": careful })
    };
    all(dir, &config).iter().map(one).collect()
}

/// 搬挑了的（模型已经搬完了）：几样、没成的
pub fn take(dir: &Path, wanted: &HashSet<String>) -> (usize, Vec<String>) {
    let picked = all(dir, &config()).into_iter().filter(|one| wanted.contains(&id(one)));
    let (waits, picked): (Vec<_>, Vec<_>) = picked.partition(|one| one.waits);
    let mut failed: Vec<String> = waits.iter().map(|one| format!("设置「{}」：说的模型没搬过来", one.name)).collect();
    if picked.is_empty() {
        return (0, failed);
    }
    let put = desk::configure(|config| {
        for one in &picked {
            config[one.key] = one.value.clone();
        }
        Ok(())
    });
    match put {
        Ok(()) => (picked.len(), failed),
        Err(error) => {
            failed.push(format!("设置：{error}"));
            (0, failed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_mac_keeps() {
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>colorTheme</key>
	<string>sage</string>
	<key>什么 &amp;lt; 时候</key>
	<date>2026-10-01T02:00:00Z</date>
	<key>没有的</key>
	<array/>
	<key>里面</key>
	<dict>
		<key>colorTheme</key>
		<string>别的</string>
	</dict>
	<key>一串</key>
	<data>
	AAEC
	</data>
	<key>userStopsOff</key>
	<array>
		<string>money</string>
		<string></string>
		<string>system</string>
	</array>
	<key>autoUpdate</key>
	<false/>
	<key>空</key>
	<string/>
	<key>voiceMode.patience</key>
	<integer>2</integer>
	<key>宽</key>
	<real>250.5</real>
</dict>
</plist>
"#;
        let want = json!({ "colorTheme": "sage", "什么 &lt; 时候": null, "没有的": [], "里面": { "colorTheme": "别的" }, "一串": null,
            "userStopsOff": ["money", "", "system"], "autoUpdate": false, "空": "", "voiceMode.patience": 2, "宽": 250.5 });
        assert_eq!(json!(plist(text)), want);
        assert!(plist("").is_empty() && plist("<dict><key>断在").is_empty());
    }

    #[test]
    fn reads_what_qt_keeps() {
        let text = "[General]\r\nautoUpdate=false\r\nuserStopsOff=money, system\r\none=money\r\nnone=@Invalid()\r\n\
                    path=\"D:\\\\a, b\"\r\nname=\\x5927\\x5c0f x\r\nbuiltinHook.organize=false\r\n\r\n[voiceMode]\r\npatience=2\r\n\r\n[shortcuts]\r\ntalk=Ctrl+Shift+F\r\n";
        let all = ini(text);
        let want = json!({ "autoUpdate": false, "userStopsOff": ["money", "system"], "one": "money", "none": null, "path": "D:\\a, b", "name": "大小 x",
            "builtinHook.organize": false, "voiceMode.patience": 2, "shortcuts.talk": "Ctrl+Shift+F" });
        assert_eq!(json!(all), want);
        assert_eq!((list(&all["one"]), list(&all["userStopsOff"]).len(), list(&all["none"]).len()), (vec!["money".to_string()], 2, 0));
        let mut others: Vec<_> = others(all).into_iter().map(|(key, _)| key).collect();
        others.sort();
        assert_eq!(others, ["autoUpdate", "builtinHook.organize", "shortcuts.talk", "voiceMode.patience"]);
    }
}
