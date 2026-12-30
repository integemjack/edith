//! 大脑没了又起来：上一个留下的，还接得着做的接着做（一直开着的大脑起来时，开门之前看一遍；[`pick_up`]）。
//! - 停在那儿等人的一轮（批准、回答、密钥、额度；draft.rs 的 paused）：手上没有做到一半的事，同一轮接着等，界面上还是那张卡片；
//! - 收下了还没轮到的话、轮到了还没写进草稿的那句（ledger.rs）：照旧排着、轮到。排着它时在做的那一轮断在半路的，断了的收进历史，马上轮到排着的，
//!   告诉模型先把断了的那件接着做完——本来就是做完那件再做它；隔了 [`FRESH`] 的不自己做，和以前一样只记进历史；
//! - 派出去的子智能体停在那儿等人的，也接着等（team.rs 的 revive.rs）；
//! - 别的会话交来、还欠着回话的（between.rs）跟着接回来，回话照样送得回去。
//!
//! 做到一半断了的（它自己的那一轮、派出去的），不知道那一步做没做：由用户点「接着做」；开着「自动继续」（next.rs）的自己接，
//! 先叫模型看看现在是什么样（[`CUT`]），派出去的断了几个、还有几个停在那儿等的，也不等那几个。同一件事连着断了 [`CUTS`] 回的不再接，别是它把大脑弄没的。
//! 助手自己的（藏着的那段，owner 是「#…」）只接派出去的，它自己那一轮、排着的归 edith-friday 管。
//! 客人的会话一样接，能用的工具按现在配置的收窄（permissions::still），那个能力去掉了的不接。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{AT, Input, LIVE, Live, Origin, SAID, SESSIONS, State, now_ms, work};
use crate::brain::{Event, Prefs};
use crate::draft::{Draft, Paused};
use crate::ledger::Held;
use crate::permissions::{Tools, still};
use crate::sessions::{self, Session};

pub type Again = (Draft, Paused);

/// 排着的话隔了这么久就不自己做了（毫秒）
const FRESH: i64 = 24 * 3600 * 1000;

/// 断在半路、紧接着轮到排着的话时，附在那句后面给模型的
pub const BROKEN: &str =
    "（说这句的时候你正在做上面那件事，做到一半 EDITH 中途退出了，没做完。先看看做到哪了、把它接着做完，再做这一句。）";

/// 断在半路、开着「自动继续」自己接着做的那一轮，附在前面给模型的；界面认「开着「自动继续」」这几个字，不显示这行
pub const CUT: &str = "（这句不是用户新打的：上一轮做到一半 EDITH 意外退出了，用户开着「自动继续」。先看看做到哪了——最后那一步可能做了，也可能没做——再接着做完、交付。）";
/// 那一轮的话
const GO_ON: &str = "接着做完上一轮";
/// 同一件事最多自己接几回
const CUTS: u32 = 2;

impl Input {
    pub(super) fn pack(&self) -> Value {
        let origin = &self.origin;
        json!({
            "text": self.text, "turn": self.turn, "item": self.item, "interjected": self.interjected, "said": self.said, "broken": self.broken, "cuts": self.cuts,
            "origin": {
                "capability": origin.capability, "kind": origin.kind, "from": origin.from, "once": origin.once, "images": origin.images,
                "turns": origin.turns,
                "commands": origin.commands, "tools": origin.tools.to_json(), "prefs": origin.prefs.to_json(),
                "between": { "ask": crate::between::pack(origin.between.ask), "hops": origin.between.hops, "asks": origin.between.asks, "keys": origin.between.keys },
            },
        })
    }

