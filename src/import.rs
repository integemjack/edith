//! 从这台上别的工具里拷进来（`import.list` / `import.take`；规则同 Friday 的 qt/docs/IMPORT.md，原来的不动）：
//! 记忆、MCP 服务、技能。`~/.claude` 下的技能、命令、子智能体本来就直接读，不用拷。
//!
//! - Claude Code（`~/.claude`、`~/.claude.json`）、Xcode 里的那份（`ClaudeAgentConfig/`）：CLAUDE.md、自动记忆、MCP 服务、Xcode 那份的技能；
//! - Codex（`CODEX_HOME`，没指时 `~/.codex`）、Xcode 里的那份（`codex/`）：AGENTS.md、`config.toml` 的 `mcp_servers`、技能；
//! - Friday：不止这三类，对话、模型和密钥、在线服务也搬（friday.rs）；
//! - Hermes（`HERMES_HOME`，没指时 `~/.hermes`）：`memories/`、技能（`config.yaml` 里的 MCP 服务没做）。
//!
//! 只列这里还没有的，同名的不盖。记忆里认出来的密钥不带值；MCP 服务的 env、请求头原样写进 mcp.json（只有自己能读），列的时候不给出来。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::Digest;

use crate::capabilities::{Layer, clean_name};
use crate::home;
use crate::skills::{field, split_header};

/// 自动记忆超过这么长的只记开头说明那句，附上原文在哪
const LONG: usize = 200;
/// 一个技能最多拷这么多文件、这么多字节
const FILES: usize = 2000;
const BYTES: u64 = 50 << 20;

enum What {
    Memory { kind: &'static str, project: String },
    Server(Value),
    Skill,
}

struct Item {
    from: &'static str,
    what: What,
    name: String,
    /// 记忆的全文；别的是说明
    text: String,
    path: PathBuf,
}

impl Item {
    fn kind(&self) -> &'static str {
        match self.what {
            What::Memory { .. } => "memory",
            What::Server(_) => "mcp",
            What::Skill => "skill",
        }
    }

    /// 同一样东西的认法：查重、`import.take` 都按它
    fn key(&self) -> String {
        match &self.what {
            What::Memory { project, .. } => memory_key(&self.text, project),
            What::Server(_) => format!("mcp|{}", clean_name(&self.name).to_lowercase()),
            What::Skill => format!("skill|{}", self.name.to_lowercase()),
        }
    }

    fn id(&self) -> String {
        sha2::Sha256::digest(self.key()).iter().take(10).map(|byte| format!("{byte:02x}")).collect()
    }
}

pub fn memory_key(text: &str, project: &str) -> String {
    let letters: String = text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    format!("memory|{letters}|{project}")
}

