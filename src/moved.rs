//! 项目目录改了名、挪了地方：原来的会话跟到新目录。
//!
//! 会话按工作目录的路径存（`~/.edith/projects/<路径算出来的名字>`），目录一改名就全「没了」。每个项目的数据里记一份 `place.json`
//! `{dir, id}`（id：建的时间 + inode，同一块盘上改名、挪动都不变）；大脑起来时，有别的项目 id 和这个目录一样、那个路径又没了，就是
//! 同一个目录改了名，整份接过来。认不准的（老数据没记过 id、挪到别的盘上 id 变了）由界面问一句再接（sessions.strays / sessions.adopt）。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::{home, sessions, tools};

const PLACE: &str = "place.json";

/// 这个目录是哪一个：改名、同一块盘上挪动都不变
fn identity(dir: &Path) -> Option<String> {
    let meta = std::fs::metadata(dir).ok()?;
    let born = meta.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let number = 0;
    Some(format!("{born}-{number}"))
}

/// 大脑起来时：是改了名的就接过来，再记下这个目录是哪一个
pub fn follow() {
    let dir = home::data_workspace();
    let Some(id) = identity(&dir) else { return };
    let (own, place) = (home::project_dir(), json!({ "dir": dir.to_string_lossy(), "id": id }));
    if home::read_json(&own.join(PLACE)).as_ref() == Some(&place) {
        return;
    }
    for (project, had) in others() {
        if had["id"] == place["id"]
            && let Some(from) = root_of(&project).filter(|from| !from.exists())
        {
            match take(&project, &from, &dir) {
                Ok(count) => eprintln!("（{} 改成了 {}，{count} 段会话跟过来了）", from.display(), dir.display()),
                // 不记这个目录是哪一个，下次起来再接
                Err(error) => return eprintln!("（{} 的会话没跟过来：{error}）", from.display()),
            }
        }
    }
    let _ = home::write_json(&own.join(PLACE), &place);
}

/// 别的项目的数据目录，和它记的是哪个目录
fn others() -> Vec<(PathBuf, Value)> {
    let own = home::project_dir();
    let all = std::fs::read_dir(home::dir().join("projects")).into_iter().flatten().flatten().map(|entry| entry.path());
    all.filter(|project| *project != own)
        .map(|project| (project.clone(), home::read_json(&project.join(PLACE)).unwrap_or_default()))
        .collect()
}

/// 这份数据是哪个目录的：记过的照记的；老的从会话的目录往上找，算出来的名字对得上的那层
fn root_of(project: &Path) -> Option<PathBuf> {
    if let Some(dir) = home::read_json(&project.join(PLACE)).and_then(|place| place["dir"].as_str().map(PathBuf::from)) {
        return Some(dir);
    }
    let name = project.file_name()?.to_str()?;
    sessions::cwds(project)
        .iter()
        .find_map(|cwd| Path::new(cwd).ancestors().find(|dir| home::project_key(dir) == name).map(Path::to_path_buf))
}

