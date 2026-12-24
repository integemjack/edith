//! 设置 › 智能体：看、加、改、删现成的子智能体和「/」命令（都是一个 .md 一个，格式见 subagents.rs、commands.rs）；
//! 设置 › 扩展：加、改、删技能（一个文件夹一个，改的是里面的 SKILL.md，删是挪走整个文件夹；只动 `~/.edith/skills` 里自己的）。
//! 改的时候只动给了的几项，头里别的（model、allowed-tools、注释）原样留着；新加的放在 `~/.edith` 下面；删掉是挪进 `~/.edith/trash`。
//! Friday 插件带的只能看。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::home;
use crate::skills::{field, split_header};
use crate::{commands, skills, subagents};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Agent,
    Command,
    Skill,
}

struct Def {
    name: String,
    description: String,
    source: &'static str,
    file: PathBuf,
    fixed: bool,
}

impl Kind {
    fn of(params: &Value) -> Result<Kind, String> {
        match params["kind"].as_str() {
            Some("agent") => Ok(Kind::Agent),
            Some("command") => Ok(Kind::Command),
            Some("skill") => Ok(Kind::Skill),
            _ => Err("kind 要是 agent、command 或 skill".into()),
        }
    }

    fn all(self) -> Vec<Def> {
        if self == Kind::Command {
            let all = commands::commands().into_iter();
            return all
                .map(|c| Def { name: c.name, description: c.description, source: c.source, fixed: c.plugin.is_some(), file: c.file })
                .collect();
        }
        if self == Kind::Skill {
            let all = skills::list().into_iter();
            return all
                .map(|s| Def { name: s.name, description: s.description, source: s.source, file: s.file, fixed: s.source != "EDITH" })
                .collect();
        }
        let title = |source: &str| match source {
            "project" => "项目",
            "claude" => "Claude Code",
            "plugin" => "插件",
            _ => "我的",
        };
        let all = subagents::all().into_iter();
        all.map(|a| Def { name: a.name, description: a.description, source: title(a.source), file: a.file, fixed: a.source == "plugin" })
            .collect()
    }

    fn find(self, name: &str) -> Result<Def, String> {
        self.all().into_iter().find(|def| def.name == name).ok_or_else(|| format!("没有「{name}」：可能刚被删掉或改了名"))
    }

    /// 能改的
    fn mine(self, name: &str) -> Result<Def, String> {
        let def = self.find(name)?;
        if def.fixed { Err(format!("「{name}」是{}的，到那边去改", def.source)) } else { Ok(def) }
    }

    /// 起的名字行不行
    fn check(self, name: &str) -> Result<(), String> {
        let bad = |c: char| c.is_whitespace() || c.is_control() || "/\\<>\"|?*".contains(c) || (self != Kind::Command && c == ':');
        if name.is_empty() {
            return Err("要起个名字".into());
        }
        if name.chars().count() > 64 || name.contains(bad) || name.split(':').any(|part| part.is_empty() || part.starts_with('.')) {
            return Err("名字里不能有空格、斜杠这些，也别超过 64 个字".into());
        }
        Ok(())
    }
}

pub fn list() -> Value {
    let show = |kind: Kind| -> Vec<Value> {
        let all = kind.all().into_iter();
        all.map(|d| json!({ "name": d.name, "description": d.description, "source": d.source, "file": d.file, "fixed": d.fixed })).collect()
    };
    json!({ "agents": show(Kind::Agent), "commands": show(Kind::Command) })
}

/// 改之前先读：`{name, description, tools, hint, body, …}`
pub fn get(params: &Value) -> Result<Value, String> {
    let def = Kind::of(params)?.find(params["name"].as_str().unwrap_or(""))?;
    let text = std::fs::read_to_string(&def.file).map_err(|error| format!("读不了：{error}"))?;
    let (header, body) = split_header(&text);
    let part = |key: &str| field(&header, key).unwrap_or_default();
    Ok(json!({
        "name": def.name, "description": part("description"), "tools": subagents::split_tools(&part("tools")).join(", "),
        "hint": part("argument-hint"), "body": body.trim(), "source": def.source, "file": def.file, "fixed": def.fixed,
    }))
}