thread_local! {
    /// 自己找的那次（不是人点的）：不碰 Mac 上要用户允许才读得了的文件夹，免得凭空弹出系统的询问
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// 桌面、文稿、下载、iCloud 里的，或者链到那里的（Claude Code 的 memory 文件夹可以是个链接）：照链接写的认，不去碰它
pub fn guarded(path: &Path) -> bool {
    fn within(path: &Path, home: &Path, depth: usize) -> bool {
        if ["Desktop", "Documents", "Downloads", "Library/Mobile Documents"].iter().any(|dir| path.starts_with(home.join(dir))) {
            return true;
        }
        let mut at = PathBuf::new();
        for part in path.components() {
            if part == Component::ParentDir {
                at.pop();
                continue;
            }
            at.push(part);
            if depth > 0
                && let Ok(to) = std::fs::read_link(&at)
            {
                let to = at.parent().unwrap_or(Path::new("/")).join(to);
                let rest = path.strip_prefix(&at).unwrap_or(Path::new(""));
                return within(&if rest.as_os_str().is_empty() { to } else { to.join(rest) }, home, depth - 1);
            }
        }
        false
    }
    cfg!(target_os = "macos") && QUIET.get() && within(path, &home::user_home(), 8)
}

fn read(path: &Path) -> String {
    if guarded(path) {
        return String::new();
    }
    std::fs::read_to_string(path).unwrap_or_default().trim_start_matches('\u{feff}').replace("\r\n", "\n")
}

/// 文件夹里的东西，按名字排；点开头的不要
pub fn children(dir: &Path) -> Vec<PathBuf> {
    let hidden = |path: &PathBuf| path.file_name().is_none_or(|name| name.to_string_lossy().starts_with('.'));
    if guarded(dir) {
        return Vec::new();
    }
    let mut all: Vec<PathBuf> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|p| !hidden(p)).collect();
    all.sort();
    all
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// 认出来的密钥不带过来
pub fn without_secrets(text: &str) -> String {
    let mut found = friday_core::secret_guard::shared().detect(text, false);
    found.sort_by_key(|one| std::cmp::Reverse(one.start));
    let mut text = text.to_string();
    for one in found {
        text.replace_range(one.start..one.end, "（密钥没带过来）");
    }
    text
}

/// CLAUDE.md、AGENTS.md 拆成一条一条：每个顶层列表项（连同下面缩进的）、每段一条，前面带所在的标题；代码块跟着上一条
fn entries(text: &str) -> Vec<String> {
    fn flush(current: &mut Vec<&str>, heading: &str, all: &mut Vec<String>) {
        let body = std::mem::take(current).join("\n");
        let body = body.trim();
        if body.chars().count() >= 2 {
            all.push(if heading.is_empty() { body.to_string() } else { format!("{heading}：{body}") });
        }
    }
    let (mut all, mut current, mut heading, mut fenced) = (Vec::new(), Vec::new(), "", false);
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            current.push(raw);
        } else if fenced {
            current.push(raw);
        } else if line.is_empty() {
            flush(&mut current, heading, &mut all);
        } else if line.starts_with('#') {
            flush(&mut current, heading, &mut all);
            heading = line.trim_start_matches('#').trim();
        } else if let Some(item) = list_item(raw) {
            flush(&mut current, heading, &mut all);
            current.push(item);
        } else {
            current.push(if raw.starts_with([' ', '\t']) && !current.is_empty() { raw } else { line });
        }
    }
    flush(&mut current, heading, &mut all);
    all
}

/// 顶格的「- 」「* 」「1. 」后面那段
fn list_item(line: &str) -> Option<&str> {
    let bullet = ["- ", "* ", "+ "].iter().find_map(|mark| line.strip_prefix(mark));
    bullet.or_else(|| {
        let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == line.len() { None } else { rest.strip_prefix(". ").or(rest.strip_prefix(") ")) }
    })
}

#[derive(Default)]
struct Found(Vec<Item>);

impl Found {
    fn memory(&mut self, from: &'static str, text: &str, kind: &'static str, project: &str, path: &Path) {
        let text = without_secrets(text.trim());
        if !text.is_empty() {
            self.0.push(Item { from, what: What::Memory { kind, project: project.into() }, name: String::new(), text, path: path.into() });
        }
    }

    fn instructions(&mut self, from: &'static str, file: &Path) {
        for entry in entries(&read(file)) {
            self.memory(from, &entry, "preference", "", file);
        }
    }

    fn servers(&mut self, from: &'static str, servers: &Value, file: &Path) {
        for (name, value) in servers.as_object().into_iter().flatten() {
            let Some(config) = server(value) else { continue };
            let text = match config["url"].as_str() {
                // 地址里 ? 后面的可能是密钥
                Some(url) => url.split('?').next().unwrap_or("").to_string(),
                None => without_secrets(&command_line(&config)),
            };
            if !clean_name(name).is_empty() {
                self.0.push(Item { from, what: What::Server(config), name: name.clone(), text, path: file.into() });
            }
        }
    }

    /// 带 SKILL.md 的文件夹，往下最多找 depth 层；skip 是那个工具自带的
    fn skills(&mut self, from: &'static str, dir: &Path, depth: usize, skip: &HashSet<String>) {
        for folder in children(dir) {
            let file = folder.join("SKILL.md");
            if guarded(&folder) {
                continue;
            } else if file.is_file() {
                let name = file_name(&folder);
                if !skip.contains(&name.to_lowercase()) {
                    let (header, _) = split_header(&read(&file));
                    let text = field(&header, "description").unwrap_or_default();
                    self.0.push(Item { from, what: What::Skill, name, text, path: folder });
                }
            } else if depth > 1 && folder.is_dir() {
                self.skills(from, &folder, depth - 1, skip);
            }
        }
    }