/// 找不到目录了、可能是改成了这里的（最近用过的在前，最多 3 个）：`[{dir, count}]`。同名的（挪到别的盘上），
/// 或者就在旁边、没记过是哪一个的（记过又对不上的不是它）
pub fn strays() -> Vec<Value> {
    let here = home::data_workspace();
    let mut found: Vec<(String, Value)> = others()
        .into_iter()
        .filter_map(|(project, place)| {
            let from = root_of(&project).filter(|from| !from.exists())?;
            let near = from.file_name() == here.file_name() || (from.parent() == here.parent() && !place["id"].is_string());
            let (count, updated) = near.then(|| sessions::count(&project)).filter(|(count, _)| *count > 0)?;
            Some((updated, json!({ "dir": tools::strip_verbatim(&from).to_string_lossy(), "count": count })))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().take(3).map(|one| one.1).collect()
}

/// 用户点了「接到这里」：把找不到了的那个目录的会话接过来，回有几段
pub fn adopt(dir: &str) -> Result<usize, String> {
    for (project, _) in others() {
        if let Some(from) = root_of(&project).filter(|from| tools::strip_verbatim(from) == Path::new(dir)) {
            if from.exists() {
                return Err(format!("{dir} 还在，直接打开它就行"));
            }
            return take(&project, &from, &home::data_workspace());
        }
    }
    Err(format!("没有 {dir} 的会话"))
}

/// 整份挪过来，再把里面记的路径改成新的。中间断了：那边的 place.json 最后才删，下次起来接着来
fn take(project: &Path, from: &Path, to: &Path) -> Result<usize, String> {
    let _hold = home::hold();
    if names(&project.join("sessions"))
        .iter()
        .any(|name| name.ends_with(".going") && crate::draft::busy(&project.join("sessions").join(name)))
    {
        return Err("那边还有会话在干活，等它停了再接".into());
    }
    let (own, (count, _)) = (home::project_dir(), sessions::count(project));
    for name in names(project).into_iter().filter(|name| name != PLACE) {
        merge(&project.join(&name), &own.join(&name)).map_err(|error| format!("{} 挪不过来：{error}", project.join(&name).display()))?;
    }
    sessions::rebase(from, to);
    crate::changes::rebase(&tools::slash_path(from), &tools::slash_path(to));
    crate::memory::rebase(&tools::slash_path(from), &tools::slash_path(to))?;
    let _ = std::fs::remove_file(project.join(PLACE));
    let _ = std::fs::remove_dir(project);
    Ok(count)
}

fn names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect()
}

/// 挪过去；两边都有的目录往里合，都有的文件留着各自的
fn merge(from: &Path, to: &Path) -> std::io::Result<()> {
    if !to.exists() {
        std::fs::create_dir_all(to.parent().unwrap())?;
        let Err(error) = std::fs::rename(from, to) else { return Ok(()) };
        // 这一下正好建出来了（自己的日志），或者里面有开着的（Windows 上挪不动整个目录）：一个一个合进去
        if from.is_dir() {
            std::fs::create_dir_all(to)?;
        } else if !to.exists() {
            return Err(error);
        }
    }
    if from.is_dir() && to.is_dir() {
        for name in names(from) {
            merge(&from.join(&name), &to.join(&name))?;
        }
        let _ = std::fs::remove_dir(from);
    }
    Ok(())
}

/// 路径在 from 里面的换到 to 里面。同一个地方有几种写法（Windows 的 `\\?\` 和短名、macOS 的 /tmp）：照字面对不上的，按真正的位置再对一次
pub fn within(path: &str, from: &str, to: &str) -> Option<String> {
    let inside = |path: &str, from: &str| {
        let rest = path.strip_prefix(from)?;
        (rest.is_empty() || rest.starts_with(['/', '\\'])).then(|| rest.to_string())
    };
    let rest = inside(plain(path), plain(from)).or_else(|| {
        let rest = inside(&real(path)?, &real(from)?)?;
        Some(if path.contains('\\') { rest.replace('/', "\\") } else { rest })
    })?;
    Some(format!("{}{rest}", if plain(path) == path { plain(to) } else { to }))
}

/// 去掉 Windows 的 `\\?\`（斜杠写法的是 `//?/`）
fn plain(path: &str) -> &str {
    [r"\\?\", "//?/"].iter().find_map(|mark| path.strip_prefix(mark)).filter(|rest| !rest.starts_with("UNC")).unwrap_or(path)
}

/// 真正的位置，写成斜杠的：没了的那几层照抄，还在的那层以上按系统说的
fn real(path: &str) -> Option<String> {
    let path = Path::new(plain(path));
    let have = path.ancestors().find(|at| at.is_absolute() && at.exists())?;
    let real = std::fs::canonicalize(have).ok()?.join(path.strip_prefix(have).ok()?);
    Some(plain(&tools::slash_path(&real)).trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_place_has_several_spellings() {
        let moved = |path: &str| within(path, r"\\?\C:\x\旧的", r"\\?\C:\x\新的");
        assert_eq!(moved(r"C:\x\旧的\a").as_deref(), Some(r"C:\x\新的\a"));
        assert_eq!(moved(r"\\?\C:\x\旧的").as_deref(), Some(r"\\?\C:\x\新的"));
        assert_eq!(moved(r"C:\x\旧的2"), None);
        assert_eq!(within("C:/x/旧的/a", "//?/C:/x/旧的", "//?/C:/x/新的").as_deref(), Some("C:/x/新的/a"));
        #[cfg(unix)]
        {
            let base = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("edith-moved-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("真的")).unwrap();
            std::os::unix::fs::symlink(base.join("真的"), base.join("别名")).unwrap();
            let at = |tail: &str| base.join(tail).to_string_lossy().into_owned();
            assert_eq!(within(&at("别名/旧的/a"), &at("真的/旧的"), &at("真的/新的")), Some(at("真的/新的/a")));
            assert_eq!(within(&at("别名/旧的"), &at("真的/旧的"), &at("真的/新的")), Some(at("真的/新的")));
            assert_eq!(within(&at("别的/旧的"), &at("真的/旧的"), &at("真的/新的")), None);
            std::fs::remove_dir_all(base).unwrap();
        }
    }

    /// 正挪着，自己的日志目录刚好建出来；里面还有开着的文件（Windows 上整个目录挪不动）
    #[test]
    fn moves_while_logs_are_being_written() {
        let base = std::env::temp_dir().join(format!("edith-merge-{}", std::process::id()));
        for round in 0..100 {
            let (from, to) = (base.join(format!("{round}旧")), base.join(format!("{round}新")));
            std::fs::create_dir_all(from.join("里")).unwrap();
            std::fs::write(from.join("里/一.log"), "一").unwrap();
            let open = std::fs::File::create(from.join("开着.log")).unwrap();
            let own = to.clone();
            let writer = std::thread::spawn(move || {
                while std::fs::create_dir_all(&own).and_then(|_| std::fs::write(own.join("自己.log"), "二")).is_err() {}
            });
            merge(&from, &to).unwrap();
            writer.join().unwrap();
            assert!(to.join("里/一.log").exists() && to.join("开着.log").exists() && to.join("自己.log").exists());
            drop(open);
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}
