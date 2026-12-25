//! 插件（edith-friday 装的：`~/.edith/friday/plugins/<名字>/`，登记在旁边的 plugins.json）：命令、技能直接从它的文件夹读，
//! 名字前面带插件名（`ant:status`，同 Claude Code、Friday）；里面写的 ${CLAUDE_PLUGIN_ROOT} 换成它的文件夹。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::home;

#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub dir: PathBuf,
}

pub fn root() -> PathBuf {
    home::dir().join("friday").join("plugins")
}

/// 名字是一个文件夹名：带斜杠、点开头的不是 edith-friday 写的
fn plain(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', ':'])
}

/// 登记着的，关了的也在里面
pub fn registry(root: &Path) -> Vec<Value> {
    let known = home::read_json(&root.join("plugins.json")).unwrap_or_default();
    known["plugins"].as_array().into_iter().flatten().filter(|plugin| plugin["name"].as_str().is_some_and(plain)).cloned().collect()
}

/// 装着、没关掉的
pub fn enabled() -> Vec<Plugin> {
    enabled_in(&root())
}

pub fn enabled_in(root: &Path) -> Vec<Plugin> {
    let on = registry(root).into_iter().filter(|plugin| plugin["enabled"] != Value::Bool(false));
    let all = on.filter_map(|plugin| plugin["name"].as_str().map(|name| Plugin { name: name.to_string(), dir: root.join(name) }));
    all.filter(|plugin| plugin.dir.is_dir()).collect()
}

/// 从别的机器带来的，文件放好了：登记上。它的 MCP 服务、子智能体、钩子由 edith-friday 接上（起来时、列插件时）
pub fn register(name: &str, about: &Value) -> Result<(), String> {
    let _hold = home::hold();
    let path = root().join("plugins.json");
    if path.exists() && home::read_json(&path).is_none() {
        return Err(format!("{} 读不懂，没有改", path.display()));
    }
    let mut all = registry(&root());
    all.retain(|plugin| !plugin["name"].as_str().is_some_and(|other| other.eq_ignore_ascii_case(name)));
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    all.push(json!({ "name": name, "version": about["version"], "enabled": true, "source": about["source"], "installedAt": now,
        "contentHash": about["contentHash"] }));
    home::write_json(&path, &json!({ "plugins": all }))
}

impl Plugin {
    /// 它自己写的说明
    pub fn about(&self) -> String {
        let written = ["plugin.json", ".claude-plugin/plugin.json"].iter().find_map(|file| home::read_json(&self.dir.join(file)));
        written.and_then(|about| about["description"].as_str().map(str::to_string)).unwrap_or_default()
    }

    pub fn fill(&self, text: &str) -> String {
        let dir = crate::tools::slash_path(&self.dir);
        text.replace("${CLAUDE_PLUGIN_ROOT}", &dir).replace("${FRIDAY_PLUGIN_ROOT}", &dir)
    }
}

/// 名字对得上哪一个：全名先（不分大小写）；插件带的光写后半截、只有一个对得上时也认
pub fn named<'a, T>(all: &'a [T], wanted: &str, name: impl Fn(&T) -> &str, plugin: impl Fn(&T) -> Option<&Plugin>) -> Option<&'a T> {
    if let Some(one) = all.iter().find(|one| name(one).eq_ignore_ascii_case(wanted)) {
        return Some(one);
    }
    let short = |one: &&T| plugin(one).is_some_and(|plugin| name(one)[plugin.name.len() + 1..].eq_ignore_ascii_case(wanted));
    let mut found = all.iter().filter(short);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}
