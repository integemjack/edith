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
        return std::fs::rename(from, to);
    }
    if from.is_dir() && to.is_dir() {
        for name in names(from) {
            merge(&from.join(&name), &to.join(&name))?;
        }
        let _ = std::fs::remove_dir(from);
    }
    Ok(())
}

/// 路径在 from 里面的换到 to 里面
pub fn within(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with(['/', '\\'])).then(|| format!("{to}{rest}"))
}