    /// owner：它排在谁的会话里
    fn unpack(value: &Value, owner: &str) -> Option<Input> {
        let text = |value: &Value| value.as_str().unwrap_or("").to_string();
        let texts = |value: &Value| value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        let (origin, between) = (&value["origin"], &value["origin"]["between"]);
        Some(Input {
            text: value["text"].as_str()?.to_string(),
            turn: value["turn"].as_str()?.to_string(),
            item: text(&value["item"]),
            interjected: value["interjected"] == true,
            said: texts(&value["said"]),
            broken: value["broken"] == true,
            cuts: value["cuts"].as_u64().unwrap_or(0) as u32,
            origin: Origin {
                capability: text(&origin["capability"]),
                kind: text(&origin["kind"]),
                from: text(&origin["from"]),
                once: text(&origin["once"]),
                images: texts(&origin["images"]),
                turns: texts(&origin["turns"]),
                commands: origin["commands"] == true,
                tools: still(owner, Tools::parse(&origin["tools"])?)?,
                prefs: Prefs::from_params(&origin["prefs"]),
                between: crate::between::Tag {
                    ask: 0,
                    hops: between["hops"].as_u64().unwrap_or(0) as u32,
                    asks: between["asks"] == true,
                    keys: between["keys"] == true,
                },
            },
        })
    }

    /// 要接着做了：是别的会话交来的，把欠着的回话也接回来（session：它排在哪段里）
    fn owe(&mut self, session: &str, value: &Value) {
        self.origin.between.ask = crate::between::unpack(session, &value["origin"]["between"]["ask"]).unwrap_or(0);
    }

    /// 从界面、能力来的：终端里打的那个人跟着大脑一起走了
    fn lasts(&self) -> bool {
        self.origin.kind == "agent" || !(self.origin.capability.is_empty() || self.origin.capability.starts_with("terminal"))
    }
}

/// 这一轮大脑没了还接着做吗
pub fn able(session: &Session, input: &Input) -> bool {
    !session.owner.starts_with('#') && input.lasts()
}

/// 上一个大脑留下的一段
struct Left {
    id: String,
    session: Session,
    paused: Option<Again>,
    input: Option<Input>,
    ledger: Option<Held>,
    /// 派出去的，停在那儿等人的
    team: Vec<crate::team::Group>,
    /// 排着的，和 ledger 里的一条对一条（接不回来的是 None，照样记进历史）
    words: Vec<Option<Input>>,
    /// 断在半路、自己接着做的那一轮
    cut: Option<Input>,
    /// 它（或者派它们的那一轮）开始时记的；刚轮到、还没开始就没了的，是那时记的
    about: Value,
}

/// 上一个大脑断在半路的，要不要自己接着做：开着「自动继续」、断开不到 [`FRESH`]
fn goes_on(id: &str) -> bool {
    let recent = |path: std::path::PathBuf| {
        path.metadata().and_then(|meta| meta.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|ago| ago.as_millis() < FRESH as u128))
    };
    let near = [sessions::going(id), sessions::ledger(id)].into_iter().any(recent);
    near && crate::next::auto(None).unwrap_or(false)
}

/// 断在半路的那一轮（mine：它自己那一轮的 about，没有就看 out：派出去、没交回的）自己接着做：要交给自己的话、它开始时记的 about
fn cut(id: &str, owner: &str, mine: Option<Value>, out: &[String]) -> Option<(Input, Value)> {
    let own = mine.is_some();
    // 它已经说完了的，看派出去的
    let about = mine.or_else(|| crate::team::about(id, out)).filter(Value::is_object)?;
    let cuts = about["cuts"].as_u64().unwrap_or(0) as u32 + 1;
    let was = if own {
        Input::unpack(&about["input"], owner)?.origin
    } else {
        let origin = Origin::agent(still(owner, Tools::parse(&about["tools"])?)?, Prefs::from_params(&about["chat"]));
        Origin { capability: about["origin"].as_str().unwrap_or("").to_string(), ..origin }
    };
    let was = was.now(id);
    if cuts > CUTS || was.prefs.plan() {
        return None;
    }
    let origin =
        Origin { kind: crate::next::KIND.into(), from: String::new(), once: String::new(), images: Vec::new(), commands: false, ..was };
    let mut input = Input { cuts, ..Input::new(GO_ON.into(), origin, super::new_turn_id(), false) };
    if own {
        input.owe(id, &about["input"]);
    }
    Some((input, about))
}

/// 上一个大脑留下的都看一遍，接得着的接着做
pub fn pick_up() {
    let ids = sessions::unfinished();
    let_go(&ids);
    // 先都认领了：会话之间欠着的回话，两头都接回来了才知道还等不等得到
    let left: Vec<Left> = ids.into_iter().filter_map(claim).collect();
    for one in left {
        resume(one);
    }
}