    /// Claude Code 格式的配置文件夹；configs 是记着项目、MCP 服务的那个文件可能在哪
    fn claude(&mut self, from: &'static str, dir: &Path, configs: &[PathBuf]) {
        self.instructions(from, &dir.join("CLAUDE.md"));
        // 自动记忆的文件夹名是项目路径换掉字母数字以外的：照登记的路径对回去
        let mut projects = HashMap::new();
        for file in configs {
            let Some(config) = home::read_json(file) else { continue };
            self.servers(from, &config["mcpServers"], file);
            for (path, project) in config["projects"].as_object().into_iter().flatten() {
                let slug: String = path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
                let path = crate::tools::slash_path(Path::new(path));
                // 它自己的临时工作区不要
                if !path.contains("/.claude/worktrees/") && !path.contains("/scratch-workspaces/") {
                    projects.insert(slug, path);
                }
                self.servers(from, &project["mcpServers"], file);
            }
        }
        for folder in children(&dir.join("projects")) {
            let project = projects.get(&file_name(&folder)).map(String::as_str);
            for file in children(&folder.join("memory")) {
                let name = file_name(&file).to_lowercase();
                // MEMORY*.md 是目录
                if name.ends_with(".md") && !name.starts_with("memory") {
                    self.auto_memory(from, &file, project);
                }
            }
        }
    }

    /// 一条自动记忆：说用户是谁的到哪都适用，别的只在那个项目里用（不知道是哪个项目的不要）
    fn auto_memory(&mut self, from: &'static str, file: &Path, project: Option<&str>) {
        let (header, body) = split_header(&read(file));
        let kind = header.lines().find_map(|line| line.trim().strip_prefix("type:")).unwrap_or("");
        let kind = kind.trim().trim_matches(['"', '\'']).to_lowercase();
        let Some(project) = (if kind == "user" { Some("") } else { project }) else { return };
        let (about, body) = (field(&header, "description").unwrap_or_default(), body.trim());
        let whole = if about.is_empty() || body.contains(&about) { body.to_string() } else { format!("{about}\n{body}") };
        let text = if whole.chars().count() <= LONG {
            whole
        } else {
            let line = if about.is_empty() { body.lines().next().unwrap_or("").chars().take(LONG).collect() } else { about };
            format!("{line}（全文：{}）", file.display())
        };
        self.memory(from, &text, if ["user", "feedback"].contains(&kind.as_str()) { "preference" } else { "fact" }, project, file);
    }

    fn codex(&mut self, from: &'static str, dir: &Path) {
        self.instructions(from, &dir.join("AGENTS.md"));
        let file = dir.join("config.toml");
        if let Ok(config) = toml::from_str::<Value>(&read(&file)) {
            self.servers(from, &config["mcp_servers"], &file);
        }
        self.skills(from, &dir.join("skills"), 1, &HashSet::new());
    }

    fn hermes(&mut self, dir: &Path) {
        for (name, kind) in [("USER.md", "preference"), ("MEMORY.md", "fact")] {
            let file = dir.join("memories").join(name);
            for entry in read(&file).split("\n§\n") {
                self.memory("Hermes", entry, kind, "", &file);
            }
        }
        let skills = dir.join("skills");
        let bundled = read(&skills.join(".bundled_manifest"));
        let bundled = bundled.lines().filter_map(|line| line.split(':').next()).map(|name| name.trim().to_lowercase()).collect();
        self.skills("Hermes", &skills, 3, &bundled);
    }
}

/// 认成这里的 MCP 配置（只留用得上的几项）；没有命令也没有地址的不要
fn server(value: &Value) -> Option<Value> {
    let mut config = Map::new();
    let take = |keys: &[&str]| keys.iter().map(|key| &value[*key]).find(|value| !value.is_null()).cloned();
    for (key, from) in [
        ("command", &["command"][..]),
        ("args", &["args"]),
        ("env", &["env"]),
        ("cwd", &["cwd"]),
        ("type", &["type"]),
        ("url", &["url", "serverUrl"]),
        ("headers", &["headers", "http_headers"]),
    ] {
        if let Some(value) = take(from) {
            config.insert(key.into(), value);
        }
    }
    if value["disabled"] == true || value["enabled"] == false {
        config.insert("disabled".into(), json!(true));
    }
    let some = |key: &str| config.get(key).and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty());
    (some("command") || some("url")).then_some(Value::Object(config))
}

pub fn command_line(config: &Value) -> String {
    let args = config["args"].as_array().into_iter().flatten().filter_map(Value::as_str);
    config["command"].as_str().into_iter().chain(args).collect::<Vec<_>>().join(" ")
}

/// 环境变量指的文件夹，没指时用家目录下的
fn place(variable: &str, usual: &str) -> PathBuf {
    std::env::var_os(variable).filter(|dir| !dir.is_empty()).map(PathBuf::from).unwrap_or_else(|| home::user_home().join(usual))
}

