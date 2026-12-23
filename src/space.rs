//! EDITH 的数据目录里各样东西占多少地方，没用的可以清掉（桌面客户端 设置 › 通用 › 存储；`space.list`、`space.clear`）。
//! 能清的只有三样，都是删了不影响现有对话的：
//! - 传上来的图和附件（uploads/）：7 天前传的、哪段对话和设置里都没提到的；
//! - 日志：7 天没再写的；
//! - 删掉的技能、子智能体，带会话时换掉的旧文件（trash/）：全部。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::home;

const OLD: Duration = Duration::from_secs(7 * 24 * 3600);

/// 下面的文件：路径、多大、什么时候改的；看不了的地方（没权限、链接断了）另给出来。
/// 链接自己算一项，不跟过去；只有 root 下一层的（整个 projects 挪到别的盘、留个链接）和会话里的才跟
type Files = (Vec<(PathBuf, u64, SystemTime)>, Vec<PathBuf>);

fn files(root: &Path) -> Files {
    let (mut out, mut blind, mut dirs) = (Vec::new(), Vec::new(), vec![root.to_path_buf()]);
    let (mut seen, whole) = (HashSet::new(), std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            blind.push(dir);
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(mut metadata) = entry.metadata() else { continue };
            if metadata.is_symlink() && (dir == root || kind(path.strip_prefix(root).unwrap_or(&path)) == "talks") {
                match (std::fs::metadata(&path), std::fs::canonicalize(&path)) {
                    // 绕回来的、指到同一处的只看一遍
                    (Ok(real), Ok(at)) if real.is_dir() && !whole.starts_with(&at) && seen.insert(at.clone()) => metadata = real,
                    (Ok(_), _) => {}
                    (Err(_), _) => blind.push(path.clone()),
                }
            }
            match metadata.is_dir() {
                true => dirs.push(path),
                false => out.push((path, metadata.len(), metadata.modified().unwrap_or(SystemTime::now()))),
            }
        }
    }
    (out, blind)
}

fn old(at: SystemTime) -> bool {
    at.elapsed().is_ok_and(|passed| passed > OLD)
}

/// 一个文件算哪一样
fn kind(relative: &Path) -> &'static str {
    let mut parts = relative.iter().map(|part| part.to_string_lossy());
    let (first, second, third) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    match (&*first, &*second, &*third) {
        ("projects", _, "logs") | ("logs", ..) | ("friday", "serve.log", _) => "logs",
        ("projects", ..) => "talks",
        ("uploads", ..) => "uploads",
        ("trash", ..) => "trash",
        ("tools", ..) | ("friday", "powers" | "models" | "cache", _) => "powers",
        _ => "rest",
    }
}

/// 文字里提到的 uploads/<编号>（Windows 的路径在 JSON 里是两个反斜杠）
fn mentioned(text: &[u8], out: &mut HashSet<String>) {
    const WORD: &[u8] = b"uploads";
    let mut at = 0;
    while let Some(found) = text[at..].windows(WORD.len()).position(|window| window == WORD) {
        at += found + WORD.len();
        let after = &text[at..];
        let slashes = after.iter().take_while(|byte| matches!(byte, b'/' | b'\\')).count();
        let name: Vec<u8> = after[slashes..].iter().take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-').copied().collect();
        if slashes > 0 && !name.is_empty() {
            out.insert(String::from_utf8_lossy(&name).into_owned());
        }
    }
}

