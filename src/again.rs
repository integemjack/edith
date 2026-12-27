//! 大脑没了又起来：上一个留下的，还接得着做的接着做（一直开着的大脑起来时，开门之前看一遍；[`pick_up`]）。
//! - 停在那儿等人的一轮（批准、回答、密钥、额度；draft.rs 的 paused）：手上没有做到一半的事，同一轮接着等，界面上还是那张卡片；
//! - 收下了还没轮到的话（ledger.rs）：照旧排着。排着它时在做的那一轮断在半路的，断了的收进历史，马上轮到排着的，
//!   告诉模型先把断了的那件接着做完——本来就是做完那件再做它；隔了 [`FRESH`] 的不自己做，和以前一样只记进历史；
//! - 派出去的子智能体停在那儿等人的，也接着等（team.rs 的 revive.rs）；
//! - 别的会话交来、还欠着回话的（between.rs）跟着接回来，回话照样送得回去。
//!
//! 做到一半断了的不自己接：不知道那一步做没做，由用户点「接着做」。助手自己的、客人的会话有它们的主人管，不接。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{AT, Input, LIVE, Live, Origin, SAID, SESSIONS, State, now_ms, work};
use crate::brain::{Event, Prefs};
use crate::draft::{Draft, Paused};
use crate::ledger::Held;
use crate::permissions::Tools;
use crate::sessions::{self, Session};

pub type Again = (Draft, Paused);

/// 排着的话隔了这么久就不自己做了（毫秒）
const FRESH: i64 = 24 * 3600 * 1000;

/// 断在半路、紧接着轮到排着的话时，附在那句后面给模型的
pub const BROKEN: &str =
    "（说这句的时候你正在做上面那件事，做到一半 EDITH 中途退出了，没做完。先看看做到哪了、把它接着做完，再做这一句。）";

impl Input {
    pub(super) fn pack(&self) -> Value {
        let origin = &self.origin;
        json!({
            "text": self.text, "turn": self.turn, "item": self.item, "interjected": self.interjected, "said": self.said, "broken": self.broken,
            "origin": {
                "capability": origin.capability, "kind": origin.kind, "from": origin.from, "once": origin.once, "images": origin.images,
                "commands": origin.commands, "tools": origin.tools.to_json(), "prefs": origin.prefs.to_json(),
                "between": { "ask": crate::between::pack(origin.between.ask), "hops": origin.between.hops, "asks": origin.between.asks, "keys": origin.between.keys },
            },
        })
    }