/// 上一个刚被结束、刚让位（换了新版本）的话，连不上它了、它锁着的还要过一会儿才放开——它起的程序赖着不退的等 3 秒
/// （capabilities::finish）：等一等，不然当成别人正在做，落下了
fn let_go(ids: &[String]) {
    let until = Instant::now() + Duration::from_secs(5);
    let held = |id: &String| crate::draft::busy(&sessions::going(id)) || crate::draft::busy(&sessions::ledger(id)) || crate::team::held(id);
    while ids.iter().any(held) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn claim(id: String) -> Option<Left> {
    let session = Session::stored(&id)?;
    if session.owner.starts_with('#') {
        let ledger = crate::ledger::held(&id)?;
        let team = crate::team::claim(&session, &ledger.out);
        let left =
            Left { id, session, paused: None, input: None, ledger: Some(ledger), team, words: Vec::new(), cut: None, about: Value::Null };
        return (!left.team.is_empty()).then_some(left);
    }
    let mut paused = crate::draft::paused(sessions::going(&id), &session.history);
    let mut input = paused.as_ref().and_then(|(_, paused)| Input::unpack(&paused.about["input"], &session.owner));
    match (&paused, &mut input) {
        (Some((_, paused)), Some(input)) => input.owe(&id, &paused.about["input"]),
        _ => paused = None,
    }
    let ledger = crate::ledger::held(&id);
    let kept = ledger.as_ref().map(|ledger| &ledger.words[..]).unwrap_or_default();
    let mut words: Vec<Option<Input>> = kept.iter().map(|(_, input)| Input::unpack(input, &session.owner).filter(Input::lasts)).collect();
    // 有用户刚说的才接着排：只剩子智能体交回的，由用户点「接着做」（开着「自动继续」的不用点）
    let fresh = |message: &Value| message[AT].as_i64().is_some_and(|at| now_ms() - at < FRESH);
    let said = kept.iter().zip(&words).any(|(kept, input)| fresh(&kept.0) && input.as_ref().is_some_and(|input| input.origin.is_person()));
    let out = ledger.as_ref().map(|ledger| ledger.out.clone()).unwrap_or_default();
    let mine = crate::draft::about(&sessions::going(&id), Some(&session.history));
    // 刚轮到、还没开始就没了的
    let start = kept.iter().map(|(_, input)| &input["about"]).find(|about| about.is_object()).cloned();
    let (mut cut, mut about) = (None, start.clone().unwrap_or_default());
    if paused.is_none() && !said {
        let goes_on = goes_on(&id);
        if goes_on && (mine.is_some() || start.is_none()) {
            let (input, was) = self::cut(&id, &session.owner, mine, &out).unzip();
            (cut, about) = (input, was.unwrap_or_default());
        }
        if cut.is_none() && !(goes_on && start.is_some()) {
            words.clear();
        }
    }
    for ((_, value), input) in kept.iter().zip(&mut words) {
        if let Some(input) = input {
            input.owe(&id, value);
        }
    }
    let team = crate::team::claim(&session, &out);
    // 它自己说完了、派出去的都停着接得上（别的会话还欠着回话）：等它们交回，不用另开一轮。有断了的不等别的，这就接着派
    let back: Vec<String> = team.iter().flat_map(|group| group.ids()).collect();
    if words.is_empty()
        && !sessions::holds(&sessions::going(&id))
        && !out.is_empty()
        && out.iter().all(|one| back.contains(one) || crate::between::awaited(one))
    {
        cut = None;
    }
    Some(Left { id, session, paused, input, ledger, team, words, cut, about })
}

fn resume(left: Left) {
    let Left { id, mut session, paused, input, ledger, team, words, cut, about } = left;
    let back: Vec<String> = team.iter().flat_map(|group| group.ids()).collect();
    let (mut lost, mut messages) = (None, Vec::new());
    if let Some(ledger) = ledger {
        let (out, gone) = ledger.out.iter().cloned().partition::<Vec<_>, _>(|one| back.contains(one) || crate::between::awaited(one));
        if paused.is_none() && words.is_empty() && out.is_empty() && cut.is_none() {
            return; // 没有接得着的：放开，谁先读这段会话谁收进历史
        }
        lost = crate::team::lost(&id, &gone, !out.is_empty());
        messages = ledger.words.iter().map(|word| word.0.clone()).collect();
        ledger.take(&id, out);
    }
    let mut state = State::default();
    let (mut notes, mut waiting): (Vec<Value>, Vec<Input>) = Default::default();
    for (message, input) in messages.into_iter().zip(words.into_iter().chain(std::iter::repeat_with(|| None))) {
        match input {
            Some(input) => waiting.push(input),
            None => notes.push(message),
        }
    }
    let first = match (&paused, input) {
        (Some((_, paused)), Some(input)) => {
            let (joins, later) = waiting.into_iter().partition(|input| input.interjected);
            (state.interjections, state.queue) = (joins, Vec::into(later));
            // 没交回就没了的：它做完手上这一步就看到
            if let Some(lost) = lost.take() {
                let origin = Origin::agent(input.origin.tools.clone(), input.origin.prefs.clone());
                state.interjections.insert(0, Input::new(lost, origin, input.turn.clone(), true));
            }
            state.notes = notes.iter().filter_map(|note| note["content"].as_str().map(str::to_string)).collect();
            state.request = paused.about["request"].as_str().unwrap_or("").to_string();
            state.rounds = paused.about["rounds"].as_u64().unwrap_or(0) as u32;
            // begin 里会再加一次
            state.rounds -= u32::from(input.next() && state.rounds > 0);
            // 子智能体等着的：没接回来的不算
            let still = |one: &&Value| one["data"]["agent"].as_str().is_none_or(|agent| back.iter().any(|id| id == agent));
            let waiting = paused.waiting.iter().filter(still).cloned().collect();
            let live = Live { turn: input.turn.clone(), n: paused.n, events: paused.events.clone(), waiting };
            if input.origin.tools == Tools::All {
                expect(&id, &live.waiting, true);
            }
            LIVE.lock().unwrap().insert(id.clone(), live);
            Some(input)
        }
        _ => {
            // 断在半路的那一轮先收进历史，再是没交回的、只记下的
            let before = session.history.len();
            let since = Instant::now();
            while crate::draft::busy(&sessions::going(&id)) && since.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(10));
            }
            session = Session::load(&id).unwrap_or(session);
            let broken = session.history.len() > before;
            session.history.extend(lost.take().map(|note| json!({ "role": "user", "content": note })));
            session.history.append(&mut notes);
            if let Err(error) = session.save() {
                eprintln!("会话 {id} 上次没轮到的话没存下来：{error}");
                session.keep();
            }
            // 单子上就是先后：刚轮到的、没塞进去的补充、排着的（同 work 里一轮做完时）
            let mut waiting = waiting.into_iter();
            let first = waiting.next().map(|input| Input { broken, ..input });
            state.queue = waiting.collect();
            let given = |key: &str| about[key] == true;
            state.request = about["request"].as_str().unwrap_or("").to_string();
            state.rounds = about["rounds"].as_u64().unwrap_or(0) as u32;
            (state.asks, state.keys, state.offers) = (given("asks"), given("keys"), given("offers"));
            state.cuts = cut.as_ref().map_or(about["cuts"].as_u64().unwrap_or(0) as u32, |input| input.cuts);
            // 有排着的（子智能体交回的）：断了的那一轮在它后面说一声就行（BROKEN）
            let first = first.or(cut);
            // begin 里会再加一次
            state.rounds -= u32::from(state.rounds > 0 && first.as_ref().is_some_and(Input::next));
            state.starting = first.clone();
            first
        }
    };
    let said = session.history.iter().flat_map(|entry| entry[SAID].as_array().into_iter().flatten()).filter_map(Value::as_str);
    let mut said: Vec<String> = said.map(str::to_string).collect();
    said.extend(paused.iter().flat_map(|(_, paused)| paused.said.clone()));
    said.extend(first.iter().chain(&state.interjections).chain(&state.queue).flat_map(|input| input.said.clone()));
    state.said = Some(said);
    if let Some(first) = &first {
        state.working = true;
        state.turn = first.turn.clone();
        state.text = first.text.clone();
        state.tools = first.origin.tools.clone();
        state.ask = first.origin.between.ask;
        state.unasked = first.origin.kind == crate::next::KIND;
        state.cancel = Arc::new(AtomicBool::new(false));
        if state.request.is_empty() && first.origin.kind != "agent" && first.cuts == 0 {
            state.request = first.text.clone();
        }
    }
    // 只剩子智能体在做的：后面的步骤、它们交回时还要用
    if let Some(group) = team.first().filter(|_| state.request.is_empty()) {
        state.request = group.request().to_string();
    }
    state.keep(&id);
    SESSIONS.lock().unwrap().insert(id.clone(), state);
    if let Some(first) = first {
        std::thread::spawn(move || work(id, first, paused));
    }
    crate::team::go_on(team);
}