/// 能清的：（哪一样，删哪个文件或目录，多大）
type Spare = Vec<(&'static str, PathBuf, u64)>;

fn look(root: &Path) -> Result<(Vec<(&'static str, u64)>, Spare), String> {
    let (all, blind) = files(root);
    let mut sizes: Vec<(&'static str, u64)> = ["talks", "uploads", "logs", "trash", "powers", "rest"].map(|kind| (kind, 0)).into();
    let mut spare: Spare = Vec::new();
    // 传上来的按目录算：最后一次改是什么时候、一共多大
    let mut uploads: std::collections::BTreeMap<PathBuf, (bool, u64)> = Default::default();
    for (path, size, at) in &all {
        let relative = path.strip_prefix(root).unwrap_or(path);
        let kind = kind(relative);
        sizes.iter_mut().find(|item| item.0 == kind).unwrap().1 += size;
        match kind {
            "logs" if old(*at) => spare.push((kind, path.clone(), *size)),
            "trash" => spare.push((kind, path.clone(), *size)),
            // uploads 自己是个断了的链接：不是一份附件
            "uploads" if relative.iter().count() > 1 => {
                let upload = uploads.entry(root.join(relative.iter().take(2).collect::<PathBuf>())).or_insert((true, 0));
                *upload = (upload.0 && old(*at), upload.1 + size);
            }
            _ => {}
        }
    }
    uploads.retain(|_, (old, _)| *old);
    if !uploads.is_empty() {
        // 会话放在别处、现在看不到（盘没接上）：哪些附件用着说不准，一个都不清
        let hidden = |path: &&PathBuf| matches!(path.strip_prefix(root).unwrap_or(path).iter().next(), Some(top) if top == "projects" || top == "friday");
        if let Some(path) = blind.iter().find(hidden) {
            return Err(format!("看不了 {}（盘没接上？），说不准哪些附件还用着", path.display()));
        }
        let mut used = HashSet::new();
        for (path, ..) in all.iter().filter(|(path, ..)| matches!(kind(path.strip_prefix(root).unwrap_or(path)), "talks" | "rest")) {
            // 套接字不看；刚删掉的不算。别的有一个读不了就说不准：一个都不清
            if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            let text = std::fs::read(path).map_err(|error| format!("读不了 {}：{error}", path.display()))?;
            mentioned(&text, &mut used);
        }
        let free = uploads.into_iter().filter(|(path, _)| path.file_name().is_some_and(|name| !used.contains(&*name.to_string_lossy())));
        spare.extend(free.map(|(path, (_, size))| ("uploads", path, size)));
    }
    Ok((sizes, spare))
}

/// `{path, free?, items: [{id, bytes, spare}]}`：spare 是能清掉多少
pub fn list() -> Result<Value, String> {
    let root = home::dir();
    let (sizes, spare) = look(&root)?;
    let of = |kind: &str| spare.iter().filter(|item| item.0 == kind).map(|item| item.2).sum::<u64>();
    let items: Vec<Value> = sizes.iter().map(|(kind, bytes)| json!({ "id": kind, "bytes": bytes, "spare": of(kind) })).collect();
    Ok(json!({ "path": root, "free": free(&root), "items": items }))
}

/// 清掉一样里没用的 → `{freed}`
pub fn clear(id: &str) -> Result<Value, String> {
    if !matches!(id, "uploads" | "logs" | "trash") {
        return Err(format!("{id} 不能在这里清"));
    }
    let root = home::dir();
    let mut freed = 0;
    for (_, path, size) in look(&root)?.1.into_iter().filter(|item| item.0 == id) {
        let gone = if path.is_dir() && !path.is_symlink() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        if gone.is_ok() {
            freed += size;
        }
    }
    if id == "trash" {
        // 里面的技能是一个个目录：文件删了，把空壳也删掉
        for entry in std::fs::read_dir(root.join("trash")).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && files(&entry.path()).0.is_empty() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(json!({ "freed": freed }))
}

/// 那个盘还剩多少（Windows 上不报）
fn free(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        #[allow(clippy::unnecessary_cast)]
        (unsafe { libc::statvfs(path.as_ptr(), &mut stat) } == 0).then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_clears_what_nothing_uses() {
        let _home = home::own_home();
        let root = std::env::temp_dir().join(format!("edith-space-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        let long_ago = SystemTime::now() - OLD - Duration::from_secs(60);
        let put = |path: &str, text: &str, aged: bool| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            if aged {
                std::fs::File::options().write(true).open(&path).unwrap().set_modified(long_ago).unwrap();
            }
        };
        put("projects/p-1/sessions/a.jsonl", r#"{"text":"看 /h/uploads/used-1/图.png"}"#, true);
        put("projects/p-1/sessions/b.jsonl", r#"{"text":"C:\\h\\uploads\\used-2\\图.png"}"#, true);
        put("friday/loops.json", r#"{"prompt":"/h/uploads/used-3/x"}"#, true);
        for name in ["used-1", "used-2", "used-3", "gone"] {
            put(&format!("uploads/{name}/图.png"), "12345", true);
        }
        put("uploads/fresh/图.png", "12345", false);
        put("logs/brain-1.log", "old", true);
        put("logs/brain-2.log", "new", false);
        put("projects/p-1/logs/x.log", "old", true);
        put("trash/技能-1/SKILL.md", "技能", false);
        put("trash/a-1.md", "a", false);
        put("friday/powers/x/bin", "power", true);
        #[cfg(unix)]
        let _socket = std::os::unix::net::UnixListener::bind(root.join("s.sock")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("没有"), root.join("link")).unwrap();

        let got = list().unwrap();
        let of = |got: &Value, id: &str| {
            let item = got["items"].as_array().unwrap().iter().find(|item| item["id"] == id).unwrap().clone();
            (item["bytes"].as_u64().unwrap(), item["spare"].as_u64().unwrap())
        };
        assert_eq!((of(&got, "uploads"), of(&got, "logs"), of(&got, "trash"), of(&got, "powers")), ((25, 5), (9, 6), (7, 7), (5, 0)));
        assert!(of(&got, "talks").0 > 0 && clear("talks").is_err() && clear("rest").is_err());
        assert_eq!((clear("uploads").unwrap()["freed"].as_u64(), clear("logs").unwrap()["freed"].as_u64()), (Some(5), Some(6)));
        clear("trash").unwrap();
        let there = |path: &str| root.join(path).exists();
        assert!(
            there("uploads/used-1/图.png")
                && there("uploads/used-2/图.png")
                && there("uploads/used-3/图.png")
                && there("uploads/fresh/图.png")
        );
        assert!(
            !there("uploads/gone") && !there("logs/brain-1.log") && there("logs/brain-2.log") && there("projects/p-1/sessions/a.jsonl")
        );
        assert_eq!(std::fs::read_dir(root.join("trash")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 会话、附件整个挪到别的盘上、留个链接：照样认得出哪些用着；那边看不到时一个都不清
    #[cfg(unix)]
    #[test]
    fn talks_behind_a_link_count() {
        let _home = home::own_home();
        let base = std::env::temp_dir().join(format!("edith-space-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("h");
        unsafe { std::env::set_var("EDITH_HOME", &root) };
        let put = |path: &str, text: &str| {
            let path = base.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now() - OLD * 2).unwrap();
        };
        put("盘/projects/p/sessions/a.jsonl", "看 /h/uploads/used/x.png");
        put("盘/uploads/used/x.png", "12345");
        put("盘/uploads/gone/x.png", "123");
        std::fs::create_dir_all(&root).unwrap();
        for name in ["projects", "uploads"] {
            std::os::unix::fs::symlink(base.join("盘").join(name), root.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(&root, base.join("盘/projects/绕回来")).unwrap();
        assert_eq!(clear("uploads").unwrap()["freed"], 3);
        assert!(base.join("盘/uploads/used/x.png").exists() && !base.join("盘/uploads/gone").exists());
        std::fs::rename(base.join("盘/projects"), base.join("盘/拔了")).unwrap();
        assert!(clear("uploads").unwrap_err().contains("看不了") && base.join("盘/uploads/used/x.png").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