/// 头里的一项换成这个值（空的就去掉这项），别的行不动
fn put(header: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = header.lines().map(str::to_string).collect();
    let at =
        lines.iter().position(|line| line.split_once(':').is_some_and(|(name, _)| name.trim() == key && !name.starts_with([' ', '\t'])));
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let new = (!value.is_empty()).then(|| format!("{key}: {}", quoted(&value)));
    match at {
        Some(at) => {
            // 值写在下面几行的（key: | 、YAML 列表）一起换掉
            let under = |line: &&String| line.starts_with([' ', '\t']) || line.starts_with("- ");
            let end = at + 1 + lines[at + 1..].iter().take_while(under).count();
            lines.splice(at..end, new);
        }
        None => lines.extend(new),
    }
    lines.join("\n")
}

/// 直接写 YAML 会读错的才加引号
fn quoted(value: &str) -> String {
    let odd = value.contains(": ")
        || value.contains(" #")
        || value.ends_with(':')
        || value.starts_with(|c: char| "[]{}&*!|>'\"%@`#,?-:".contains(c));
    match (odd, value.contains('"'), value.contains('\'')) {
        (false, ..) => value.to_string(),
        (_, false, _) if !value.contains('\\') => format!("\"{value}\""),
        (_, _, false) => format!("'{value}'"),
        _ => value.to_string(),
    }
}

/// 存一个：`{kind, old?, name, description?, tools?, hint?, body}`，old 是原来叫什么（没有就是新加的）
pub fn save(params: &Value) -> Result<(), String> {
    let kind = Kind::of(params)?;
    let text = |key: &str| params[key].as_str().map(str::trim).unwrap_or("");
    let (name, body) = (text("name").trim_start_matches('/'), text("body"));
    let old = params["old"].as_str().filter(|old| !old.is_empty()).map(|old| kind.mine(old)).transpose()?;
    let renamed = old.as_ref().is_none_or(|old| old.name != name);
    if renamed {
        kind.check(name)?;
        let same = |def: &Def| def.name.eq_ignore_ascii_case(name) && old.as_ref().is_none_or(|old| old.file != def.file);
        if let Some(have) = kind.all().iter().find(|def| same(def)) {
            return Err(format!("已经有叫「{}」的了（{}）", have.name, have.source));
        }
    }
    if body.is_empty() {
        return Err(match kind {
            Kind::Agent => "写上它是谁、怎么做事",
            Kind::Command => "写上打了这个命令要它做什么",
            Kind::Skill => "写上怎么做：步骤、要注意的",
        }
        .into());
    }
    if kind != Kind::Command && text("description").is_empty() {
        return Err(format!("写上什么时候{}：模型靠这句决定", if kind == Kind::Agent { "派它" } else { "用" }));
    }

    let now = match &old {
        Some(old) => std::fs::read_to_string(&old.file).map_err(|error| format!("读不了：{error}"))?,
        None => String::new(),
    };
    let (header, _) = split_header(&now);
    let mut header = header.trim_matches(['\r', '\n']).to_string();
    let mut change = |key: &str, value: &str| {
        let before = field(&header, key).unwrap_or_default();
        let same = if key == "tools" { subagents::split_tools(&before) == subagents::split_tools(value) } else { before.trim() == value };
        if !same {
            header = put(&header, key, value);
        }
    };
    if kind != Kind::Command && renamed {
        change("name", name);
    }
    for (key, given) in [("description", "description"), ("tools", "tools"), ("argument-hint", "hint")] {
        if params[given].is_string() {
            change(key, text(given));
        }
    }
    let whole = if header.is_empty() { format!("{body}\n") } else { format!("---\n{header}\n---\n\n{body}\n") };

    let named = |root: &Path| name.split(':').fold(root.to_path_buf(), |path, part| path.join(part)).with_added_extension("md");
    let file = match &old {
        // 命令叫什么看文件放在哪：改名就是挪文件
        Some(old) if renamed && kind == Kind::Command => {
            named(old.file.ancestors().nth(old.name.split(':').count()).unwrap_or(Path::new("")))
        }
        Some(old) => old.file.clone(),
        None if kind == Kind::Skill => home::dir().join("skills").join(name).join("SKILL.md"),
        None => named(&home::dir().join(if kind == Kind::Agent { "agents" } else { "commands" })),
    };
    if old.as_ref().is_none_or(|old| old.file != file) && file.exists() && !old.as_ref().is_some_and(|old| same_file(&old.file, &file)) {
        return Err(format!("{} 已经有了", file.display()));
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|error| format!("建不了 {}：{error}", dir.display()))?;
    }
    if let Some(old) = old.filter(|old| old.file != file) {
        std::fs::rename(&old.file, &file).map_err(|error| format!("改不了名：{error}"))?;
    }
    std::fs::write(&file, whole).map_err(|error| format!("写不了 {}：{error}", file.display()))
}

