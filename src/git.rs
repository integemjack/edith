//! 工作目录现在在 git 的哪个分支（界面上写在目录旁边）。只读 `.git/HEAD`，不起 git；界面问过以后每两秒看一眼，换了推 `changed`。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;

const EVERY: Duration = Duration::from_secs(2);

/// 这个目录归哪个仓库管的 HEAD：往上找 `.git`；worktree、子模块的 `.git` 是个文件，里面写着真正的在哪
fn head(dir: &Path) -> Option<PathBuf> {
    let found = dir.ancestors().map(|dir| dir.join(".git")).find(|git| git.exists())?;
    if found.is_dir() {
        return Some(found.join("HEAD"));
    }
    let text = std::fs::read_to_string(&found).ok()?;
    Some(found.parent()?.join(text.trim().strip_prefix("gitdir:")?.trim()).join("HEAD"))
}

/// 在哪个分支。没在分支上（检出了某个提交、标签）的给提交号的前七位；不是仓库的是 None
pub fn branch(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(head(dir)?).ok()?;
    let text = text.trim();
    let name = match text.strip_prefix("ref:") {
        Some(name) => name.trim().trim_start_matches("refs/heads/").to_string(),
        None => text.chars().take(7).collect(),
    };
    // reftable 格式的仓库 HEAD 里写的是假的：问 git
    let name = if name == ".invalid" { crate::worktree::git(dir, &["branch", "--show-current"]).ok()? } else { name };
    Some(name).filter(|name| !name.is_empty())
}

/// 上次看到的；头一次问就开始盯着
static SEEN: Mutex<Option<Option<String>>> = Mutex::new(None);

/// 工作目录现在的分支
pub fn current() -> Option<String> {
    let now = branch(&crate::home::workspace());
    if SEEN.lock().unwrap().replace(now.clone()).is_none() {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(EVERY);
                let now = branch(&crate::home::workspace());
                if SEEN.lock().unwrap().replace(now.clone()).is_some_and(|was| was != now) {
                    crate::mind::emit("", "", crate::capabilities::CHANGED, json!({ "what": "branch", "branch": now, "by": "" }));
                }
            }
        });
    }
    now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_branch_without_git() {
        let root = std::env::temp_dir().join(format!("edith-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |path: &str, text: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
        };
        write("a/.git/HEAD", "ref: refs/heads/功能/登录\n");
        write("a/src/x.rs", "");
        write("a/.git/worktrees/b/HEAD", "1234567890abcdef1234567890abcdef12345678\n");
        write("b/.git", "gitdir: ../a/.git/worktrees/b\n");
        assert_eq!(branch(&root.join("a/src")).as_deref(), Some("功能/登录"));
        assert_eq!(branch(&root.join("b")).as_deref(), Some("1234567"));
        write("a/.git/HEAD", "ref: refs/heads/main\n");
        assert_eq!(branch(&root.join("a")).as_deref(), Some("main"));
        write("c/.git", "乱写的");
        assert_eq!(branch(&root.join("c")), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
