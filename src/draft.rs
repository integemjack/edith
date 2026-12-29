//! 正在做的这一轮：一轮做完才写进会话存档，大脑中途没了（被杀、断电、机器重启）整轮都丢，用户说的那句也没了——所以边做边记一份
//! `sessions/<id>.going`，做完删掉。留下来的就是没做完的：谁先读这段会话谁把它接进存档（[`adopt`]）。
//!
//! 一行一条：开头 `{"start":…,"first":{…}}`（存档里已经有几条、第一条用户消息上要记的 x_ 键），`{"message":{…}}` 是接上的一条，`{"step":{…}}` 是做完的一步，`{"said":[…]}` 是塞进来的几句的编号，
//! `{"text":"…"}` 是还没成一条的回答（后面来了 message 就作废）。做的那个大脑一直锁着它，拿得到锁就是没人在做了；
//! 锁不了的盘（有的网络盘）不记，还是原来那样。
//!
//! 停下来等人的（批准、回答、密钥、额度）手上没有做到一半的事，大脑没了也接得着：等着时最后一行是 `{"paused":{…}}`（手上还没做的几个工具调用、
//! 界面看得到的事件、在等什么，等额度的还有哪家的、等到几点），等到了接一行 `{"paused":null}`。大脑起来时把停着的认领走（[`paused`]、again.rs），同一轮接着等；
//! 开头那行的 `about` 是接着做要的（没有的不接着做）。
//!
//! 派出去的子智能体也各记一份（team.rs、revive.rs），只为了停着时接得回来。它又往下派了、在等那几个的，最后一行是
//! `{"awaits":{…}}`：样子同 paused，多一个 team（等的是哪几个）；等到了也接一行 `{"paused":null}`。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::mind;

/// 回答的字攒多久写一次
const EVERY: Duration = Duration::from_secs(1);

/// 正停在那儿等着、大脑没了也接得着的那几份
static STANDING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
pub type Standing = MutexGuard<'static, HashSet<PathBuf>>;

/// 拿着的时候谁都等不到（等到了的卡在 [`Draft::go_on`]，还没记下来、没去做）：这时退出，下一个大脑照样停在那儿再问
pub fn standing() -> Standing {
    STANDING.lock().unwrap()
}

#[derive(Debug)]
pub struct Draft {
    path: PathBuf,
    /// 开头记了接着做要的（about）：停下来能接
    lasts: bool,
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
    /// 停下来时一起记的：手上还没做的几个工具调用（和前面几个给的图）、到现在的用量；事件写过几件了
    batch: Value,
    stats: Value,
    events: usize,
}

impl State {
    fn new(file: File, kept: usize, events: usize) -> State {
        let (text, said) = Default::default();
        State { file, kept, text, wrote: Instant::now(), said, batch: Value::Null, stats: Value::Null, events }
    }
}

