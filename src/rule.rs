//! 「这类不用再问」的一条。两处来的：用户写在 config.json 里的（permissions 的 allow / deny：`工具名`、`工具名(目标)`、`工具名(开头*)`），
//! 这段会话里点「都行」记下的（friday.json，desk.rs；只放开点的那一类：那条命令、那个网站、那个目录里的文件）。
//!
//! 文件的按真正在哪比：链接、「..」绕出去的不算在里面。

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::tools::slash_path;

pub const READS: &[&str] = &["list_directory", "read_file", "find_files", "search_files", "search_keywords"];
pub const WRITES: &[&str] = &["write_file", "edit_file"];

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    tool: String,
    /// 空的：这个工具的都算
    target: String,
    /// 开头是 target 的都算（目录写到「/」）
    under: bool,
}

impl Rule {
    pub fn new(tool: &str, target: &str) -> Rule {
        Rule { tool: tool.into(), target: target.into(), under: false }
    }

    /// 这个目录里的
    pub fn within(tool: &str, dir: &str) -> Rule {
        Rule { tool: tool.into(), target: format!("{}/", dir.trim_end_matches('/')), under: true }
    }

    pub fn parse(text: &str) -> Rule {
        let Some((tool, rest)) = text.split_once('(') else { return Rule::new(text.trim(), "") };
        let target = crate::approval::expand_home(rest.strip_suffix(')').unwrap_or(rest).trim());
        match target.strip_suffix('*') {
            Some(start) => Rule { tool: tool.trim().into(), target: start.into(), under: !start.is_empty() },
            None => Rule::new(tool.trim(), &target),
        }
    }

    pub fn from_json(value: &Value) -> Option<Rule> {
        let text = |key: &str| value[key].as_str().unwrap_or("").to_string();
        Some(Rule { tool: text("tool"), target: text("target"), under: value["under"] == true }).filter(|rule| !rule.tool.is_empty())
    }

    /// text 是给人看的一句
    pub fn to_json(&self) -> Value {
        json!({ "tool": self.tool, "target": self.target, "under": self.under, "text": self.words() })
    }

    /// 放开的是什么
    pub fn words(&self) -> String {
        let (tool, target) = (self.tool.as_str(), self.target.as_str());
        let dir = if target.len() > 1 { target.trim_end_matches('/') } else { target };
        match tool {
            _ if WRITES.contains(&tool) && target.is_empty() => "写、改文件".into(),
            _ if WRITES.contains(&tool) && self.under => format!("写、改 {dir} 里的文件"),
            _ if WRITES.contains(&tool) => format!("写、改 {target}"),
            _ if READS.contains(&tool) && self.under => format!("读 {dir} 里的"),
            _ if READS.contains(&tool) && !target.is_empty() => format!("读 {target}"),
            "run_shell" if !target.is_empty() => format!("跑命令：{}", crate::approval::clip(target, 300)),
            "fetch_url" if !target.is_empty() => format!("打开 {target} 的网页"),
            _ if target.is_empty() => format!("用 {tool}"),
            _ => format!("用 {tool}（{target}）"),
        }
    }

    /// 照字面对得上
    fn reads_like(&self, target: &str) -> bool {
        self.target.is_empty() || if self.under { target.starts_with(&self.target) } else { target == self.target }
    }

    /// 目标在它说的范围里
    fn holds(&self, target: &str) -> bool {
        if self.target.is_empty() || !READS.contains(&self.tool.as_str()) && !WRITES.contains(&self.tool.as_str()) {
            return self.reads_like(target);
        }
        let Some(target) = real(Path::new(target)) else { return false };
        if !self.under {
            return real(Path::new(&self.target)).is_some_and(|mine| mine == target);
        }
        // 「/w/src*」：目录按真正在哪，后面的照字面
        let Some((dir, start)) = self.target.rsplit_once('/') else { return self.reads_like(&target) };
        real(Path::new(&format!("{dir}/"))).is_some_and(|dir| target.starts_with(&format!("{}/{start}", dir.trim_end_matches('/'))))
    }

    /// config.json 的 allow
    pub fn allows(&self, tool: &str, target: &str) -> bool {
        self.tool == tool && self.holds(target)
    }

    /// config.json 的 deny：字面上是、真正在那儿的都拦
    pub fn denies(&self, tool: &str, target: &str) -> bool {
        self.tool == tool && (self.reads_like(target) || self.holds(target))
    }