/// 找一遍；这里已经有的、重复的去掉
fn scan() -> Vec<Item> {
    let mut found = Found::default();
    let claude = crate::skills::claude_dir();
    // 换过位置的，配置在那个文件夹里；没换过的在家目录
    let config =
        if std::env::var("CLAUDE_CONFIG_DIR").is_ok_and(|dir| !dir.trim().is_empty()) { claude.clone() } else { home::user_home() };
    found.claude("Claude Code", &claude, &[config.join(".claude.json")]);
    found.codex("Codex", &place("CODEX_HOME", ".codex"));
    if cfg!(target_os = "macos") {
        let xcode = home::user_home().join("Library/Developer/Xcode/CodingAssistant");
        let dir = xcode.join("ClaudeAgentConfig");
        found.claude("Xcode", &dir, &[dir.join(".claude.json"), dir.join(".claude")]);
        found.skills("Xcode", &dir.join("skills"), 1, &HashSet::new());
        found.codex("Xcode", &xcode.join("codex"));
        let file = xcode.join("mcp-servers.json");
        let servers = home::read_json(&file).unwrap_or_default();
        found.servers("Xcode", if servers["mcpServers"].is_object() { &servers["mcpServers"] } else { &servers["servers"] }, &file);
    }
    let hermes = if cfg!(windows) { std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("hermes")) } else { None };
    found.hermes(&hermes.filter(|_| std::env::var_os("HERMES_HOME").is_none()).unwrap_or_else(|| place("HERMES_HOME", ".hermes")));

    let text = |item: &Value, key: &str| item[key].as_str().unwrap_or("").to_string();
    // 归档了的也算有：忘掉的不再带回来
    let mut have: HashSet<String> =
        crate::memory::book().load().iter().map(|item| memory_key(&text(item, "text"), &text(item, "project"))).collect();
    have.extend(crate::mcp::configs().into_keys().map(|name| format!("mcp|{}", name.to_lowercase())));
    for skill in crate::skills::list() {
        have.insert(format!("skill|{}", skill.name.to_lowercase()));
        have.extend(skill.file.parent().map(|folder| format!("skill|{}", file_name(folder).to_lowercase())));
    }
    found.0.retain(|item| have.insert(item.key()));
    found.0
}

/// quiet：自己找的那次（见 QUIET）
pub fn list(quiet: bool) -> Value {
    QUIET.set(quiet);
    // Friday 的在前面：两处都有的算它的
    let (mut items, all) = (crate::friday::list(quiet), scan());
    QUIET.set(false);
    let had: HashSet<String> = items.iter().filter_map(|item| item["id"].as_str().map(str::to_string)).collect();
    let one = |item: &Item| {
        let project = if let What::Memory { project, .. } = &item.what { project.as_str() } else { "" };
        json!({ "id": item.id(), "from": item.from, "kind": item.kind(), "name": item.name, "text": item.text, "project": project,
            "file": item.path.display().to_string() })
    };
    items.extend(all.iter().filter(|item| !had.contains(&item.id())).map(one));
    json!({ "items": items, "friday": crate::friday::places() })
}