/// 只改了大小写时，在不分大小写的磁盘上新名字也「有」
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

pub fn remove(params: &Value) -> Result<(), String> {
    let kind = Kind::of(params)?;
    let def = kind.mine(params["name"].as_str().unwrap_or(""))?;
    let trash = home::dir().join("trash");
    std::fs::create_dir_all(&trash).map_err(|error| error.to_string())?;
    let target = trash.join(format!("{}-{}", def.name.replace([':', '/', '\\'], "-"), chrono::Local::now().format("%Y%m%d%H%M%S%3f")));
    if kind == Kind::Skill {
        return std::fs::rename(def.file.parent().unwrap_or(&def.file), &target).map_err(|error| format!("删不了：{error}"));
    }
    let target = target.with_added_extension("md");
    // 项目可能在另一块盘上：挪不过去就抄一份再删
    std::fs::rename(&def.file, &target)
        .or_else(|_| std::fs::copy(&def.file, &target).and_then(|_| std::fs::remove_file(&def.file)))
        .map_err(|error| format!("删不了：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_given_lines_change() {
        let header = "name: a\ndescription: |\n  第一行\n  第二行\ntools:\n- Read\n- Grep\nmodel: opus # 贵";
        assert_eq!(put(header, "description", "一句"), "name: a\ndescription: 一句\ntools:\n- Read\n- Grep\nmodel: opus # 贵");
        assert_eq!(put(header, "tools", ""), "name: a\ndescription: |\n  第一行\n  第二行\nmodel: opus # 贵");
        assert_eq!(put("", "description", "用法: \"x\" 才行"), "description: '用法: \"x\" 才行'");
        for value in ["普通一句", "带: 冒号", "[要] 列表", "- 横线", "it's: 一句"] {
            assert_eq!(field(&put("", "description", value), "description").as_deref(), Some(value));
        }
    }

    #[test]
    fn adds_changes_renames_and_removes() {
        let _home = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-defs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("commands/git")).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        let have = |kind: Kind, name: &str| kind.find(name).is_ok();
        let told = |params: Value| save(&params);

        std::fs::write(root.join("commands/git/发版.md"), "---\nmodel: opus\nallowed-tools: Bash(git:*)\n---\n\n发 $1\n").unwrap();
        told(json!({ "kind": "command", "old": "git:发版", "name": "git:发布", "description": "发一版", "hint": "", "body": "发布 $1" }))
            .unwrap();
        assert!(have(Kind::Command, "git:发布") && !have(Kind::Command, "git:发版"));
        let text = std::fs::read_to_string(root.join("commands/git/发布.md")).unwrap();
        assert_eq!(text, "---\nmodel: opus\nallowed-tools: Bash(git:*)\ndescription: 发一版\n---\n\n发布 $1\n");

        told(
            json!({ "kind": "agent", "name": "reviewer", "description": "改完代码后看一遍", "tools": "Read, Grep", "body": "你只看不改" }),
        )
        .unwrap();
        let got = get(&json!({ "kind": "agent", "name": "reviewer" })).unwrap();
        assert_eq!((&got["tools"], &got["body"], &got["fixed"]), (&json!("Read, Grep"), &json!("你只看不改"), &json!(false)));
        // 大小写不同也算同一个；空的、带斜杠的、缺说明的不收
        for (name, about) in [("Reviewer", "x"), ("", "x"), ("../x", "x"), ("a:b", "x"), ("a b", "x"), ("ok", "")] {
            assert!(told(json!({ "kind": "agent", "name": name, "description": about, "body": "x" })).is_err(), "{name}");
        }
        for name in ["git:", ".x", "a::b", "git:../../x"] {
            assert!(told(json!({ "kind": "command", "name": name, "body": "x" })).is_err(), "{name}");
        }
        told(json!({ "kind": "agent", "old": "reviewer", "name": "Reviewer", "description": "改完代码后看一遍", "tools": "", "body": "你只看不改" })).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("agents/reviewer.md")).unwrap(),
            "---\nname: Reviewer\ndescription: 改完代码后看一遍\n---\n\n你只看不改\n"
        );

        remove(&json!({ "kind": "agent", "name": "Reviewer" })).unwrap();
        assert!(!have(Kind::Agent, "Reviewer") && std::fs::read_dir(root.join("trash")).unwrap().count() == 1);
        assert!(remove(&json!({ "kind": "agent", "name": "Reviewer" })).is_err());

        // 技能：一个文件夹；带的脚本、头里别的留着，删是整个挪走。插件带的不让动
        told(json!({ "kind": "skill", "name": "发版", "description": "要发新版本时", "body": "先跑测试" })).unwrap();
        let file = root.join("skills/发版/SKILL.md");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "---\nname: 发版\ndescription: 要发新版本时\n---\n\n先跑测试\n");
        std::fs::write(root.join("skills/发版/run.sh"), "echo").unwrap();
        std::fs::write(&file, "---\nname: 发版\nallowed-tools: Bash\ndescription: 要发新版本时\n---\n\n先跑测试\n").unwrap();
        told(json!({ "kind": "skill", "old": "发版", "name": "发布", "description": "要发新版本时", "body": "先跑测试再发" })).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "---\nname: 发布\nallowed-tools: Bash\ndescription: 要发新版本时\n---\n\n先跑测试再发\n"
        );
        assert!(told(json!({ "kind": "skill", "name": "x", "body": "没写什么时候用" })).is_err());
        let plugins = root.join("friday/plugins");
        std::fs::create_dir_all(plugins.join("p/skills/带来的")).unwrap();
        std::fs::write(plugins.join("p/skills/带来的/SKILL.md"), "---\nname: 带来的\ndescription: x\n---\n\nx\n").unwrap();
        std::fs::write(plugins.join("plugins.json"), r#"{"plugins":[{"name":"p","enabled":true}]}"#).unwrap();
        assert!(remove(&json!({ "kind": "skill", "name": "p:带来的" })).unwrap_err().contains("插件"));
        remove(&json!({ "kind": "skill", "name": "发布" })).unwrap();
        assert!(!root.join("skills/发版").exists() && have(Kind::Skill, "p:带来的"));
        let kept = std::fs::read_dir(root.join("trash")).unwrap().flatten().find(|entry| entry.path().is_dir()).unwrap();
        assert!(kept.path().join("run.sh").is_file());

        unsafe { std::env::remove_var("EDITH_HOME") };
        let _ = std::fs::remove_dir_all(&root);
    }
}