    fn unpack(value: &Value) -> Option<Input> {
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
            origin: Origin {
                capability: text(&origin["capability"]),
                kind: text(&origin["kind"]),
                from: text(&origin["from"]),
                once: text(&origin["once"]),
                images: texts(&origin["images"]),
                commands: origin["commands"] == true,
                tools: Tools::parse(&origin["tools"])?,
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

/// 这一轮大脑没了还接着做吗：主人自己的会话
pub fn able(session: &Session, input: &Input) -> bool {
    session.owner.is_empty() && input.lasts()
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

/// 上一个刚被结束的话，连不上它了、它锁着的还要过一会儿才放开：等一等，不然当成别人正在做，落下了
fn let_go(ids: &[String]) {
    let until = Instant::now() + Duration::from_secs(2);
    let held = |id: &String| crate::draft::busy(&sessions::going(id)) || crate::draft::busy(&sessions::ledger(id)) || crate::team::held(id);
    while ids.iter().any(held) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn claim(id: String) -> Option<Left> {
    let session = Session::stored(&id).filter(|session| session.owner.is_empty())?;
    let mut paused = crate::draft::paused(sessions::going(&id), &session.history);
    let mut input = paused.as_ref().and_then(|(_, paused)| Input::unpack(&paused.about["input"]));
    match (&paused, &mut input) {
        (Some((_, paused)), Some(input)) => input.owe(&id, &paused.about["input"]),
        _ => paused = None,
    }
    let ledger = crate::ledger::held(&id);
    let kept = ledger.as_ref().map(|ledger| &ledger.words[..]).unwrap_or_default();
    let mut words: Vec<Option<Input>> = kept.iter().map(|(_, input)| Input::unpack(input).filter(Input::lasts)).collect();
    // 有用户刚说的才接着排：只剩子智能体交回的，由用户点「接着做」
    let fresh = |message: &Value| message[AT].as_i64().is_some_and(|at| now_ms() - at < FRESH);
    let said = kept.iter().zip(&words).any(|(kept, input)| fresh(&kept.0) && input.as_ref().is_some_and(|input| input.origin.is_person()));
    if paused.is_none() && !said {
        words.clear();
    }
    for ((_, value), input) in kept.iter().zip(&mut words) {
        if let Some(input) = input {
            input.owe(&id, value);
        }
    }
    let team = ledger.as_ref().map(|ledger| crate::team::claim(&id, &ledger.out)).unwrap_or_default();
    Some(Left { id, session, paused, input, ledger, team, words })
}

fn resume(left: Left) {
    let Left { id, mut session, paused, input, ledger, team, words } = left;
    let back: Vec<String> = team.iter().flat_map(|group| group.ids()).collect();
    let (mut lost, mut messages) = (None, Vec::new());
    if let Some(ledger) = ledger {
        let (out, gone) = ledger.out.iter().cloned().partition::<Vec<_>, _>(|one| back.contains(one) || crate::between::awaited(one));
        if paused.is_none() && words.is_empty() && out.is_empty() {
            return; // 没有接得着的：放开，谁先读这段会话谁收进历史
        }
        lost = crate::team::lost(&id, &gone);
        messages = ledger.words.iter().map(|word| word.0.clone()).collect();
        ledger.take(&id, out);
    }
    let mut state = State::default();
    let mut notes: Vec<Value> = Vec::new();
    for (message, input) in messages.into_iter().zip(words.into_iter().chain(std::iter::repeat_with(|| None))) {
        match input {
            Some(input) if input.interjected => state.interjections.push(input),
            Some(input) => state.queue.push_back(input),
            None => notes.push(message),
        }
    }
    let first = match (&paused, input) {
        (Some((_, paused)), Some(input)) => {
            // 没交回就没了的：它做完手上这一步就看到
            if let Some(lost) = lost.take() {
                let origin = Origin::agent(input.origin.tools.clone(), input.origin.prefs.clone());
                state.interjections.insert(0, Input::new(lost, origin, input.turn.clone(), true));
            }
            state.notes = notes.iter().filter_map(|note| note["content"].as_str().map(str::to_string)).collect();
            state.request = paused.about["request"].as_str().unwrap_or("").to_string();
            state.rounds = paused.about["rounds"].as_u64().unwrap_or(0) as u32;
            // begin 里会再加一次
            state.rounds -= u32::from(input.origin.kind == crate::next::KIND && state.rounds > 0);
            // 子智能体等着的：没接回来的不算
            let still = |one: &&Value| one["data"]["agent"].as_str().is_none_or(|agent| back.iter().any(|id| id == agent));
            let waiting = paused.waiting.iter().filter(still).cloned().collect();
            let live = Live { turn: input.turn.clone(), n: paused.n, events: paused.events.clone(), waiting };
            expect(&id, &live.waiting, true);
            LIVE.lock().unwrap().insert(id.clone(), live);
            Some(input)
        }
        _ => {
            // 断在半路的那一轮先收进历史，再是没交回的、只记下的
            let before = session.history.len();
            session = Session::load(&id).unwrap_or(session);
            let broken = session.history.len() > before;
            session.history.extend(lost.take().map(|note| json!({ "role": "user", "content": note })));
            session.history.append(&mut notes);
            if let Err(error) = session.save() {
                eprintln!("会话 {id} 上次没轮到的话没存下来：{error}");
                session.keep();
            }
            // 没塞进去的补充先，再是排着的（同 work 里一轮做完时）
            let mut waiting: Vec<Input> = std::mem::take(&mut state.interjections);
            waiting.extend(std::mem::take(&mut state.queue));
            let mut waiting = waiting.into_iter();
            let first = waiting.next().map(|input| Input { broken, ..input });
            state.queue = waiting.collect();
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
        state.cancel = Arc::new(AtomicBool::new(false));
        if state.request.is_empty() && first.origin.kind != "agent" {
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
                }
                Event::Result { id: text("id"), name: text("name"), ok: data["ok"] == true, text: text("text"), lines: None }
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
