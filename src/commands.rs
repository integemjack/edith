//! 界面上打「/」用的：命令（同 Claude Code 的 commands：一个 .md 就是一条，规则同 Friday 网关的 mod commands）和技能；打「@」找的文件。
//! 只有说了 `commands: true` 的话才认（桌面端）；Friday 的网关自己展开好了才交来，不经过这里。
//! 命令头里的 allowed-tools、model 不认（照会话的权限模式和模型来），正文里的 !`命令` 不替它跑，写明让模型先跑。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};

use crate::home;
use crate::skills::{self, field, split_header};
use crate::tools::slash_path;

struct Command {
    /// 子文件夹是命名空间：git/发版.md → git:发版
    name: String,
    file: PathBuf,
    /// 从哪来（给人看的）
    source: &'static str,
    description: String,
    hint: String,
}

/// 找命令的目录（先找的同名优先，次序同 Friday 的网关）
fn roots() -> Vec<(PathBuf, &'static str)> {
    let mut roots = Vec::new();
    if crate::trust::allowed() {
        for name in [".edith", ".friday", ".claude"] {
            roots.push((home::workspace().join(name).join("commands"), "项目"));
        }
    }
    roots.push((skills::claude_dir().join("commands"), "Claude Code"));
    roots.push((home::dir().join("commands"), "我的"));
    roots.push((home::dir().join("friday").join("commands"), "我的"));
    if let Some(dir) = skills::friday_data_dir() {
        roots.push((dir.join("Commands"), "我的"));
    }
    roots
}

fn commands() -> Vec<Command> {
    let mut all: Vec<Command> = Vec::new();
    for (root, source) in roots() {
        for (relative, file) in crate::subagents::markdown_files(&root) {
            let name = relative.replace('/', ":");
            // 名字里有空白的打不出来
            if name.contains(char::is_whitespace) || all.iter().any(|existing| existing.name.eq_ignore_ascii_case(&name)) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let (header, body) = split_header(&text);
            let first =
                || body.lines().map(|line| line.trim_start_matches('#').trim()).find(|line| !line.is_empty()).unwrap_or("").to_string();
            let description = field(&header, "description").unwrap_or_else(first).chars().take(120).collect();
            all.push(Command { name, file, source, description, hint: field(&header, "argument-hint").unwrap_or_default() });
        }
    }
    all.sort_by_key(|command| command.name.to_lowercase());
    all
}

/// 能打的：命令在前，技能在后（同名的算命令；名字里有空白的技能打不出来，不列）
pub fn list() -> Value {
    let commands = commands();
    let mut all: Vec<Value> = commands
        .iter()
        .map(|c| json!({ "name": c.name, "description": c.description, "hint": c.hint, "source": c.source, "kind": "command" }))
        .collect();
    let skills = skills::list();
    let skills = skills
        .iter()
        .filter(|s| !s.name.contains(char::is_whitespace) && !commands.iter().any(|c| c.name.eq_ignore_ascii_case(&s.name)))
        .map(|s| json!({ "name": s.name, "description": s.description, "hint": "", "source": s.source, "kind": "skill" }));
    all.extend(skills);
    Value::Array(all)
}

/// 「/名字 参数」拆开；路径（/Users/…）不是
fn typed(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    (!name.is_empty() && !name.contains(['/', '\\'])).then(|| (name, arguments.trim()))
}

/// 是不是有的命令、技能
pub fn known(text: &str) -> bool {
    typed(text).is_some_and(|(name, _)| {
        commands().iter().any(|c| c.name.eq_ignore_ascii_case(name)) || skills::list().iter().any(|s| s.name.eq_ignore_ascii_case(name))
    })
}

/// 展开成交给模型的那段；不是命令、技能回 None
pub fn expand(text: &str) -> Option<String> {
    let (name, arguments) = typed(text)?;
    let (name, file, body) = match commands().into_iter().find(|command| command.name.eq_ignore_ascii_case(name)) {
        Some(command) => {
            let (_, body) = split_header(&std::fs::read_to_string(&command.file).ok()?);
            (command.name, command.file, fill(&body, arguments))
        }
        None => {
            let skill = skills::list().into_iter().find(|skill| skill.name.eq_ignore_ascii_case(name))?;
            let asked = Map::from_iter([("name".to_string(), json!(skill.name))]);
            (skill.name, skill.file, skills::use_skill(&asked).text)
        }
    };
    let arguments = if arguments.is_empty() { "（没有）" } else { arguments };
    let values = [("name", name), ("arguments", arguments.to_string()), ("file", slash_path(&file)), ("body", body)];
    Some(friday_core::prompts::text("command.prompt", &values.map(|(key, value)| (key.to_string(), value)).into_iter().collect(), None))
}

/// 按空白拆参数，认单双引号
pub fn split_arguments(arguments: &str) -> Vec<String> {
    let (mut parts, mut current, mut quote) = (Vec::new(), None::<String>, None::<char>);
    for c in arguments.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                current.get_or_insert_default();
            }
            None if c.is_whitespace() => parts.extend(current.take()),
            _ => current.get_or_insert_default().push(c),
        }
    }
    parts.extend(current);
    parts
}

