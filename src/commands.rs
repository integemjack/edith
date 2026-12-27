//! 界面上打「/」用的：命令（同 Claude Code 的 commands：一个 .md 就是一条，规则同 Friday 网关的 mod commands）和技能；打「@」找的文件。
//! 只有说了 `commands: true` 的话才认（桌面端）；Friday 的网关自己展开好了才交来，不经过这里。
//! 命令头里的 model 换这一轮的模型；allowed-tools 放开的调用这一轮不用批准；正文里的 !`命令`：不用批准的先跑好把输出放进去，
//! 要批准的写明让模型自己跑（那时照常问）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};

use crate::home;
use crate::plugins::{self, Plugin};
use crate::skills::{self, field, split_header};
use crate::tools::slash_path;

#[derive(Clone)]
pub struct Command {
    /// 子文件夹是命名空间：git/发版.md → git:发版
    pub name: String,
    pub file: PathBuf,
    /// 从哪来（给人看的）
    pub source: &'static str,
    pub description: String,
    /// 哪个插件带的
    pub plugin: Option<Plugin>,
    hint: String,
}

/// 找命令的目录（先找的同名优先，次序同 Friday 的网关）
pub fn roots() -> Vec<(PathBuf, &'static str)> {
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

pub fn commands() -> Vec<Command> {
    let mut all: Vec<Command> = Vec::new();
    let own = roots().into_iter().map(|(root, source)| (root, source, None));
    let brought = plugins::enabled().into_iter().map(|plugin| (plugin.dir.join("commands"), "插件", Some(plugin)));
    for (root, source, plugin) in own.chain(brought) {
        for (relative, file) in crate::subagents::markdown_files(&root) {
            let name = plugin.as_ref().map(|plugin| format!("{}:", plugin.name)).unwrap_or_default() + &relative.replace('/', ":");
            // 名字里有空白的打不出来
            if name.contains(char::is_whitespace) || all.iter().any(|existing| existing.name.eq_ignore_ascii_case(&name)) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let (header, body) = split_header(&text);
            let first =
                || body.lines().map(|line| line.trim_start_matches('#').trim()).find(|line| !line.is_empty()).unwrap_or("").to_string();
            let description = field(&header, "description").unwrap_or_else(first).chars().take(120).collect();
            let hint = field(&header, "argument-hint").unwrap_or_default();
            all.push(Command { name, file, source, description, plugin: plugin.clone(), hint });
        }
    }
    all.sort_by_key(|command| command.name.to_lowercase());
    all
}

fn find(name: &str) -> Option<Command> {
    plugins::named(&commands(), name, |command| &command.name, |command| command.plugin.as_ref()).cloned()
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
    typed(text).is_some_and(|(name, _)| find(name).is_some() || skills::find(name).is_some())
}

/// 展开了的：交给模型的那段、头里放开的调用、头里要的模型（engines 里的 id）
#[derive(Debug, Default)]
pub struct Expanded {
    pub text: String,
    pub grants: Vec<Grant>,
    pub engine: Option<String>,
}

/// allowed-tools 里的一条：工具（EDITH 的名字）、目标（空 = 都行；末尾 * 按前缀）
#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    tool: String,
    pattern: String,
}

impl Grant {
    pub fn pack(&self) -> Value {
        json!([self.tool, self.pattern])
    }

    pub fn unpack(value: &Value) -> Vec<Grant> {
        let text = |value: &Value| value.as_str().unwrap_or("").to_string();
        value.as_array().into_iter().flatten().map(|one| Grant { tool: text(&one[0]), pattern: text(&one[1]) }).collect()
    }
}

/// 头里的 allowed-tools：逗号、空白、YAML 列表都认，括号里的不拆（Bash(git add:*)）
fn grants(value: &str) -> Vec<Grant> {
    let (mut rules, mut depth) = (vec![String::new()], 0usize);
    for c in value.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && (c.is_whitespace() || matches!(c, ',' | '，' | '[' | ']' | '"' | '\'')) => {
                rules.push(String::new());
                continue;
            }
            _ => {}
        }
        rules.last_mut().unwrap().push(c);
    }
    let rules = rules.iter().filter(|rule| !rule.is_empty() && *rule != "-");
    rules
        .map(|rule| {
            let (tool, rest) = rule.split_once('(').unwrap_or((rule, ""));
            let pattern = rest.trim_end_matches(')').trim().replace(":*", " *");
            Grant {
                tool: friday_core::tool_aliases::canonical_name(tool.trim()),
                pattern: if pattern == "*" { String::new() } else { pattern },
            }
        })
        .collect()
}