/// 停在这几件上的（主智能体的）：接着问之前就可能有人答
pub fn expect(session: &str, waiting: &[Value], on: bool) {
    for one in waiting.iter().filter(|one| one["data"]["agent"].is_null()) {
        let call = one["data"]["call"].as_str().unwrap_or("");
        match one["type"].as_str() {
            Some("approval") => crate::approval::expect(session, call, "", on),
            Some("question") => crate::question::expect(session, call, on),
            _ => {}
        }
    }
}

/// 停下之前的事件再过一遍：交付检查看的、每一步什么时候做的
pub fn replay(events: &[Value], recorder: &mut crate::checks::Recorder, steps: &mut Vec<Value>) {
    for event in events {
        let (data, at) = (&event["data"], event["at"].as_i64().unwrap_or(0));
        let text = |key: &str| data[key].as_str().unwrap_or("").to_string();
        let one = match event["type"].as_str().unwrap_or("") {
            kind @ ("text" | "thinking") => {
                steps.push(json!({ "type": kind, "at": at, "ms": event["until"].as_i64().map_or(0, |until| until - at) }));
                if kind == "text" { Event::Text(text("text")) } else { Event::Thinking(text("text")) }
            }
            "tool" => {
                steps.push(json!({ "type": "tool", "call": data["id"], "at": at }));
                Event::Tool { id: text("id"), name: text("name"), arguments: data["arguments"].clone() }
            }
            "result" => {
                if let Some(tool) = steps.iter_mut().rev().find(|step| step["type"] == "tool" && step["call"] == data["id"]) {
                    tool["ms"] = json!(at - tool["at"].as_i64().unwrap_or(at));
                    tool["ok"] = data["ok"].clone();
                    if data["lines"].is_object() {
                        tool["lines"] = data["lines"].clone();
                    }
                    if data["media"].is_array() {
                        tool["media"] = data["media"].clone();
                    }
                }
                Event::Result {
                    id: text("id"),
                    name: text("name"),
                    ok: data["ok"] == true,
                    text: text("text"),
                    lines: None,
                    media: Vec::new(),
                }
            }
            _ => continue,
        };
        recorder.on(&one);
    }
}