/// 正文里的 $ARGUMENTS、$1 换成参数（一处都没用到就接在最后），!`命令` 换成让模型先跑
fn fill(body: &str, arguments: &str) -> String {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$ARGUMENTS|\$([1-9][0-9]?)|!`([^`\n]+)`").unwrap());
    let positional = split_arguments(arguments);
    let argument = |index: &str| positional.get(index.parse::<usize>().unwrap_or(1) - 1).cloned().unwrap_or_default();
    let used = std::cell::Cell::new(false);
    let place = |text: &str| {
        MARKS
            .replace_all(text, |found: &Captures| match (found.get(1), found.get(2)) {
                (_, Some(command)) => format!("!`{}`", command.as_str()),
                (index, _) => {
                    used.set(true);
                    index.map_or(arguments.to_string(), |index| argument(index.as_str()))
                }
            })
            .into_owned()
    };
    // !`…` 里也能用参数：里外分开换，参数里带的反引号不会变成命令
    let mut out = String::new();
    let mut last = 0;
    for found in MARKS.captures_iter(body).filter(|found| found.get(2).is_some()) {
        let whole = found.get(0).unwrap();
        out += &place(&body[last..whole.start()]);
        out += &format!("（先用 run_shell 运行 `{}`，用它的输出）", place(&found[2]));
        last = whole.end();
    }
    out += &place(&body[last..]);
    if !used.get() && !arguments.is_empty() {
        out = format!("{}\n\nARGUMENTS: {arguments}", out.trim());
    }
    out.trim().to_string()
}

// MARK: - 找文件

/// 一次最多看多少个、多久
const MOST: usize = 50_000;
const LONGEST: Duration = Duration::from_secs(3);

/// 工作目录里的文件和文件夹（相对路径，文件夹末尾带 /），浅的在前。隐藏的、依赖、构建产物不进去（同 find_files，另外认 CACHEDIR.TAG：
/// cargo 的 target 这类）
fn walk(root: &Path) -> Vec<String> {
    let (start, mut out, mut dirs) = (Instant::now(), Vec::new(), VecDeque::from([(root.to_path_buf(), String::new())]));
    while let Some((dir, prefix)) = dirs.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        if dir != root && dir.join("CACHEDIR.TAG").is_file() {
            continue;
        }
        let mut names: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.file_type().ok()?.is_dir())))
            .filter(|(name, is_dir)| !name.starts_with('.') && !(*is_dir && friday_core::file_search::skips_directory(name)))
            .collect();
        names.sort();
        for (name, is_dir) in names {
            let path = format!("{prefix}{name}{}", if is_dir { "/" } else { "" });
            if is_dir {
                dirs.push_back((dir.join(&name), path.clone()));
            }
            out.push(path);
        }
        if out.len() >= MOST || start.elapsed() > LONGEST {
            break;
        }
    }
    out
}

/// 对得上多少（越小越靠前）：名字开头 → 名字里有 → 路径里有 → 字按顺序都在
fn rank(path: &str, query: &str) -> Option<usize> {
    let lower = path.to_lowercase();
    let whole = lower.trim_end_matches('/');
    let name = whole.rsplit('/').next().unwrap_or(whole);
    if name.starts_with(query) {
        return Some(0);
    }
    if name.contains(query) {
        return Some(1);
    }
    if lower.contains(query) {
        return Some(2);
    }
    let mut rest = lower.chars();
    query.chars().all(|c| rest.any(|other| other == c)).then_some(3)
}

/// 打「@」找的：最多 limit 个相对路径。边打边找，几秒里用同一份清单
pub fn files(query: &str, limit: usize) -> Vec<String> {
    static LISTED: Mutex<Option<(Instant, PathBuf, Vec<String>)>> = Mutex::new(None);
    let root = home::workspace();
    let mut listed = LISTED.lock().unwrap();
    if listed.as_ref().is_none_or(|(at, of, _)| at.elapsed() > Duration::from_secs(10) || *of != root) {
        let all = walk(&root);
        *listed = Some((Instant::now(), root, all));
    }
    let query = query.to_lowercase().replace('\\', "/");
    let mut found: Vec<(usize, usize, &String)> = listed
        .as_ref()
        .unwrap()
        .2
        .iter()
        .filter_map(|path| Some((rank(path, &query)?, path.trim_end_matches('/').matches('/').count(), path)))
        .collect();
    // 同样对得上的：浅的、短的在前（没打字时就是最上面一层）
    found.sort_by_key(|(rank, depth, path)| (*rank, *depth, path.len()));
    found.into_iter().take(limit).map(|hit| hit.2.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_arguments_and_leaves_shell_to_the_model() {
        assert_eq!(fill("看 $1 和 $ARGUMENTS", "a \"b c\""), "看 a 和 a \"b c\"");
        assert_eq!(fill("第二个是 $2。", "a \"b c\""), "第二个是 b c。");
        assert_eq!(fill("做这个", "x y"), "做这个\n\nARGUMENTS: x y");
        assert_eq!(fill("状态 !`git log $1`", "main"), "状态 （先用 run_shell 运行 `git log main`，用它的输出）");
        // 参数里带的不当命令
        assert_eq!(fill("说 $1", "'!`rm x`'"), "说 !`rm x`");
        assert_eq!((typed("/发版 1.2"), typed("/Users/a b"), typed("你好"), typed("/")), (Some(("发版", "1.2")), None, None, None));
    }

    #[test]
    fn finds_files_by_name_first() {
        let root = std::env::temp_dir().join(format!("edith-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for path in ["src/main.rs", "src/deep/domain.rs", "main/readme.md", "target/x.rs", "node_modules/main.js", ".git/main"] {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), "").unwrap();
        }
        std::fs::write(root.join("target/CACHEDIR.TAG"), "").unwrap();
        let all = walk(&root);
        assert_eq!(all, ["main/", "src/", "target/", "main/readme.md", "src/deep/", "src/main.rs", "src/deep/domain.rs"]);
        let rank = |path: &str, query: &str| super::rank(path, query);
        assert_eq!(
            (rank("src/main.rs", "main"), rank("src/deep/domain.rs", "main"), rank("main/readme.md", "main")),
            (Some(0), Some(1), Some(2))
        );
        assert_eq!((rank("src/main.rs", "smr"), rank("src/main.rs", "xyz"), rank("main/", "main")), (Some(3), None, Some(0)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