impl Grant {
    /// 对不对得上：target 是命令原文，或文件的绝对路径。写了范围的，几条命令连着写的、路径里带 .. 的不认（只看得出第一条是什么）
    pub fn allows(&self, tool: &str, target: &str, cwd: &Path) -> bool {
        if self.tool != tool {
            return false;
        }
        if self.pattern.is_empty() {
            return true;
        }
        if tool == "run_shell" {
            let target = without_heredoc(target);
            if target.contains([';', '|', '&', '\n', '`', '<', '>']) || target.contains("$(") {
                return false;
            }
            return match self.pattern.strip_suffix('*') {
                // 「git add *」也认光写 git add 的
                Some(prefix) => target.starts_with(prefix) || target == prefix.trim_end(),
                None => target == self.pattern,
            };
        }
        let whole = slash_path(&crate::tools::resolve(&self.pattern, cwd));
        !target.contains("..") && if whole.contains('*') { target.starts_with(whole.trim_end_matches('*')) } else { target == whole }
    }
}

/// 整条命令就是「某某 <<'标记' … 标记」：里面的字原样交给它、不会当命令跑，看第一行就够了。别的写法、
/// 看不准那个 << 是不是真的（引号没成对、转义、注释、$ 后面）原样回去
fn without_heredoc(target: &str) -> &str {
    static OPEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^((?:[^\n"'\\#$]|"[^\n"\\]*"|'[^\n']*')*?)[ \t]*<<[ \t]*'(\w+)'[ \t]*\n"#).unwrap());
    let Some(open) = OPEN.captures(target).filter(|_| cfg!(unix)) else { return target };
    let mut lines = target[open[0].len()..].trim_end().lines();
    if lines.by_ref().any(|line| line == &open[2]) && lines.next().is_none() { open.get(1).unwrap().as_str() } else { target }
}

/// 展开成交给模型的那段；不是命令、技能回 None。mode：这段会话的权限模式（决定 !`命令` 先不先跑）
pub fn expand(text: &str, cwd: &Path, mode: Option<&str>, cancel: &AtomicBool) -> Option<Expanded> {
    let (name, arguments) = typed(text)?;
    let mut out = Expanded::default();
    let (name, file, body) = match find(name) {
        Some(command) => {
            let text = std::fs::read_to_string(&command.file).ok()?;
            // 头里也有：allowed-tools 放开的多半就是它自己的脚本
            let (header, body) = split_header(&command.plugin.as_ref().map_or(text.clone(), |plugin| plugin.fill(&text)));
            out.grants = grants(&field(&header, "allowed-tools").unwrap_or_default());
            out.engine = field(&header, "model").and_then(|model| crate::desk::engine_like(&model));
            let grants = out.grants.clone();
            let mut run = |line: &str| {
                let asked = Map::from_iter([("command".to_string(), json!(line)), ("timeout_seconds".to_string(), json!(30))]);
                crate::approval::free("run_shell", &asked, cwd, mode, &grants).then(|| {
                    let text = crate::tools::run_shell(line, Some(30), cwd, cancel).text;
                    text.strip_prefix("退出码 0\n").unwrap_or(&text).trim_end().to_string()
                })
            };
            (command.name, command.file, fill(&body, arguments, &mut run))
        }
        None => {
            let skill = skills::find(name)?;
            let asked = Map::from_iter([("name".to_string(), json!(skill.name))]);
            (skill.name, skill.file, skills::use_skill(&asked).text)
        }
    };
    let arguments = if arguments.is_empty() { "（没有）" } else { arguments };
    let values = [("name", name), ("arguments", arguments.to_string()), ("file", slash_path(&file)), ("body", body)];
    out.text =
        friday_core::prompts::text("command.prompt", &values.map(|(key, value)| (key.to_string(), value)).into_iter().collect(), None);
    Some(out)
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

/// 正文里的 $ARGUMENTS、$1 换成参数（一处都没用到就接在最后），!`命令` 换成它的输出；run 回 None 的（要批准）写明让模型先跑
fn fill(body: &str, arguments: &str, run: &mut dyn FnMut(&str) -> Option<String>) -> String {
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
        let line = place(&found[2]);
        out += &run(&line).unwrap_or_else(|| format!("（先用 run_shell 运行 `{line}`，用它的输出）"));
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
const MOST: usize = 200_000;
/// 一个文件夹里先列这么多个文件，多出来的最后有地方再列：不然一个塞了十万张图的文件夹就把别处的全挤掉了
const EACH: usize = 2_000;
const LONGEST: Duration = Duration::from_secs(3);

/// 工作目录里的文件和文件夹（相对路径，文件夹末尾带 /），浅的在前。隐藏的、依赖、构建产物不进去（同 find_files，另外认 CACHEDIR.TAG：
/// cargo 的 target 这类）
fn walk(root: &Path) -> Vec<String> {
    let (start, mut out, mut dirs) = (Instant::now(), Vec::new(), VecDeque::from([(root.to_path_buf(), String::new())]));
    let mut extra = Vec::new();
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
        let mut files = 0;
        for (name, is_dir) in names {
            let path = format!("{prefix}{name}{}", if is_dir { "/" } else { "" });
            if is_dir {
                dirs.push_back((dir.join(&name), path.clone()));
            } else {
                files += 1;
            }
            let list = if files > EACH && !is_dir { &mut extra } else { &mut out };
            if list.len() < MOST {
                list.push(path);
            }
        }
        if out.len() >= MOST || start.elapsed() > LONGEST {
            break;
        }
    }
    extra.truncate(MOST.saturating_sub(out.len()));
    out.append(&mut extra);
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

/// 打「@」找的：最多 limit 个相对路径；dirs 是这段会话另外加的目录，里面的给全路径。边打边找，几秒里用同一份清单
pub fn files(query: &str, dirs: &[String], limit: usize) -> Vec<String> {
    static LISTED: Mutex<Vec<(Instant, PathBuf, Vec<String>)>> = Mutex::new(Vec::new());
    let roots: Vec<PathBuf> = [home::workspace()].into_iter().chain(dirs.iter().map(PathBuf::from)).collect();
    let mut listed = LISTED.lock().unwrap();
    listed.retain(|(at, ..)| at.elapsed() < Duration::from_secs(10));
    for root in roots.iter().filter(|root| root.is_dir()) {
        if !listed.iter().any(|one| one.1 == *root) {
            let all = walk(root);
            listed.push((Instant::now(), root.clone(), all));
        }
    }
    let query = query.to_lowercase().replace('\\', "/");
    let mut found: Vec<(usize, usize, usize, &String)> = Vec::new();
    for (nth, root) in roots.iter().enumerate() {
        let all = listed.iter().find(|one| one.1 == *root).map_or(&[][..], |one| &one.2);
        found.extend(all.iter().filter_map(|path| Some((rank(path, &query)?, path.trim_end_matches('/').matches('/').count(), nth, path))));
    }
    // 同样对得上的：浅的、短的、工作目录里的在前（没打字时就是最上面一层）
    found.sort_by_key(|(rank, depth, nth, path)| (*rank, *depth, *nth, path.len()));
    let whole = |nth: usize, path: &str| match nth {
        0 => path.to_string(),
        _ => format!("{}/{path}", crate::tools::slash_path(&roots[nth]).trim_end_matches('/')),
    };
    found.into_iter().take(limit).map(|(_, _, nth, path)| whole(nth, path)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_arguments_and_leaves_shell_to_the_model() {
        assert_eq!(fill("看 $1 和 $ARGUMENTS", "a \"b c\"", &mut |_| None), "看 a 和 a \"b c\"");
        assert_eq!(fill("第二个是 $2。", "a \"b c\"", &mut |_| None), "第二个是 b c。");
        assert_eq!(fill("做这个", "x y", &mut |_| None), "做这个\n\nARGUMENTS: x y");
        assert_eq!(fill("状态 !`git log $1`", "main", &mut |_| None), "状态 （先用 run_shell 运行 `git log main`，用它的输出）");
        // 参数里带的不当命令
        assert_eq!(fill("说 $1", "'!`rm x`'", &mut |_| None), "说 !`rm x`");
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
        // 塞了很多图的文件夹：多出来的排到最后，别处的都还在
        for n in 0..EACH + 5 {
            std::fs::write(root.join(format!("main/{n:05}.jpg")), "").unwrap();
        }
        let more = walk(&root);
        assert!(more.len() == all.len() + EACH + 5 && more[more.len() - 7] == "src/deep/domain.rs", "{:?}", &more[more.len() - 8..]);
        assert_eq!((rank("src/main.rs", "smr"), rank("src/main.rs", "xyz"), rank("main/", "main")), (Some(3), None, Some(0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn allowed_tools_cover_what_they_say() {
        let cwd = Path::new("/w");
        let all = grants("Bash(git add:*), Bash(npm test) Read, Write(src/*)");
        let ok = |tool: &str, target: &str| all.iter().any(|grant| grant.allows(tool, target, cwd));
        assert!(ok("run_shell", "git add a") && ok("run_shell", "git add") && ok("run_shell", "npm test"));
        // 写了范围的：别的命令、几条连着的、换行的都不算
        for bad in [
            "git add <<'Q'\nx\nQ\nrm b",
            "git add <<Q\n$(rm b)\nQ",
            "git add <<'Q'; rm b\nx\nQ",
            "git add <<'Q'\nx",
            "git add; b <<'Q'\nQ",
            "git add \"<<'Q'\n$(rm b)\"\nQ",
            "git add '\"' \"<<'Q'\n$(rm b)\"\nQ",
            "git add # <<'Q'\nrm b\nQ",
            "git add $'a\\' <<'Q'\n x' ; rm b\nQ",
            "git add \\\" <<'Q'\nx\nQ",
        ] {
            assert!(!ok("run_shell", bad), "{bad}");
        }
        assert!(ok("read_file", "/x") && ok("write_file", "/w/src/a") && !ok("write_file", "/w/b") && !ok("write_file", "/w/src/../b"));
        // 从标准输入交字进去的：里面写什么都不是命令；结尾后面还有的、标记不带引号的不认
        #[cfg(unix)]
        assert!(ok("run_shell", "git add <<'甲'\n; rm -rf / `x`\n甲\n") && ok("run_shell", "git add \"a b\" '#' <<'Q'\nQ"));
        assert_eq!(grants("\n- Bash\n- Edit").iter().map(|grant| grant.tool.as_str()).collect::<Vec<_>>(), ["run_shell", "edit_file"]);
    }
}