/// 停下之前写了多少字
pub fn written(events: &[Value]) -> usize {
    let texts = events.iter().filter(|event| event["type"] == "text").filter_map(|event| event["data"]["text"].as_str());
    texts.map(|text| text.chars().count()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 接着做的：停下之前的每一步还在，改了几行、放给用户的也在
    #[test]
    fn goes_over_what_was_done() {
        crate::brain::setup_prompts();
        let events = [
            json!({ "type": "tool", "at": 5, "data": { "id": "1", "name": "read_file", "arguments": { "path": "图.png" } } }),
            json!({ "type": "result", "at": 9, "data": { "id": "1", "name": "read_file", "ok": true, "text": "给你看了", "media": ["/w/图.png"] } }),
            json!({ "type": "tool", "at": 10, "data": { "id": "2", "name": "edit_file", "arguments": {} } }),
            json!({ "type": "result", "at": 12, "data": { "id": "2", "name": "edit_file", "ok": false, "text": "", "lines": { "added": 1, "removed": 0 } } }),
        ];
        let mut steps = Vec::new();
        replay(&events, &mut crate::checks::Recorder::default(), &mut steps);
        assert_eq!(
            steps,
            [
                json!({ "type": "tool", "call": "1", "at": 5, "ms": 4, "ok": true, "media": ["/w/图.png"] }),
                json!({ "type": "tool", "call": "2", "at": 10, "ms": 2, "ok": false, "lines": { "added": 1, "removed": 0 } }),
            ]
        );
    }
}