impl Draft {
    /// 开始记。别的大脑正在这段会话里干活、盘锁不了：None
    pub fn begin(path: PathBuf, start: usize, first: Value, about: Value) -> Option<Draft> {
        let file = hold(&path)?;
        file.set_len(0).ok()?;
        let draft = Draft { path, lasts: about.is_object(), state: Mutex::new(State::new(file, 0, 0)) };
        draft.state.lock().unwrap().put(&[json!({ "start": start, "first": first, "about": about })]);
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

    /// 手上还有这几个工具没做，前面几个给了这些图；都做完了给空的
    pub fn batch(&self, calls: &[Value], images: &[String]) {
        self.state.lock().unwrap().batch = if calls.is_empty() { Value::Null } else { json!({ "calls": calls, "images": images }) };
    }

    /// 做完一个，结果先写下来（同一批的都做完才接上，keep 那时不再写）
    pub fn result(&self, message: &Value) {
        let mut state = self.state.lock().unwrap();
        state.kept += 1;
        state.put(&[json!({ "message": message })]);
    }

    pub fn stats(&self, stats: &Value) {
        self.state.lock().unwrap().stats = stats.clone();
    }

    /// 停下来等人了。live 是界面看得到的这一轮：{n, events, waiting}
    pub fn pause(&self, live: &Value) {
        let mut state = self.state.lock().unwrap();
        let events: Vec<Value> = live["events"].as_array().into_iter().flatten().skip(state.events).cloned().collect();
        state.events += events.len();
        let mut paused = state.stopped(events, live);
        if live["quota"].is_object() {
            paused["quota"] = live["quota"].clone();
        }
        state.put(&[json!({ "paused": paused })]);
        drop(state);
        self.stand();
    }

    /// 停下来等它派出去的这几个了
    pub fn awaits(&self, team: &[String]) {
        let mut state = self.state.lock().unwrap();
        let mut awaits = state.stopped(Vec::new(), &json!({ "n": 0, "waiting": [] }));
        awaits["team"] = json!(team);
        state.put(&[json!({ "awaits": awaits })]);
        drop(state);
        self.stand();
    }

    fn stand(&self) {
        if self.lasts {
            standing().insert(self.path.clone());
        }
    }

    /// 等到了：先写下来再去做，不会做了又问一遍
    pub fn go_on(&self) {
        let mut standing = standing();
        self.state.lock().unwrap().put(&[json!({ "paused": null })]);
        standing.remove(&self.path);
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
    /// 停下来时的样子
    fn stopped(&self, events: Vec<Value>, live: &Value) -> Value {
        json!({ "events": events, "n": live["n"], "waiting": live["waiting"], "batch": self.batch, "stats": self.stats, "tries": 0 })
    }

    /// 记不下来（盘满了）不耽误干活
    fn put(&mut self, lines: &[Value]) {
        self.wrote = Instant::now();
        let _ = self.file.write_all(lines.iter().map(|line| format!("{line}\n")).collect::<String>().as_bytes());
    }
}

/// 开一份来记，一直锁着。正好有人在读这段会话（用户连着说了两句）、锁着的，等它看完；锁上了、盘上却已经不是这份的（上一份刚删掉），
/// 写进去谁也看不到，重新开一份。一直锁不上（别的大脑在用、盘锁不了）：None
pub fn hold(path: &Path) -> Option<File> {
    let since = Instant::now();
    loop {
        let file = File::options().create(true).truncate(false).read(true).write(true).open(path);
        match file.map(|file| (file.try_lock(), file)) {
            Ok((Ok(()), file)) if there(&file, path) => return Some(file),
            Ok((Ok(()) | Err(std::fs::TryLockError::WouldBlock), _)) => {}
            // Windows 上刚删掉、还有人开着的打不开
            Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied => {}
            _ => return None,
        }
        if since.elapsed() > Duration::from_secs(1) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 开着的这份还在盘上
fn there(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let one = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
        file.metadata().ok().map(one) == path.metadata().ok().map(one)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        path.exists()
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

/// 留下了没做完的一轮、又没人在做：返回要接进存档的（history 是存档里的），存好了调 [`Left::done`]。
/// 空的不收：是刚开出来、还没锁上的，或者刚删掉的——照名字去删，删掉的是下一轮新开的那份
pub fn adopt(path: PathBuf, history: &[Value]) -> Option<Left> {
    // 每次读会话都来看一眼：平常没有这个文件
    let mut file = File::options().read(true).write(true).open(&path).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    let _ = file.read_to_end(&mut text);
    if text.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&text);
    let messages = replay(&text, history);
    Some(Left { messages, path, file })
}

/// 停在那儿等人（等它派出去的）的一轮
#[derive(Debug, PartialEq)]
pub struct Paused {
    pub first: Value,
    pub about: Value,
    /// 这一轮到现在接上的
    pub messages: Vec<Value>,
    pub said: Vec<String>,
    /// 界面看得到的这一轮（mind.rs 的 Live）
    pub events: Vec<Value>,
    pub n: u64,
    pub waiting: Vec<Value>,
    /// 手上还没做的几个工具调用（停在第一个上；空的是停在两步之间）、前面几个给的图
    pub calls: Vec<Value>,
    pub images: Vec<String>,
    pub stats: Value,
    /// 在等它派出去的这几个（空的是在等人）
    pub team: Vec<String>,
}

/// 认领了还没等到人就又没了，连着这么多回的不再接：别是接它把大脑弄没的
const TRIES: u64 = 3;

/// 上一个大脑没了时停在那儿等人的：认领来接着写（一直锁着，别人读这段会话时接不走）。history 是存档里的
pub fn paused(path: PathBuf, history: &[Value]) -> Option<(Draft, Paused)> {
    let mut file = File::options().read(true).write(true).open(&path).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    let (paused, again) = halted(&String::from_utf8_lossy(&text), history)?;
    let mut state = State::new(file, paused.messages.len(), paused.events.len());
    state.put(&[again]);
    Some((Draft { path, lasts: true, state: Mutex::new(state) }, paused))
}

/// 上一个大脑派出去的一个子智能体记的那份（team.rs）：认领来接着写。开头的 about；停在那儿的，还有停在哪
pub fn claim(path: PathBuf) -> Option<(Draft, Value, Option<Paused>)> {
    let mut file = File::options().read(true).write(true).open(&path).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    let text = String::from_utf8_lossy(&text);
    let head: Value = serde_json::from_str(text.lines().next()?).ok()?;
    let about = head["about"].clone();
    let halted = halted(&text, &[]);
    let mut state = State::new(file, halted.as_ref().map_or(0, |(paused, _)| paused.messages.len()), 0);
    if let Some((_, again)) = &halted {
        state.put(std::slice::from_ref(again));
    }
    Some((Draft { path, lasts: true, state: Mutex::new(state) }, about, halted.map(|(paused, _)| paused)))
}

/// 最后一行写着停在那儿、能接着做、存档还是停下时的样子；认领时再写一遍的那行（记着第几回了）
fn halted(text: &str, history: &[Value]) -> Option<(Paused, Value)> {
    let lines = text.strip_suffix('\n')?.lines().map(serde_json::from_str::<Value>).collect::<Result<Vec<_>, _>>().ok()?;
    let (head, last) = (lines.first()?, lines.last()?);
    let key = ["paused", "awaits"].into_iter().find(|key| last[key].is_object())?;
    let last = &last[key];
    let tries = last["tries"].as_u64()?;
    if tries >= TRIES || !head["about"].is_object() || head["start"].as_u64() != Some(history.len() as u64) {
        return None;
    }
    let mut again = last.clone();
    (again["events"], again["tries"]) = (json!([]), json!(tries + 1));
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let texts = |value: &Value| value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
    let paused = Paused {
        first: head["first"].clone(),
        about: head["about"].clone(),
        messages: lines.iter().filter(|line| line["message"].is_object()).map(|line| line["message"].clone()).collect(),
        said: lines.iter().flat_map(|line| texts(&line["said"])).collect(),
        events: lines.iter().flat_map(|line| list(&line["paused"]["events"])).collect(),
        n: last["n"].as_u64().unwrap_or(0),
        waiting: list(&last["waiting"]),
        calls: list(&last["batch"]["calls"]),
        images: texts(&last["batch"]["images"]),
        stats: last["stats"].clone(),
        team: texts(&last["team"]),
    };
    Some((paused, json!({ key: again })))
}

/// 没人在做、断在半路的：开头记的 about（不接着做的是空的）。history 是存档里的：做完存好了、只是没来得及删的，还没开始的，不算
pub fn about(path: &Path, history: Option<&[Value]>) -> Option<Value> {
    let mut file = File::options().read(true).write(true).open(path).ok()?;
    file.try_lock().ok()?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    let text = String::from_utf8_lossy(&text);
    if history.is_some_and(|history| replay(&text, history).is_empty()) {
        return None;
    }
    let head: Value = serde_json::from_str(text.lines().next()?).ok()?;
    Some(head["about"].clone())
}

/// 没有大脑管着的一段停在那儿等什么：等用户的是 ("asks", approval / question)，大脑再起来会接着问；等额度的是 ("rests", 几点再试)
pub fn waits(path: &Path) -> Option<(&'static str, String)> {
    let text = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let line = |line: Option<&str>| line.and_then(|line| serde_json::from_str::<Value>(line).ok()).unwrap_or_default();
    let (head, last) = (line(text.lines().next()), line(text.lines().next_back()));
    head["about"].as_object()?;
    let word = |key, value: &Value| Some((key, value.as_str()?.to_string()));
    word("asks", &last["paused"]["waiting"][0]["type"]).or_else(|| word("rests", &last["paused"]["quota"]["resumeAt"]))
}

/// 没有大脑管着的一段停在那儿等它派出去的哪几个（没有就不是在等它们）
pub fn awaited(path: &Path) -> Vec<String> {
    let text = std::fs::read(path).unwrap_or_default();
    let last = String::from_utf8_lossy(&text).lines().next_back().and_then(|line| serde_json::from_str::<Value>(line).ok());
    last.unwrap_or_default()["awaits"]["team"].as_array().into_iter().flatten().filter_map(|id| id.as_str().map(str::to_string)).collect()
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
        let draft = Draft::begin(path.clone(), 1, json!({ "x_edith_turn": 2 }), Value::Null).unwrap();
        draft.keep(0, std::slice::from_ref(&user));
        draft.state.lock().unwrap().wrote -= EVERY;
        draft.text("先看看");
        draft.keep(0, &[user.clone(), call.clone()]);
        // 在做着：别人接不走，也开不了第二份
        assert!(adopt(path.clone(), &[]).is_none() && Draft::begin(path.clone(), 0, json!({}), Value::Null).is_none());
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

    /// 刚开出来就有人来读这段会话：不会被当成上次留下的收走
    #[test]
    fn a_fresh_one_is_not_taken_for_a_leftover() {
        let path = std::env::temp_dir().join(format!("edith-draft-{}.going", uuid::Uuid::new_v4()));
        let over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !over.load(std::sync::atomic::Ordering::Relaxed) {
                        adopt(path.clone(), &[]).into_iter().for_each(Left::done);
                    }
                });
            }
            let lost = (0..300).filter(|round| {
                let draft = Draft::begin(path.clone(), 0, json!({}), Value::Null);
                draft.iter().for_each(|draft| draft.keep(0, &[json!({ "role": "user", "content": round })]));
                std::thread::sleep(Duration::from_micros(200));
                // Windows 上锁着的别人读不了，只看还在不在
                let kept =
                    if cfg!(windows) { path.exists() } else { std::fs::read_to_string(&path).is_ok_and(|text| text.lines().count() == 2) };
                draft.iter().for_each(Draft::done);
                !kept
            });
            let lost = lost.count();
            over.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(lost, 0);
        });
    }

    #[test]
    fn nobody_goes_on_while_it_is_leaving() {
        let path = |name: &str| std::env::temp_dir().join(format!("edith-{name}-{}.going", uuid::Uuid::new_v4()));
        let live = json!({ "n": 0, "events": [], "waiting": [{ "type": "approval" }] });
        // 终端里打的接不回来，不算停着
        let (mine, typed) = (path("leaving"), path("typed"));
        let draft = std::sync::Arc::new(Draft::begin(mine.clone(), 0, json!({}), json!({ "input": {} })).unwrap());
        let other = Draft::begin(typed.clone(), 0, json!({}), Value::Null).unwrap();
        assert!(!standing().contains(&mine));
        draft.pause(&live);
        other.pause(&live);
        let still = standing();
        assert!(still.contains(&mine) && !still.contains(&typed));
        // 这时点了「允许」：不往下做，盘上还是停着的，下一个大脑再问一遍
        let (done, went) = std::sync::mpsc::channel();
        let answered = draft.clone();
        std::thread::spawn(move || {
            answered.go_on();
            done.send(()).unwrap();
        });
        assert!(went.recv_timeout(Duration::from_millis(300)).is_err());
        let ends = |path: &Path| std::fs::read_to_string(path).unwrap().lines().last().unwrap().to_string();
        if cfg!(unix) {
            assert_ne!(ends(&mine), r#"{"paused":null}"#);
        }
        // 没走成的接着做
        drop(still);
        went.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!standing().contains(&mine));
        if cfg!(unix) {
            assert_eq!(ends(&mine), r#"{"paused":null}"#);
        }
        [&*draft, &other].iter().for_each(|draft| draft.done());
    }

    #[test]
    fn stopped_for_the_person_is_kept_as_it_was() {
        let path = std::env::temp_dir().join(format!("edith-draft-{}.going", uuid::Uuid::new_v4()));
        let (user, call) =
            (json!({ "role": "user", "content": "清一下" }), json!({ "role": "assistant", "tool_calls": [{ "id": "a" }, { "id": "b" }] }));
        let draft = Draft::begin(path.clone(), 1, json!({ "x_edith_turn": 2 }), json!({ "input": {} })).unwrap();
        draft.keep(0, &[user.clone(), call.clone()]);
        draft.batch(&[json!({ "id": "a" }), json!({ "id": "b" })], &[]);
        draft.result(&json!({ "role": "tool", "tool_call_id": "a", "content": "好了" }));
        draft.batch(&[json!({ "id": "b" })], &["图".into()]);
        let live = |events: &[&str], waiting: Value| json!({ "events": events, "n": events.len(), "waiting": waiting });
        draft.pause(&live(&["说了", "做了"], json!([{ "type": "approval", "data": { "call": "b" } }])));
        drop(draft);
        assert_eq!(waits(&path), Some(("asks", "approval".into())));
        let old = [json!({ "role": "user", "content": "以前的" })];
        assert!(paused(path.clone(), &[]).is_none(), "存档不是停下时的样子了");
        for n in 0..=TRIES {
            // 别的测试正好在起程序的话，子进程换上新程序之前也拿着这把锁：等它放开
            let again = (0..50).find_map(|_| {
                let again = paused(path.clone(), &old);
                if again.is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                again
            });
            assert_eq!(again.is_some(), n < TRIES, "起来几回都没等到人就又没了：不再接");
            let Some((draft, again)) = again else { break };
            assert!(paused(path.clone(), &old).is_none() || cfg!(not(any(unix, windows))), "认领了的别人接不走");
            assert_eq!((again.messages.len(), &again.messages[2]["content"], &again.first["x_edith_turn"]), (3, &json!("好了"), &json!(2)));
            assert_eq!(
                (again.events.len(), again.n, again.calls, again.images),
                (2, 2, vec![json!({ "id": "b" })], vec!["图".to_string()])
            );
            drop(draft);
        }
        // 等到了、去做了：断在这以后的不接；又停下来等的只记新的几件
        std::fs::remove_file(&path).unwrap();
        let draft = Draft::begin(path.clone(), 1, json!({}), json!({ "input": {} })).unwrap();
        draft.keep(0, &[user, call]);
        draft.pause(&live(&["说了"], json!([])));
        draft.go_on();
        let mut rests = live(&["说了", "做了"], json!([]));
        rests["quota"] = json!({ "kind": "usage", "resumeAt": "2026-12-28T06:33:00Z", "key": "https://a|K" });
        draft.pause(&rests);
        let text = std::fs::read(&path);
        draft.go_on();
        drop(draft);
        assert!(paused(path.clone(), &old).is_none() && waits(&path).is_none());
        if let Ok(text) = text {
            std::fs::write(&path, text).unwrap();
            assert_eq!(waits(&path), Some(("rests", "2026-12-28T06:33:00Z".into())));
            assert_eq!(paused(path.clone(), &old).unwrap().1.events, [json!("说了"), json!("做了")]);
        }
        std::fs::remove_file(path).unwrap();
        // 不接的（终端里打的）没有 about
        assert!(halted("{\"about\":null,\"start\":0}\n{\"paused\":{\"tries\":0}}\n", &[]).is_none());
    }
}
