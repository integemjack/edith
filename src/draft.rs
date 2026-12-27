//! 正在做的这一轮：一轮做完才写进会话存档，大脑中途没了（被杀、断电、机器重启）整轮都丢，用户说的那句也没了——所以边做边记一份
//! `sessions/<id>.going`，做完删掉。留下来的就是没做完的：谁先读这段会话谁把它接进存档（[`adopt`]）。
//!
//! 一行一条：开头 `{"start":…,"first":{…}}`（存档里已经有几条、第一条用户消息上要记的 x_ 键），`{"message":{…}}` 是接上的一条，`{"step":{…}}` 是做完的一步，`{"said":[…]}` 是塞进来的几句的编号，
//! `{"text":"…"}` 是还没成一条的回答（后面来了 message 就作废）。做的那个大脑一直锁着它，拿得到锁就是没人在做了；
//! 锁不了的盘（有的网络盘）不记，还是原来那样。

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::mind;

/// 回答的字攒多久写一次
const EVERY: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Draft {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    file: File,
    /// 写了几条
    kept: usize,
    text: String,
    wrote: Instant,
    /// 塞进来的几句的编号：等话写下来时一起写，不会编号在、话没了
    said: Vec<String>,
}

impl Draft {
    /// 开始记。别的大脑正在这段会话里干活、盘锁不了：None
    pub fn begin(path: PathBuf, start: usize, first: Value) -> Option<Draft> {
        let file = File::options().create(true).truncate(false).read(true).write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        file.set_len(0).ok()?;
        let draft =
            Draft { path, state: Mutex::new(State { file, kept: 0, text: String::new(), wrote: Instant::now(), said: Vec::new() }) };
        draft.state.lock().unwrap().put(&[json!({ "start": start, "first": first })]);
        Some(draft)
    }

    /// 这一轮到现在接上的：before 是前面几段的条数，appended 是这一段的（只多不少），没写过的写下来
    pub fn keep(&self, before: usize, appended: &[Value]) {
        let mut state = self.state.lock().unwrap();
        let mut fresh: Vec<Value> =
            appended.iter().skip(state.kept.saturating_sub(before)).map(|message| json!({ "message": message })).collect();
        if !fresh.is_empty() {
            state.text.clear();
            state.kept = before + appended.len();
            if !state.said.is_empty() {
                fresh.push(json!({ "said": std::mem::take(&mut state.said) }));
            }
            state.put(&fresh);
        }
    }

    /// 塞进了这几句（mind::SAID）
    pub fn said(&self, said: &[String]) {
        self.state.lock().unwrap().said.extend_from_slice(said);
    }

    /// 做完的一步（工具的成败、用了多久）
    pub fn step(&self, step: &Value) {
        self.state.lock().unwrap().put(&[json!({ "step": step })]);
    }

    /// 做完、存好了（没调就没了的——没存成、中途崩了——留给下次读这段会话的接）
    pub fn done(&self) {
        let state = self.state.lock().unwrap();
        discard(&self.path, &state.file);
        let _ = state.file.unlock();
    }

    /// 回答又写了几个字
    pub fn text(&self, text: &str) {
        let mut state = self.state.lock().unwrap();
        state.text.push_str(text);
        if state.wrote.elapsed() >= EVERY {
            let text = std::mem::take(&mut state.text);
            state.put(&[json!({ "text": text })]);
        }
    }
}

impl State {
    /// 记不下来（盘满了）不耽误干活
    fn put(&mut self, lines: &[Value]) {
        self.wrote = Instant::now();
        let _ = self.file.write_all(lines.iter().map(|line| format!("{line}\n")).collect::<String>().as_bytes());
    }
}

/// 有大脑正在做这一轮（它一直锁着这份）
pub fn busy(path: &Path) -> bool {
    File::options().read(true).write(true).open(path).is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

/// 先清空再删：正好也打开了它、在等锁的，拿到的是空的
pub fn discard(path: &Path, file: &File) {
    let _ = file.set_len(0);
    let _ = std::fs::remove_file(path);
}

/// 留下了没做完的一轮、又没人在做：返回要接进存档的（history 是存档里的），存好了调 [`Left::done`]
pub fn adopt(path: PathBuf, history: &[Value]) -> Option<Left> {
    // 每次读会话都来看一眼：平常没有这个文件
    let mut file = File::options().read(true).write(true).open(&path).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    let _ = file.read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text);
    let messages = replay(&text, history);
    Some(Left { messages, path, file })
}

pub struct Left {
    pub messages: Vec<Value>,
    path: PathBuf,
    file: File,
}