/// 拷进来：`{ids}` → `{memory, mcp, skill（各几个；Friday 的还有 session、model、service、key、plugin 这些）, failed: [没成的，为什么]}`
pub fn take(params: &Value) -> Result<Value, String> {
    let wanted: HashSet<String> =
        params["ids"].as_array().ok_or("要给 ids")?.iter().filter_map(Value::as_str).map(str::to_string).collect();
    let mut out = crate::friday::take(&wanted);
    let (mut counts, mut failed, mut memories) = (HashMap::from([("memory", 0), ("mcp", 0), ("skill", 0)]), Vec::new(), Vec::new());
    for item in scan().into_iter().filter(|item| wanted.contains(&item.id())) {
        let kind = item.kind();
        let done = match item.what {
            What::Memory { kind, project } => {
                memories.push((item.text, kind, project, format!("import:{}", item.from), false));
                continue;
            }
            What::Server(config) => crate::mcp::save(&item.name, config, Layer::Global),
            What::Skill => copy_skill(&item.path, &home::dir().join("skills").join(&item.name)),
        };
        match done {
            Ok(()) => *counts.get_mut(kind).unwrap() += 1,
            Err(error) => failed.push(format!("{}：{error}", item.name)),
        }
    }
    if !memories.is_empty() {
        let count = memories.len();
        match crate::memory::book().add_all(memories) {
            Ok(()) => *counts.get_mut("memory").unwrap() = count,
            Err(error) => failed.push(format!("记忆：{error}")),
        }
    }
    for (kind, count) in counts {
        out[kind] = json!(out[kind].as_u64().unwrap_or(0) + count as u64);
    }
    failed.extend(out["failed"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
    out["failed"] = json!(failed);
    Ok(out)
}

/// 先拷到旁边再换名，拷到一半不会被当成技能
fn copy_skill(from: &Path, to: &Path) -> Result<(), String> {
    fn walk(from: &Path, to: &Path, depth: usize, left: &mut (usize, u64)) -> Result<(), String> {
        let bad = |error: std::io::Error| format!("拷不了 {}：{error}", from.display());
        // 链接绕圈的到这儿停下
        if depth > 12 {
            return Err("文件夹套得太深".into());
        }
        std::fs::create_dir_all(to).map_err(bad)?;
        for entry in std::fs::read_dir(from).map_err(bad)?.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            if name == ".git" {
                continue;
            }
            let Ok(about) = std::fs::metadata(&path) else { continue };
            if about.is_dir() {
                walk(&path, &to.join(name), depth + 1, left)?;
            } else if about.is_file() {
                if left.0 == 0 || left.1 < about.len() {
                    return Err("太大了，没拷".into());
                }
                *left = (left.0 - 1, left.1 - about.len());
                std::fs::copy(&path, to.join(name)).map_err(bad)?;
            }
        }
        Ok(())
    }
    let half = to.with_file_name(format!(".{}-{}", file_name(to), std::process::id()));
    let done = walk(from, &half, 0, &mut (FILES, BYTES))
        .and_then(|_| std::fs::rename(&half, to).map_err(|error| format!("放不进 {}：{error}", to.display())));
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&half);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_instructions() {
        let text = "开头一段\n接着\n\n# 提交\n- 用中文\n  - 一行说清\n- 不加署名\n\n```\ncargo test\n```\n1. 先测\n嗯\n";
        assert_eq!(
            entries(text),
            ["开头一段\n接着", "提交：用中文\n  - 一行说清", "提交：不加署名", "提交：```\ncargo test\n```", "提交：先测\n嗯"]
        );
    }

    /// 自己找的时候不碰桌面、文稿里的，链过去的也不碰；人点的照读
    #[cfg(target_os = "macos")]
    #[test]
    fn a_quiet_look_stays_out_of_guarded_folders() {
        let home = home::user_home();
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("edith-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("own")).unwrap();
        // 指着的那头不存在也认得出来：只看链接写的是哪
        std::os::unix::fs::symlink(home.join("Desktop/没有这个/memory"), dir.join("linked")).unwrap();
        std::os::unix::fs::symlink("linked", dir.join("twice")).unwrap();
        let of = |name: &str| guarded(&dir.join(name));
        assert!(!of("linked/x.md"));
        QUIET.set(true);
        assert_eq!([of("own/x.md"), of("linked"), of("linked/x.md"), of("twice/x.md")], [false, true, true, true]);
        assert!(guarded(&home.join("Documents/a")) && !guarded(&home.join(".claude/CLAUDE.md")));
        QUIET.set(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn understands_servers() {
        let codex: Value =
            toml::from_str("[mcp_servers.x]\nurl = \"https://x.com/mcp\"\nhttp_headers = { A = \"b\" }\nenabled = false\n").unwrap();
        assert_eq!(
            server(&codex["mcp_servers"]["x"]).unwrap(),
            json!({ "url": "https://x.com/mcp", "headers": { "A": "b" }, "disabled": true })
        );
        assert!(server(&json!({ "args": ["x"] })).is_none());
        let mut found = Found::default();
        found.servers(
            "Codex",
            &json!({ "a": { "url": "https://x.com/mcp?key=1" }, "b": { "command": "npx", "args": ["-y", "b"] } }),
            Path::new("f"),
        );
        assert_eq!(found.0.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["https://x.com/mcp", "npx -y b"]);
    }

    #[test]
    fn leaves_secrets_behind() {
        let text = without_secrets("测试站的 key 是 sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD，别外传");
        assert!(!text.contains("abcdefghijkl") && text.contains("没带过来") && text.ends_with("别外传"), "{text}");
    }
}