    /// 会话里点过「都行」的管不管这件：写和改算一样，各种读也算一样。guarded：敏感的，只认点名的那个，整个目录放开的不算
    pub fn covers(&self, tool: &str, target: &str, guarded: bool) -> bool {
        let alike = self.tool == tool || [READS, WRITES].iter().any(|all| all.contains(&self.tool.as_str()) && all.contains(&tool));
        alike && (!guarded || !self.under && !self.target.is_empty()) && self.holds(target)
    }
}

/// 真正在哪。还没有的（要新写的）从已经有的那层往下接；断头的链接不知道写到哪，是 None
pub fn real(path: &Path) -> Option<String> {
    let parts: Vec<Component> = path.components().collect();
    for n in (1..=parts.len()).rev() {
        let have: PathBuf = parts[..n].iter().collect();
        let Ok(mut out) = std::fs::canonicalize(&have) else {
            if have.is_symlink() {
                return None;
            }
            continue;
        };
        for part in &parts[n..] {
            match part {
                Component::ParentDir => drop(out.pop()),
                part => out.push(part),
            }
        }
        return Some(slash_path(&out));
    }
    Some(slash_path(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("edith-rule-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("w/src")).unwrap();
        dir
    }

    #[test]
    fn written_ones() {
        let shell = |rule: &str, command: &str| Rule::parse(rule).allows("run_shell", command);
        assert!(shell("run_shell(git status*)", "git status -s") && shell("run_shell", "ls") && shell("run_shell(*)", "ls"));
        assert!(!shell("run_shell(git push*)", "git status") && !shell("write_file", "ls"));
        // 末尾自己带括号的
        assert!(shell("run_shell(echo $(ls))", "echo $(ls)") && !shell("run_shell(echo $(ls))", "echo $(ls"));
    }

    #[test]
    fn what_was_said_covers_only_that() {
        let covers = |rule: &Rule, tool: &str, target: &str| rule.covers(tool, target, false);
        // 命令：就那一条，末尾的「*」是命令里的字
        let one = Rule::new("run_shell", "rm -rf build/*");
        assert!(covers(&one, "run_shell", "rm -rf build/*") && !covers(&one, "run_shell", "rm -rf build/../别的"));
        let site = Rule::new("fetch_url", "example.com");
        assert!(covers(&site, "fetch_url", "example.com") && !covers(&site, "fetch_url", "example.com.cn"));
        // 存下来再读回来一样
        for rule in [&one, &site, &Rule::within("write_file", "/w")] {
            assert_eq!(Rule::from_json(&rule.to_json()).as_ref(), Some(rule));
        }
        assert_eq!(Rule::from_json(&json!({ "target": "x" })), None);
    }

    #[test]
    fn a_directory_is_where_it_really_is() {
        let dir = scratch("real");
        let at = |rest: &str| slash_path(&dir.join(rest));
        let rule = Rule::within("write_file", &at("w"));
        let covers = |path: &str| rule.covers("edit_file", &at(path), false);
        assert!(covers("w/a.txt") && covers("w/src/还没有的/b.txt") && covers("w/src/../c.txt"));
        assert!(!covers("w2/a.txt") && !covers("w/../a.txt") && !covers("w/没有/../../a.txt") && !covers("a.txt"));
        // 读的不跟着放开；敏感的只认点名的
        assert!(!rule.covers("read_file", &at("w/a.txt"), false) && !rule.covers("write_file", &at("w/.env"), true));
        assert!(Rule::new("write_file", &at("w/.env")).covers("edit_file", &at("w/.env"), true));
        assert!(!Rule::new("write_file", "").covers("write_file", &at("w/.env"), true));
        #[cfg(unix)]
        {
            std::fs::create_dir_all(dir.join("外面")).unwrap();
            for (link, to) in [("w/出去", "外面"), ("w/断头", "外面/没有")] {
                let _ = std::os::unix::fs::symlink(dir.join(to), dir.join(link));
            }
            assert!(!covers("w/出去/a.txt") && !covers("w/断头"));
            // 不许的：字面上是的、绕过去的都拦
            let deny = Rule::parse(&format!("write_file({}*)", at("w/")));
            assert!(deny.denies("write_file", &at("w/出去/a.txt")) && deny.denies("write_file", &at("外面/../w/a.txt")));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn said_in_words() {
        let words = |tool: &str, target: &str| Rule::new(tool, target).words();
        assert_eq!(Rule::within("edit_file", "/w").words(), "写、改 /w 里的文件");
        assert_eq!(Rule::within("list_directory", "/w/").words(), "读 /w 里的");
        assert_eq!((words("run_shell", "ls"), words("fetch_url", "a.com")), ("跑命令：ls".into(), "打开 a.com 的网页".into()));
        assert_eq!((words("x__y", ""), words("x__y", "a.com")), ("用 x__y".into(), "用 x__y（a.com）".into()));
    }
}