impl Left {
    pub fn done(self) {
        discard(&self.path, &self.file);
    }
}

fn replay(text: &str, history: &[Value]) -> Vec<Value> {
    let mut lines = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let Some(head) = lines.next() else { return Vec::new() };
    let (mut messages, mut answer, mut steps, mut said) = (Vec::new(), String::new(), Vec::new(), Vec::new());
    for line in lines {
        if line["message"].is_object() {
            answer.clear();
            messages.push(line["message"].clone());
        }
        steps.extend(line.get("step").cloned());
        said.extend(line["said"].as_array().into_iter().flatten().cloned());
        answer.push_str(line["text"].as_str().unwrap_or(""));
    }
    let Some(first) = messages.first_mut() else { return Vec::new() };
    // 存好了、还没来得及删就没了：不接第二遍
    let start = head["start"].as_u64().unwrap_or(0) as usize;
    if history.get(start).is_some_and(|there| there["content"] == first["content"]) {
        return Vec::new();
    }
    for (key, value) in head["first"].as_object().into_iter().flatten() {
        first[key] = value.clone();
    }
    if !said.is_empty() {
        said.splice(0..0, first[mind::SAID].as_array().cloned().unwrap_or_default());
        first[mind::SAID] = json!(said);
    }
    // 叫了、没等到结果的工具：补上，不然接口不收
    let answered: Vec<Value> =
        messages.iter().filter(|message| message["role"] == "tool").map(|message| message["tool_call_id"].clone()).collect();
    let calls = messages.iter().flat_map(|message| message["tool_calls"].as_array().into_iter().flatten().cloned()).collect::<Vec<_>>();
    for call in calls.iter().filter(|call| !answered.contains(&call["id"])) {
        messages.push(json!({ "role": "tool", "tool_call_id": call["id"], "name": call["function"]["name"],
            "content": "错误：EDITH 中途退出了，不知道做没做完。接着做之前先看看现在是什么样" }));
    }
    if !answer.trim().is_empty() {
        messages.push(json!({ "role": "assistant", "content": answer }));
    }
    steps.push(json!({ "type": "end", "at": mind::now_ms(), "stopped": false, "error": "EDITH 中途退出了，这一轮没做完" }));
    mind::close(&mut messages, steps);
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_going_on_is_kept_until_it_is_saved() {
        let path = std::env::temp_dir().join(format!("edith-draft-{}.going", uuid::Uuid::new_v4()));
        let user = json!({ "role": "user", "content": "查一下" });
        let call = json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "a", "type": "function", "function": { "name": "run_shell", "arguments": "{}" } }] });
        let draft = Draft::begin(path.clone(), 1, json!({ "x_edith_turn": 2 })).unwrap();
        draft.keep(0, std::slice::from_ref(&user));
        draft.state.lock().unwrap().wrote -= EVERY;
        draft.text("先看看");
        draft.keep(0, &[user.clone(), call.clone()]);
        // 在做着：别人接不走，也开不了第二份
        assert!(adopt(path.clone(), &[]).is_none() && Draft::begin(path.clone(), 0, json!({})).is_none());
        draft.step(&json!({ "type": "tool", "call": "a", "ok": false }));
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        draft.done();
        assert!(!path.exists());
        if cfg!(windows) {
            return; // 锁着的时候别的句柄读不了
        }
        // 断在工具上：补一条结果，第一条带上记号
        let old = json!({ "role": "user", "content": "以前的" });
        let left = replay(&text, std::slice::from_ref(&old));
        assert_eq!(left.len(), 3, "{left:?}");
        assert_eq!((&left[0]["x_edith_turn"], &left[2]["tool_call_id"]), (&json!(2), &json!("a")));
        // 做完的几步的成败也留着
        assert!(left.iter().any(|message| message["x_edith_steps"][0]["ok"] == false), "{left:?}");
        // 断在写回答时：写到哪算哪
        let more = format!("{text}{}\n{}\n{{\"text\":\"半", json!({ "text": "写到" }), json!({ "text": "一半" }));
        assert_eq!(replay(&more, &[]).last().unwrap()["content"], "写到一半");
        // 已经存进去的不接第二遍
        assert!(replay(&text, &[old, user]).is_empty() && replay("", &[]).is_empty());
        // 没人锁着：接走，再来就没有了
        std::fs::write(&path, &text).unwrap();
        let left = adopt(path.clone(), &[]).unwrap();
        assert_eq!(left.messages.len(), 3);
        left.done();
        assert!(adopt(path, &[]).is_none());
    }
}
