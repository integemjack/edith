//! 插件（edith-friday 装的：`~/.edith/friday/plugins/<名字>/`，登记在旁边的 plugins.json）：命令、技能直接从它的文件夹读，
//! 名字前面带插件名（`ant:status`，同 Claude Code、Friday）；里面写的 ${CLAUDE_PLUGIN_ROOT} 换成它的文件夹。

use std::path::PathBuf;

use serde_json::Value;

use crate::home;

#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub dir: PathBuf,
}

/// 装着、没关掉的
pub fn enabled() -> Vec<Plugin> {
    let root = home::dir().join("friday").join("plugins");
    let known = home::read_json(&root.join("plugins.json")).unwrap_or_default();
    let on = known["plugins"].as_array().into_iter().flatten().filter(|plugin| plugin["enabled"] != Value::Bool(false));
    // 名字是一个文件夹名：带斜杠、.. 的不是它写的
    let names =
        on.filter_map(|plugin| plugin["name"].as_str()).filter(|name| !name.is_empty() && !name.contains(['/', '\\']) && *name != "..");
    names.map(|name| Plugin { name: name.to_string(), dir: root.join(name) }).filter(|plugin| plugin.dir.is_dir()).collect()
}

impl Plugin {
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
