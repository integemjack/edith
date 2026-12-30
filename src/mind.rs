//! 调度：谁的话、什么时候交给大脑。终端里打的、能力推来的（sense / ask）都从这里进；一个会话同一时间只干一轮，
//! 正在干的时候新来的按急缓（docs/CAPABILITY-PROTOCOL.md「急缓」）：
//! - interrupt 打断：停下手上这轮，马上带着新内容重来（历史里留着停下前做了的）；
//! - interject 补充：在下一个步骤之前塞进这一轮；这一轮没有下一步了（直接答完）就紧接着为它再干一轮；
//! - queue 排队（默认）：这轮干完再干；
//! - note 只记下：记进会话，不回复。
//!
//! 干活过程中的事件（开始、文字、工具、结果、用量、提示、做完）推给所有登记的收听者（终端、能力）。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use friday_core::prompts;
use serde_json::{Value, json};

use crate::brain::{self, Event};
use crate::home::Model;
use crate::sessions::Session;

#[path = "again.rs"]
mod again;
pub use again::pick_up;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Interrupt,
    Interject,
    Queue,
    Note,
}

impl Urgency {
    pub fn parse(text: &str) -> Option<Urgency> {
        Some(match text {
            "interrupt" => Urgency::Interrupt,
            "interject" => Urgency::Interject,
            "queue" => Urgency::Queue,
            "note" => Urgency::Note,
            _ => return None,
        })
    }
}

/// 落款（Origin.from）以它结尾：助手写的那句用户在卡片上点了「是 / 开始」才发来（Friday 仓库 qt/docs/ASSISTANT.md §19）
const CONFIRMED_SUFFIX: &str = "· 用户已确认";
/// 落款以它结尾：直达的用户原话（「#短号 …」），不是助手转达的
const VERBATIM_SUFFIX: &str = "· 原话";

/// 话从哪来：终端（capability 为空）或某个能力
#[derive(Debug, Clone, Default)]
pub struct Origin {
    /// 能力名（capabilities.json 里的名字）；终端里打的是空
    pub capability: String,
    /// 能力说的是哪种感知（speech / message / vision / event …）
    pub kind: String,
    /// 能力说的是谁（比如聊天渠道里的用户名）
    pub from: String,
    /// 它交来的话那一轮能用哪些工具（令牌定的；终端里打的全部能用）
    pub tools: crate::permissions::Tools,
    /// 这一轮按什么来（权限模式、思考档位、模型；只认全权的连接）
    pub prefs: brain::Prefs,
    /// 附的图片（这台上的路径）：模型能看图时随这段话一起给它（只认全权的连接）
    pub images: Vec<String>,
    /// 「/名字 参数」认不认（commands.rs；只认全权的连接）
    pub commands: bool,
    /// 会话之间发的、会话交回的（between.rs）
    pub between: crate::between::Tag,
    /// 子智能体交回的：派它们的是哪几轮（edith-friday：那一轮从哪来，这一轮的回答就回到哪）
    pub turns: Vec<String>,
    /// 交话那边给这一句定的编号：断开了不知道到没到，拿同一个再来，说过了的不再说（空的是没给）
    pub once: String,
}

impl Origin {
    pub fn terminal() -> Origin {
        Origin::default()
    }

    /// 子智能体、工作流交回的结果（team.rs）：权限、权限模式、思考档位、模型、工作方式都照派它的那一轮
    /// （不带 prefs 时验收那一轮按默认来：「完全」模式下也要批准、选了别的模型的会话换回默认模型）
    pub fn agent(tools: crate::permissions::Tools, prefs: brain::Prefs) -> Origin {
        Origin { kind: "agent".into(), tools, prefs, ..Origin::default() }
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({ "capability": self.capability, "kind": self.kind, "from": self.from });
        if !self.turns.is_empty() {
            value["turns"] = json!(self.turns);
        }
        value
    }

    /// 几段并成一轮：派它们的那几轮都算
    fn join(&mut self, other: &Origin) {
        self.turns.extend(other.turns.iter().filter(|turn| !self.turns.contains(turn)).cloned().collect::<Vec<_>>());
    }

    /// 用户自己打的（终端里，或全权连接说是 user 的）
    /// 同一份，设置照会话上现在选着的
    fn now(&self, session: &str) -> Origin {
        Origin { prefs: self.prefs.now(session), ..self.clone() }
    }

    fn is_user(&self) -> bool {
        self.capability.is_empty() || self.kind == "user"
    }

    /// 真是人说的：子智能体交回的也不写是哪个能力，别的会话来的也走全权的连接
    fn is_person(&self) -> bool {
        match self.kind.as_str() {
            "user" | "speech" | "message" => true,
            "agent" | "session" | crate::next::KIND => false,
            _ => self.capability.is_empty(),
        }
    }

    fn source(&self) -> String {
        match (self.is_user(), self.kind.is_empty()) {
            (true, _) => "用户".into(),
            (false, true) => format!("能力「{}」", self.capability),
            (false, false) => format!("能力「{}」（{}）", self.capability, self.kind),
        }
    }

    /// 助手替用户转达的（全权的连接说是 user、又带了落款 from：Friday 的助手发给会话的）：前面加一行说明——「」里是用户原话，
    /// 其余是助手的建议、不是用户的决定（同 Friday 的 AgentRunner.relayNote）。落款以「· 用户已确认」结尾的是用户在卡片上点了
    /// 「是 / 开始」才发的，说明写成「用户看过、点了同意」；以「· 原话」结尾的是直达的用户原话，不加。不是转达的回 None
    fn relayed(&self, text: &str) -> Option<String> {
        let from = self.from.trim();
        if self.capability.is_empty() || self.kind != "user" || from.is_empty() || from.ends_with(VERBATIM_SUFFIX) {
            return None;
        }
        let key = if from.ends_with(CONFIRMED_SUFFIX) { "edith.confirmed" } else { "edith.relayed" };
        let args = [("from", from.to_string()), ("text", text.to_string())];
        Some(prompts::text(key, &args.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), None))
    }

    /// 交给模型的那段话（终端里打的原样；子智能体交回的自带说明，也原样；助手替用户转达的带转达说明）
    fn wrap(&self, key: &str, text: &str) -> String {
        if self.capability.is_empty() && self.kind == "agent" || self.kind == "session" {
            return text.to_string();
        }
        if self.kind == crate::next::KIND {
            return crate::next::words(text);
        }
        let relayed = self.relayed(text);
        if self.is_user() && key == "edith.input" {
            return relayed.unwrap_or_else(|| text.to_string());
        }
        // 落款已经写在转达说明里的，不再说一遍「说话的是」
        let from = if self.from.is_empty() || relayed.is_some() { String::new() } else { format!("，说话的是 {}", self.from) };
        let args = [("source", self.source()), ("from", from), ("text", relayed.unwrap_or_else(|| text.to_string()))];
        prompts::text(key, &args.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), None)
    }
}

/// 同 Friday v2.92：交来的话后面附上发出时间（edith.now；代替 get_current_time，存进历史、重建时逐字一致）；子智能体交回的不附
pub fn now_note() -> String {
    prompts::text("edith.now", &[("now".to_string(), crate::clock::said())].into_iter().collect(), None)
}

fn stamped(origin: &Origin, text: String) -> String {
    if origin.kind == "agent" { text } else { format!("{text}\n\n{}", now_note()) }
}

#[derive(Clone)]
struct Input {
    text: String,
    origin: Origin,
    turn: String,
    /// 补充没赶上那一轮（它直接答完了）、紧接着单独干的：照补充的说法交给模型
    interjected: bool,
    /// 撤回时认的（补充的几句轮是同一个）
    item: String,
    /// 是哪几句（Origin.once；没赶上那一轮的几句补充并成一段）
    said: Vec<String>,
    /// 排着它的时候在做的那一轮，大脑没了、断在半路（again.rs）
    broken: bool,
    /// 上一轮断在半路，自己接着做它：连着第几回了（again.rs；0 不是）
    cuts: u32,
}

impl Input {
    fn new(text: String, origin: Origin, turn: String, interjected: bool) -> Input {
        let item = if interjected { new_turn_id() } else { turn.clone() };
        let said = Some(origin.once.clone()).filter(|once| !once.is_empty()).into_iter().collect();
        Input { text, origin, turn, interjected, item, said, broken: false, cuts: 0 }
    }

    /// 自己开的下一块（next.rs）
    fn next(&self) -> bool {
        self.origin.kind == crate::next::KIND && self.cuts == 0
    }
}

/// 交来的原话：别的会话发来的去掉开头标来源的那一行
fn plain<'a>(origin: &Origin, text: &'a str) -> &'a str {
    if origin.kind == "session" { text.split_once('\n').map_or(text, |parts| parts.1) } else { text }
}

impl State {
    /// 收下了还没轮到的，记一份（大脑没了接得回来，ledger.rs）：旁注、刚轮到还没写进草稿的、要塞进这一轮的、排着的
    fn keep(&self, session: &str) {
        let one = |input: &Input| -> (Value, Value) {
            let key = if input.interjected { "edith.interjection" } else { "edith.input" };
            let mut message = json!({ "role": "user", "content": stamped(&input.origin, input.origin.wrap(key, &input.text)) });
            if input.origin.kind != "agent" {
                message[AT] = json!(now_ms());
            }
            if !input.said.is_empty() {
                message[SAID] = json!(input.said);
            }
            (message, input.pack())
        };
        let notes = self.notes.iter().map(|note| (json!({ "role": "user", "content": note }), Value::Null));
        let starting = self.starting.iter().map(|input| {
            let (message, mut input) = one(input);
            input["about"] = self.about();
            (message, input)
        });
        let waiting = self.interjections.iter().chain(&self.queue).map(one);
        crate::ledger::waiting(session, notes.chain(starting).chain(waiting).collect());
    }

    /// 接着做时还要用的
    fn about(&self) -> Value {
        json!({ "asks": self.asks, "keys": self.keys, "offers": self.offers, "request": self.request, "rounds": self.rounds, "cuts": self.cuts })
    }

    /// 轮到这一段了；回叫停它用的
    fn begin(&mut self, input: &Input) -> Arc<AtomicBool> {
        self.over = false;
        self.next = None;
        if input.next() {
            self.rounds += 1;
            self.request = input.text.clone();
        }
        if input.origin.kind != "agent" {
            self.cuts = input.cuts;
        }
        self.unasked = input.origin.kind == crate::next::KIND;
        self.turn = input.turn.clone();
        self.text = input.text.clone();
        self.tools = input.origin.tools.clone();
        self.ask = input.origin.between.ask;
        self.cancel.clone()
    }
}

/// 收到的话怎么处理了
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// 会话闲着：马上开始一轮
    Started,
    /// 打断了正在干的一轮，带着它重来
    Interrupted,
    /// 塞进了正在干的这一轮
    Interjected,
    /// 排在后面
    Queued,
    /// 记进了会话
    Noted,
    /// 说过了（同一个 once 又来一遍）：什么也没做
    Repeated,
}

impl Disposition {
    pub fn name(self) -> &'static str {
        match self {
            Disposition::Started => "started",
            Disposition::Interrupted => "interrupted",
            Disposition::Interjected => "interjected",
            Disposition::Queued => "queued",
            Disposition::Noted => "noted",
            Disposition::Repeated => "repeated",
        }
    }
}

/// 推给收听者的一件事
#[derive(Debug, Clone)]
pub struct Envelope {
    pub session: String,
    pub turn: String,
    /// turn.started / text / thinking / tool / result / stats / notice / done
    pub kind: &'static str,
    pub data: Value,
    /// 这一轮里的第几件（半路连上来的按它接上，见 LIVE）；不记着的那几种是 0
    pub n: u64,
}

impl Envelope {
    pub fn to_json(&self) -> Value {
        let mut value = json!({ "session": self.session, "turn": self.turn, "type": self.kind, "at": now_ms(), "data": self.data });
        if self.n > 0 {
            value["n"] = json!(self.n);
        }
        value
    }
}

type Listener = Arc<dyn Fn(&Envelope) + Send + Sync>;

#[derive(Default)]
struct State {
    working: bool,
    /// 这一轮已经说了做完，在收尾（给别的会话送回话、看有没有下一轮）
    over: bool,
    turn: String,
    cancel: Arc<AtomicBool>,
    /// 等着塞进这一轮的（还是原话，塞的时候再包）
    interjections: Vec<Input>,
    queue: VecDeque<Input>,
    /// 轮到了、还没写进草稿的（在等能力起来、跑钩子）：这时大脑没了，照没轮到的算
    starting: Option<Input>,
    /// 干活时来的「只记下」：这一轮存档时记进去
    notes: Vec<String>,
    /// 正在干的这一轮许可的工具（补充 / 打断只在不越过它时生效）
    tools: crate::permissions::Tools,
    /// 正在干的这一轮答的是别的会话发来的哪句（between.rs；0 不是）
    ask: u64,
    /// 用户（或能力）最近交来的原话：交付检查、派给子智能体的背景按它（子智能体交回的不算）
    request: String,
    /// 最近交话来的界面能答题（子智能体交回的那一轮照它：工具表不变）
    asks: bool,
    /// 也能填密钥
    keys: bool,
    /// 也会显示「接着做哪一块」（next.rs）
    offers: bool,
    /// 这一轮说了接着做哪一块、该不该另开一段做；用户没再说话，已经自己接着做了几轮
    next: Option<(String, bool)>,
    rounds: u32,
    /// 这件事断在半路、自己接着做过几回了（again.rs）
    cuts: u32,
    /// 正在干的这一轮是自己开的（next.rs、again.rs）
    unasked: bool,
    /// 正在干的这一轮交来的原话（sessions.list 报给后连上来的客户端）
    text: String,
    /// 说过的每一句的编号（Origin.once）；还没人问过是 None
    said: Option<Vec<String>>,
}

/// 这一句说过了吗。头一回问到这段会话时从存档里读（上一个大脑收下的也认得）；读存档慢，不占着大家的锁
pub fn said(session: &str, once: &str) -> bool {
    if once.is_empty() {
        return false;
    }
    if SESSIONS.lock().unwrap().get(session).is_none_or(|state| state.said.is_none()) {
        let history = Session::load(session).map(|stored| stored.history).unwrap_or_default();
        let kept = history.iter().flat_map(|entry| entry[SAID].as_array().into_iter().flatten()).filter_map(Value::as_str);
        let kept = kept.map(str::to_string).collect();
        SESSIONS.lock().unwrap().entry(session.to_string()).or_default().said.get_or_insert(kept);
    }
    SESSIONS.lock().unwrap().get(session).and_then(|state| state.said.as_ref()).is_some_and(|said| said.iter().any(|one| one == once))
}

/// 没留下来就完了的（没有模型、目录没了、钩子拦下）：不算说过
fn unsay(session: &str, input: &Input) {
    if let Some(said) = SESSIONS.lock().unwrap().get_mut(session).and_then(|state| state.said.as_mut()) {
        said.retain(|once| !input.said.contains(once));
    }
}

/// 这件事断在半路、自己接着做过几回了（派出去的子智能体一起记着）
pub fn cuts_of(session: &str) -> u32 {
    SESSIONS.lock().unwrap().get(session).map_or(0, |state| state.cuts)
}

/// 这个会话里最近交来的原话（子智能体交回的不算）
pub fn request_of(session: &str) -> String {
    SESSIONS.lock().unwrap().get(session).map(|state| state.request.clone()).unwrap_or_default()
}

/// 这一轮做完还能接着做哪一块（offer_next）；apart：跟这段会话无关，该另开一段
pub fn offer(session: &str, text: &str, apart: bool) {
    if let Some(state) = SESSIONS.lock().unwrap().get_mut(session) {
        state.next = Some((text.to_string(), apart));
    }
}

/// 后面还有没有话等着：补充的、排着的
fn queued(session: &str) -> bool {
    SESSIONS.lock().unwrap().get(session).is_some_and(|state| !state.interjections.is_empty() || !state.queue.is_empty())
}

/// 停在那儿等用户（批准、回答、密钥）时，他另外说了话：这句等着塞进这一轮，或者打断了它、马上带着这句重来。
/// 子智能体、别的会话交回的不算；点了停的，排着的话已经清掉了
pub fn spoke(session: &str) -> bool {
    let sessions = SESSIONS.lock().unwrap();
    let Some(state) = sessions.get(session) else { return false };
    let broke_in = state.queue.front().filter(|_| state.cancel.load(Ordering::Relaxed));
    state.interjections.iter().chain(broke_in).any(|input| input.origin.is_person())
}

static SESSIONS: LazyLock<Mutex<HashMap<String, State>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static LISTENERS: LazyLock<RwLock<Vec<(u64, Listener)>>> = LazyLock::new(|| RwLock::new(Vec::new()));
static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
/// 没指明会话的话交给它（终端开的会话、edith run 的主会话）
static FOCUS: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));

pub fn focus() -> String {
    FOCUS.lock().unwrap().clone()
}

pub fn set_focus(session: &str) {
    *FOCUS.lock().unwrap() = session.to_string();
}

pub fn listen(listener: impl Fn(&Envelope) + Send + Sync + 'static) -> u64 {
    let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
    LISTENERS.write().unwrap().push((id, Arc::new(listener)));
    id
}

pub fn unlisten(id: u64) {
    LISTENERS.write().unwrap().retain(|(existing, _)| *existing != id);
}

/// 正在干的一轮到现在的事件：半路连上来、半路打开的界面拿它补上前面的（sessions.get 的 live）
struct Live {
    turn: String,
    n: u64,
    events: Vec<Value>,
    /// 停下来等着用户的（approval、question 事件，waiting 的）
    waiting: Vec<Value>,
}

static LIVE: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 记下一件，回它是第几件。一块块的字合成一段（`until`：最后一块什么时候到的）
fn remember(session: &str, turn: &str, kind: &str, data: &Value) -> u64 {
    let mut all = LIVE.lock().unwrap();
    if kind == "turn.started" {
        all.insert(session.to_string(), Live { turn: turn.to_string(), n: 0, events: Vec::new(), waiting: Vec::new() });
    }
    if matches!(kind, "approval" | "question")
        && let Some(live) = all.get_mut(session).filter(|live| live.turn == turn)
    {
        live.waiting.retain(|one| one["type"] != kind || one["data"]["call"] != data["call"] || one["data"]["agent"] != data["agent"]);
        if data["waiting"] == true {
            live.waiting.push(json!({ "type": kind, "data": data }));
        }
        return 0;
    }
    // 动作进度、子智能体的说明不留：很多，过后也没用
    let kept = match kind {
        "turn.started" | "input" | "text" | "thinking" | "tool" | "result" | "external" => true,
        "notice" => data["call"].is_null() && data["agent"].is_null(),
        _ => false,
    };
    let Some(live) = all.get_mut(session).filter(|live| kept && live.turn == turn) else { return 0 };
    live.n += 1;
    let at = now_ms();
    if matches!(kind, "text" | "thinking")
        && let Some(last) = live.events.last_mut().filter(|last| last["type"] == kind)
        && let Value::String(text) = &mut last["data"]["text"]
    {
        text.push_str(data["text"].as_str().unwrap_or(""));
        last["until"] = json!(at);
    } else {
        live.events.push(json!({ "type": kind, "at": at, "data": data }));
    }
    live.n
}

/// 正在干的一轮到现在的事件（轮, {n, events}）；这一轮要存进历史了就没有
pub fn live(session: &str) -> Option<(String, Value)> {
    LIVE.lock().unwrap().get(session).map(|live| (live.turn.clone(), json!({ "n": live.n, "events": live.events })))
}

/// 正在干的一轮到现在的样子，连同在等用户什么（停下来等人时记进草稿）
pub fn standing(session: &str) -> Option<Value> {
    LIVE.lock().unwrap().get(session).map(|live| json!({ "n": live.n, "events": live.events, "waiting": live.waiting }))
}

/// 停下来等着用户的：要批准的、问用户的（界面、助手重启过，据此接着标、接着能答）
pub fn waiting(session: &str) -> Vec<Value> {
    LIVE.lock().unwrap().get(session).map(|live| live.waiting.clone()).unwrap_or_default()
}

/// 要存进历史了：先丢掉，历史和它不会同时有这一轮
fn forget(session: &str) {
    let live = LIVE.lock().unwrap().remove(session);
    live.iter().for_each(|live| again::expect(session, &live.waiting, false));
}

/// 一件件说的拿读的，给整份的（sessions.list、agents.list）拿写的：抄好了还没发出去，正好有一个做完，后到的那份就把「做完了」盖掉
static STEADY: RwLock<()> = RwLock::new(());
pub type Steady = RwLockWriteGuard<'static, ()>;

/// 要给整份了：拿着的时候没人说话，抄完、发出去了再放。读盘的先读好再拿；拿着的时候自己不能说话（emit）
pub fn steady() -> Steady {
    STEADY.write().unwrap()
}

/// 改和说要连着的（tell）：拿着它改、说
pub fn telling() -> RwLockReadGuard<'static, ()> {
    STEADY.read().unwrap()
}

/// 说一件事。那件事先改好了再来说：整份的可以早一点知道，不能比说过的还旧
pub fn emit(session: &str, turn: &str, kind: &'static str, data: Value) {
    let _steady = telling();
    tell(session, turn, kind, data);
}

/// 同 emit，已经拿着 telling 的（再拿一次，有人在等着给整份时会锁死）
pub fn tell(session: &str, turn: &str, kind: &'static str, data: Value) {
    let n = remember(session, turn, kind, &data);
    let envelope = Envelope { session: session.to_string(), turn: turn.to_string(), kind, data, n };
    // 先把收听者拿出来再调，调的时候不拿着锁（收听者里登记 / 退订也不会死锁）
    let listeners: Vec<Listener> = LISTENERS.read().unwrap().iter().map(|(_, listener)| listener.clone()).collect();
    for listener in listeners {
        listener(&envelope);
    }
}

/// 这段会话变了（多出来的、没了的、历史多了一句），告诉连着的界面
pub fn changed(session: &str, what: &str) {
    emit(session, "", crate::capabilities::CHANGED, json!({ "what": what, "by": "" }));
}

pub fn new_turn_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// 会话在干活吗；在干的是哪一轮
pub fn working(session: &str) -> Option<String> {
    SESSIONS.lock().unwrap().get(session).filter(|state| state.working).map(|state| state.turn.clone())
}

/// 交回来了、还没看的（子智能体的结果、别的会话的回话）
fn returned(session: &str) -> bool {
    let sessions = SESSIONS.lock().unwrap();
    sessions.get(session).is_some_and(|state| state.interjections.iter().chain(&state.queue).any(|input| input.origin.kind == "agent"))
}

/// 自己停下来了，事还没完：派出去的（子智能体、工作流、别的会话）还没都回来，回来了接着还有一轮。
/// 先看派出去的再看交回的：交回时是先放好再划掉
pub fn awaits(session: &str) -> bool {
    crate::team::busy(session) || crate::between::asking(session) || returned(session)
}

/// 这一轮说了接着做哪一块（另开一段做的是 true）、已经自己接着做了几轮
fn offered(session: &str) -> Option<((String, bool), u32)> {
    SESSIONS.lock().unwrap().get(session).and_then(|state| state.next.clone().map(|next| (next, state.rounds)))
}

/// 派出去的有一件了结了：都了结了、也没有再开一轮（用户把它们停了），说一声这件事到此为止
pub fn rested(session: &str) {
    if !awaits(session) && working(session).is_none() {
        emit(session, "", crate::capabilities::REST, json!({}));
    }
}

/// 真的在干活吗：刚说了做完、还在收尾的等它收完（界面一收到做完就来换分支、重发，不能回它「先停下」）
pub fn busy(session: &str) -> bool {
    for _ in 0..200 {
        let (working, over) = SESSIONS.lock().unwrap().get(session).map_or((false, false), |state| (state.working, state.over));
        if !(working && over) {
            return working;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    true
}

/// 收下了还没轮到的（子智能体交回的不算）：等着塞进这一轮的、排在后面的，各是 [{turn, text}]
pub fn waiting_words(session: &str) -> [Vec<Value>; 2] {
    let all = SESSIONS.lock().unwrap();
    let Some(state) = all.get(session) else { return Default::default() };
    let row = |input: &Input| (input.origin.kind != "agent").then(|| json!({ "turn": input.item, "text": input.text }));
    [state.interjections.iter().filter_map(row).collect(), state.queue.iter().filter_map(row).collect()]
}

/// 拿掉一句还没轮到的
pub fn dequeue(session: &str, item: &str) -> bool {
    let mut sessions = SESSIONS.lock().unwrap();
    let Some(state) = sessions.get_mut(session) else { return false };
    let taken = if let Some(at) = state.queue.iter().position(|input| input.item == item) {
        state.queue.remove(at)
    } else {
        state.interjections.iter().position(|input| input.item == item).map(|at| state.interjections.remove(at))
    };
    let Some(taken) = taken else { return false };
    let ask = taken.origin.between.ask;
    state.keep(session);
    drop(sessions);
    crate::between::dropped(session, ask);
    true
}

/// 在干的那一轮：(轮, 交来的原话)。说了做完的不算：界面收到做完马上来问，再答「在干」就没人告诉它停了
pub fn current(session: &str) -> Option<(String, String)> {
    SESSIONS.lock().unwrap().get(session).filter(|state| state.working && !state.over).map(|state| (state.turn.clone(), state.text.clone()))
}

/// 在干的那一轮不是谁说了话才开的：自己接着做下一块（空的）；断在半路、自己接着做的，用户当初要的是什么
pub fn unasked(session: &str) -> Option<String> {
    let all = SESSIONS.lock().unwrap();
    let state = all.get(session).filter(|state| state.working && state.unasked)?;
    Some(if state.cuts > 0 { state.request.clone() } else { String::new() })
}

/// 有会话在干活（含派出去的子智能体）
pub fn any_working() -> bool {
    let sessions: Vec<String> = {
        let all = SESSIONS.lock().unwrap();
        if all.values().any(|state| state.working) {
            return true;
        }
        all.keys().cloned().collect()
    };
    sessions.iter().any(|session| crate::team::busy(session))
}

/// 手上的活（含派出去的子智能体）都停在那儿等着——批准、回答、密钥、额度、网，都记着的，换一个大脑接着等（again.rs）；没活也算。
/// 还给的拿着时谁都等不到，拿着它退出就不会有做到一半的
pub fn only_waits() -> Option<crate::draft::Standing> {
    let standing = crate::draft::standing();
    let sessions: Vec<(String, bool)> = SESSIONS.lock().unwrap().iter().map(|(session, state)| (session.clone(), state.working)).collect();
    let still = |(session, working): &(String, bool)| {
        (!working || standing.contains(&crate::sessions::going(session))) && crate::team::only_waits(session, &standing)
    };
    sessions.iter().all(still).then_some(standing)
}

/// 停下这个会话正在干的一轮（派出去的子智能体、工作流也停）；没在干返回 None。没轮到的也不干了：用户说的几句还给叫停的那边
pub fn stop(session: &str) -> Option<Vec<String>> {
    let waited = awaits(session);
    crate::team::stop_session(session);
    let mut sessions = SESSIONS.lock().unwrap();
    let Some(state) = sessions.get_mut(session).filter(|state| state.working) else {
        drop(sessions);
        crate::between::stopped(session, 0);
        // 只在等别的会话回话的：不等了，现在就到此为止
        if waited {
            rested(session);
        }
        return None;
    };
    let waiting = std::mem::take(&mut state.interjections).into_iter().chain(std::mem::take(&mut state.queue));
    let unsaid = waiting.filter(|input| !["agent", "session"].contains(&input.origin.kind.as_str()) && input.origin.is_user());
    let unsaid = unsaid.map(|input| input.text).collect();
    state.starting = None;
    state.keep(session);
    let running = state.ask;
    state.cancel.store(true, Ordering::Relaxed);
    drop(sessions);
    crate::between::stopped(session, running);
    Some(unsaid)
}

/// 交一段话给大脑。turn：调用方先定好的轮 id（能力要先登记自己等哪一轮；补充进正在干的那轮时不用它）。
/// 返回怎么处理的、算在哪一轮（只记下的没有轮）
pub fn submit(
    session: &str,
    text: &str,
    origin: Origin,
    urgency: Urgency,
    turn: Option<String>,
) -> Result<(Disposition, Option<String>), String> {
    let mut turn = turn;
    let mut new_turn_id = move || turn.take().unwrap_or_else(new_turn_id);
    let text = text.trim();
    if text.is_empty() {
        return Err("text 是空的".into());
    }
    // 命令自己是一件事：正在干时排到后面，不塞进这一轮
    let urgency = if urgency == Urgency::Interject && origin.commands && crate::commands::known(text) { Urgency::Queue } else { urgency };
    let mut origin = origin;
    // 用户的会话（助手自己想事的那段不算，它带着 toolRounds）聊过就定在一个模型上
    if origin.kind == "user" && origin.prefs.tool_rounds.is_none() && origin.prefs.engine.is_none() {
        origin.prefs.engine = crate::desk::settled_engine(session);
    }
    if origin.kind != "agent" {
        origin.prefs.chosen = Some(Arc::new(crate::desk::chosen_prefs(session)));
    }
    // 说过没说过、记成说过了，中间不能放开锁：同一句两边一起来只收一遍
    let repeated = || Ok((Disposition::Repeated, None));
    if said(session, &origin.once) {
        return repeated();
    }
    let mut sessions = SESSIONS.lock().unwrap();
    let state = sessions.entry(session.to_string()).or_default();
    // 手上正是那段会话交的事：补充进去；在忙别的：排着
    let urgency = match origin.between.ask {
        0 => urgency,
        ask if state.working && crate::between::same(ask, state.ask) => Urgency::Interject,
        _ => Urgency::Queue,
    };
    if !state.working && !crate::sessions::exists(session) {
        return Err(format!("没有会话 {session}"));
    }
    if !origin.once.is_empty() {
        let said = state.said.get_or_insert_default();
        if said.contains(&origin.once) {
            return repeated();
        }
        said.push(origin.once.clone());
    }
    if origin.kind != "agent" && urgency != Urgency::Note {
        state.request = plain(&origin, text).to_string();
        state.rounds = 0;
    }
    if urgency == Urgency::Note {
        let note = origin.wrap("edith.note", text);
        if state.working {
            state.notes.push(note);
            state.keep(session);
        } else {
            // 闲着：直接记进存档（拿着锁，不会和刚开始的一轮抢着读写）
            let mut stored = Session::load(session).ok_or_else(|| format!("没有会话 {session}"))?;
            stored.history.push(json!({ "role": "user", "content": note }));
            stored.save()?;
        }
        return Ok((Disposition::Noted, None));
    }
    // 权限和正在干的这一轮不一样：补充不塞进去（塞进去就借了这一轮的工具），打断只有全权的能（不许停下别人的活），都改成排队
    let urgency = match urgency {
        Urgency::Interject if state.working && origin.tools != state.tools => Urgency::Queue,
        Urgency::Interrupt if state.working && origin.tools != crate::permissions::Tools::All => Urgency::Queue,
        other => other,
    };
    if !state.working {
        let input = Input::new(text.to_string(), origin.now(session), new_turn_id(), false);
        let turn = input.turn.clone();
        state.tools = input.origin.tools.clone();
        state.ask = input.origin.between.ask;
        (state.working, state.over) = (true, false);
        (state.turn, state.text) = (turn.clone(), text.to_string());
        state.cancel = Arc::new(AtomicBool::new(false));
        // 先记下再答应「收下了」
        state.starting = Some(input.clone());
        state.keep(session);
        let session = session.to_string();
        std::thread::spawn(move || work(session, input, None));
        return Ok((Disposition::Started, Some(turn)));
    }
    let taken = match urgency {
        Urgency::Interrupt => {
            let input = Input::new(text.to_string(), origin, new_turn_id(), false);
            let turn = input.turn.clone();
            state.queue.push_front(input);
            state.cancel.store(true, Ordering::Relaxed);
            (Disposition::Interrupted, Some(turn))
        }
        Urgency::Interject => {
            state.interjections.push(Input::new(text.to_string(), origin, state.turn.clone(), true));
            (Disposition::Interjected, Some(state.turn.clone()))
        }
        _ => {
            let input = Input::new(text.to_string(), origin, new_turn_id(), false);
            let turn = input.turn.clone();
            state.queue.push_back(input);
            (Disposition::Queued, Some(turn))
        }
    };
    state.keep(session);
    Ok(taken)
}

/// 这一轮写进草稿了，或者没做成：不算还没开始的了
fn started(session: &str) {
    if let Some(state) = SESSIONS.lock().unwrap().get_mut(session)
        && state.starting.take().is_some()
    {
        state.keep(session);
    }
}

/// 一个会话的活：一轮接一轮，直到没有排着的。again：头一轮是上一个大脑停在那儿等人的，接着做
fn work(session_id: String, first: Input, mut again: Option<again::Again>) {
    let mut input = first;
    let mut cancel = SESSIONS.lock().unwrap().entry(session_id.clone()).or_default().begin(&input);
    loop {
        let turn = input.turn.clone();
        let again = again.take();
        if again.is_none() {
            let mut data = json!({ "text": input.text, "origin": input.origin.to_json() });
            if let Some(request) = unasked(&session_id).filter(|request| !request.is_empty()) {
                data["request"] = json!(request);
            }
            emit(&session_id, &turn, "turn.started", data);
        }
        let mut done = crate::home::guarded(|| run_turn(&session_id, &input, &cancel, again))
            .unwrap_or_else(|message| json!({ "answer": "", "stopped": false, "error": message }));
        forget(&session_id);
        started(&session_id);
        if let Some(state) = SESSIONS.lock().unwrap().get_mut(&session_id) {
            state.over = true;
        }
        // 派出去的还没回来、回来了还没看：接着还有一轮。用户停下的不算：派出去的也跟着停了
        let more = crate::team::busy(&session_id) || returned(&session_id);
        let waits = done["stopped"] != true && (more || crate::between::asking(&session_id));
        // 说了还能接着做哪一块：开着「自动继续」的不等人点，自己开下一轮
        let mut goes_on = None;
        if let Some(((next, apart), rounds)) = offered(&session_id).filter(|_| done["stopped"] != true && done["error"].is_null() && !waits)
        {
            done["next"] = json!(next);
            if apart {
                done["apart"] = json!(true);
            }
            let origin = input.origin.now(&session_id);
            goes_on = (!apart && crate::next::goes_on(rounds, &origin.prefs)).then(|| {
                Input::new(
                    next,
                    Origin { kind: crate::next::KIND.into(), between: Default::default(), once: String::new(), ..origin },
                    new_turn_id(),
                    false,
                )
            });
        }
        if waits || goes_on.is_some() {
            done["more"] = json!(true);
        }
        emit(&session_id, &turn, "done", done.clone());
        crate::between::finished(&session_id, input.origin.between.ask, &done, more);
        // 下一轮：没塞进去的补充（这一轮直接答完了）先，再是排着的。取出来就算在干它了（begin），中间不能像是闲着
        let mut sessions = SESSIONS.lock().unwrap();
        let state = sessions.entry(session_id.clone()).or_default();
        state.cancel = Arc::new(AtomicBool::new(false));
        if !state.interjections.is_empty() {
            let leftovers: Vec<Input> = std::mem::take(&mut state.interjections);
            let mut origin = leftovers[0].origin.now(&session_id);
            leftovers[1..].iter().for_each(|item| origin.join(&item.origin));
            leftovers[1..].iter().for_each(|item| crate::between::joined(item.origin.between.ask));
            let text = leftovers.iter().map(|item| item.text.as_str()).collect::<Vec<_>>().join("\n\n");
            input = Input::new(text, origin, new_turn_id(), true);
            input.said = leftovers.into_iter().flat_map(|item| item.said).collect();
            state.starting = Some(input.clone());
            state.keep(&session_id);
            cancel = state.begin(&input);
            continue;
        }
        match state.queue.pop_front() {
            // 排着的几段都是子智能体交回的：并成一轮验收（不然每段各开一轮，整段上下文发好几遍）
            Some(mut next) if next.origin.kind == "agent" => {
                while state
                    .queue
                    .front()
                    .is_some_and(|following| following.origin.kind == "agent" && following.origin.tools == next.origin.tools)
                {
                    let following = state.queue.pop_front().unwrap();
                    next.origin.between.hops = next.origin.between.hops.max(following.origin.between.hops);
                    next.origin.join(&following.origin);
                    next.text = format!("{}\n\n{}", next.text, following.text);
                }
                input = next;
            }
            Some(next) => input = next,
            // 用户没排着别的话
            None if goes_on.is_some() => input = goes_on.unwrap(),
            None => {
                state.working = false;
                state.turn.clear();
                drop(sessions);
                // 收着尾的这一下派出去的正好了结了、也没有再开一轮：那边看着还在干活，没说，这里补上
                if waits {
                    rested(&session_id);
                }
                return;
            }
        }
        // 排着时用户改选了模型、思考、工作方式：照现在选着的（同 Friday）
        input.origin = input.origin.now(&session_id);
        state.starting = Some(input.clone());
        state.keep(&session_id);
        cancel = state.begin(&input);
    }
}

/// 这段会话在哪个目录里干活。目录没了（改名、删掉、盘拔了）就不干：以前悄悄换到家目录，命令和写的文件全落在那里。
/// 工作目录里面的一个（删掉的 worktree、子目录）退到工作目录；没记过目录的在家目录
pub fn place(cwd: &str) -> Result<PathBuf, String> {
    let (at, workspace) = (PathBuf::from(cwd), crate::home::workspace());
    if at.is_dir() {
        return Ok(at);
    }
    if cwd.is_empty() {
        return Ok(crate::home::user_home());
    }
    if at.starts_with(&workspace) && workspace.is_dir() {
        return Ok(workspace);
    }
    Err(format!("工作目录找不到了：{cwd}（改名、删了，或者盘没接上）。放回原处再发一次就接着干"))
}

fn run_turn(session_id: &str, input: &Input, cancel: &Arc<AtomicBool>, again: Option<again::Again>) -> Value {
    let failed = |message: String| {
        unsay(session_id, input);
        json!({ "answer": "", "stopped": false, "error": message })
    };
    let Some(mut session) = Session::load(session_id) else { return failed(format!("没有会话 {session_id}")) };
    // 标题用原话（交给模型的那段带着来源说明）
    if session.title.is_empty() {
        session.title = crate::between::untagged(plain(&input.origin, &input.text)).replace('\n', " ").chars().take(40).collect();
        // 先存一下：别的目录里列会话的（sessions.elsewhere）读的是存档，不然头一轮做完之前没名字
        let _ = session.save();
    }
    let cwd = match place(&session.cwd) {
        Ok(cwd) => cwd,
        Err(message) => return failed(message),
    };
    crate::capabilities::settle(cancel);
    let (again, paused) = again.unzip();
    let paused = paused.as_ref();
    // 打的是命令、技能：交给模型的是展开的，存档里另外记着原来打的
    let mut prefs = input.origin.prefs.clone();
    let expanded = if input.origin.commands && !input.interjected && paused.is_none() {
        crate::commands::expand(&input.text, &cwd, prefs.mode.as_deref(), cancel).map(|mut command| {
            command.text = crate::secrets::take(&command.text, "命令里带的内容").0;
            command
        })
    } else {
        None
    };
    if let Some(engine) = expanded.as_ref().and_then(|command| command.engine.clone()) {
        prefs.engine = Some(engine);
    }
    let (mut model, instead) = match Model::load_engine(prefs.engine.as_deref()) {
        Ok(model) => crate::standin::instead(model),
        Err(message) => return failed(message),
    };
    // v2.86 存档里是原样的历史：每轮开头成批整理较早的部分怎么交给模型（folds.rs），照标记拼出这一轮的那份
    let echoes = crate::folds::echoes_reasoning(&model.base_url, &model.model);
    let change = crate::folds::fold(&session.history, &mut session.folds, echoes);
    let turn_number = crate::folds::next_turn(&session.history);
    let pending = Arc::new(Mutex::new(Vec::<Value>::new()));
    let said = expanded.as_ref().map_or(&input.text, |command| &command.text);
    let (asks, keys, offers) = {
        let mut sessions = SESSIONS.lock().unwrap();
        let state = sessions.entry(session_id.to_string()).or_default();
        if let Some(paused) = paused {
            let given = |key: &str| paused.about[key] == true;
            (state.asks, state.keys, state.offers) = (given("asks"), given("keys"), given("offers"));
        } else if !["agent", crate::next::KIND].contains(&input.origin.kind.as_str()) {
            // 别的会话发来的：照发话那边的界面
            let between = &input.origin.between;
            state.asks = between.asks || crate::capabilities::can_answer(&input.origin.capability);
            state.keys = between.keys || crate::capabilities::can_fill(&input.origin.capability);
            state.offers = input.origin.kind != "session" && crate::capabilities::can_offer(&input.origin.capability);
            if expanded.is_some() {
                state.request = said.to_string();
            }
        }
        (state.asks, state.keys, state.offers)
    };
    let mut prior = brain::calls_with_folds(&session.history, &session.folds);
    match paused {
        Some(paused) => prior.extend(paused.messages.iter().filter_map(crate::between::wanted)),
        None => prior.extend(crate::between::wanted(&json!({ "role": "user", "content": said }))),
    }
    // 这一轮第一条用户消息上记的
    let mut first = json!({ crate::folds::TURN: turn_number, AT: now_ms() });
    if expanded.is_some() {
        first[TYPED] = json!(input.text);
    }
    if !input.said.is_empty() {
        first[SAID] = json!(input.said);
    }
    if let Some(paused) = paused {
        first = paused.first.clone();
    }
    let grants = match paused {
        Some(paused) => crate::commands::Grant::unpack(&paused.about["grants"]),
        None => expanded.as_ref().map(|command| command.grants.clone()).unwrap_or_default(),
    };
    let draft = again.or_else(|| {
        let about = if again::able(&session, input) {
            let mut about = SESSIONS.lock().unwrap().get(session_id).map(State::about).unwrap_or_else(|| json!({}));
            // 命令自己定了模型的，记的是它定的
            let input = Input { origin: Origin { prefs: prefs.clone(), ..input.origin.clone() }, ..input.clone() };
            about["input"] = input.pack();
            about["grants"] = grants.iter().map(|grant| grant.pack()).collect();
            about
        } else {
            Value::Null
        };
        crate::draft::Draft::begin(crate::sessions::going(session_id), session.history.len(), first.clone(), about)
    });
    let draft = draft.map(Arc::new);
    let context = brain::Context {
        session: session_id.to_string(),
        prefs,
        turn: input.turn.clone(),
        tools: input.origin.tools.clone(),
        origin: input.origin.capability.clone(),
        asks,
        keys,
        offers,
        cancel: Some(cancel.clone()),
        me: None,
        instructions: session.instructions.clone(),
        history_turn: Some(turn_number),
        prior_calls: Some(Arc::new(prior)),
        pending: Some(pending.clone()),
        draft: draft.clone(),
        hops: input.origin.between.hops,
        cause: crate::between::cause(session_id, &input.origin),
        grants,
    };
    let mut recorder = crate::checks::Recorder::default();
    let mut text = stamped(&input.origin, input.origin.wrap(if input.interjected { "edith.interjection" } else { "edith.input" }, said));
    if input.broken {
        text = format!("{text}\n\n{}", again::BROKEN);
    }
    if input.cuts > 0 {
        text = stamped(&input.origin, format!("{}\n{}", again::CUT, input.text));
    }
    // 用户发消息时的钩子（能力管的 UserPromptSubmit，Friday 的 hooks.json）：拦下就不交给模型；补的上下文接在这段后面
    if paused.is_none()
        && !["agent", crate::next::KIND].contains(&input.origin.kind.as_str())
        && crate::capabilities::has_hook("UserPromptSubmit")
    {
        let fields = json!({ "session_id": session_id, "turn": input.turn, "cwd": cwd.to_string_lossy(), "prompt": plain(&input.origin, &input.text),
            "memories": crate::memory::given() });
        let outcome = crate::capabilities::run_hook("UserPromptSubmit", fields);
        if outcome.block || outcome.permission.as_deref() == Some("deny") {
            if let Some(draft) = &draft {
                draft.done();
            }
            return failed(format!("用户配的钩子拦下了这条消息，没有发给智能体：{}", outcome.reason));
        }
        if !outcome.context.is_empty() {
            let note = prompts::text("hooks.prompt", &[("context".to_string(), outcome.context.join("\n"))].into_iter().collect(), None);
            text = format!("{text}\n\n{note}");
        }
    }
    // 交给模型之前先写下来：从这里起断了的，照断在半路的算
    if let Some(draft) = draft.as_ref().filter(|_| paused.is_none()) {
        draft.keep(0, &[brain::said(&text, &input.origin.images)]);
    }
    started(session_id);
    // Claude Code 的智能体跑的工具（只显示）：这一轮记下来，存进回答那条消息的 x_edith_tools（id、name、input、status、output、
    // offset = 它出现时这一轮已经写了多少字，网关按它插回文字中间）；同一个 id 后来的状态盖前面的
    let externals: Mutex<Vec<Value>> = Mutex::new(Vec::new());
    let written = std::sync::atomic::AtomicUsize::new(0);
    let mut steps: Vec<Value> = Vec::new();
    if let Some(paused) = paused {
        again::replay(&paused.events, &mut recorder, &mut steps);
        written.store(again::written(&paused.events), Ordering::Relaxed);
    }
    let (recorder, steps) = (Mutex::new(recorder), Mutex::new(steps));
    let stats: Mutex<Option<Value>> = Mutex::new(paused.map(|paused| paused.stats.clone()).filter(Value::is_object));
    // 接着等的，说过的不再说
    let told = |text: &str| paused.is_some_and(|paused| paused.events.iter().any(|event| event["data"]["text"] == text));
    // 在等额度：恢复的时间没怎么变就算说过了（字里写着「还有几分钟」，总在变）
    let at = |text: &str| chrono::DateTime::parse_from_rfc3339(text).ok();
    let same = |quota: &Value, kind: &str, resume_at: &str| {
        let apart = at(quota["resumeAt"].as_str().unwrap_or("")).zip(at(resume_at)).map(|(old, new)| (new - old).num_minutes().abs());
        quota["kind"] == kind && apart.is_some_and(|minutes| minutes < 5)
    };
    let waited = |kind: &str, resume_at: &str| {
        paused.is_some_and(|paused| match kind {
            // 等网、等服务缓过来没有「等到几点」：停下时正说着就算
            "network" | "busy" => paused.events.last().is_some_and(|event| event["data"]["quota"]["kind"] == kind),
            _ => paused.events.iter().any(|event| same(&event["data"]["quota"], kind, resume_at)),
        })
    };
    let mut on_event = |mut event: Event| {
        if matches!(&event, Event::Quota { kind, resume_at, .. } if waited(kind, resume_at)) {
            return;
        }
        if let Event::Stats(last) = &mut event {
            let before = stats.lock().unwrap().take();
            last["turn"] = whole_turn(before.as_ref().map_or(&Value::Null, |stats| &stats["turn"]), last);
        }
        recorder.lock().unwrap().on(&event);
        step(&mut steps.lock().unwrap(), &event);
        if let (Some(draft), Event::Result { id, .. }) = (&draft, &event)
            && let Some(done) = steps.lock().unwrap().iter().rev().find(|step| step["call"] == json!(id))
        {
            draft.step(done);
        }
        match &event {
            Event::Text(text) => {
                written.fetch_add(text.chars().count(), Ordering::Relaxed);
                if let Some(draft) = &draft {
                    draft.text(text);
                }
            }
            Event::External { id, name, input, status, output } => {
                let mut list = externals.lock().unwrap();
                if let Some(existing) = list.iter_mut().find(|item| item["id"] == json!(id)) {
                    existing["status"] = json!(status);
                    if let Some(output) = output {
                        existing["output"] = json!(output);
                    }
                } else {
                    list.push(json!({
                        "id": id, "name": name, "input": input, "status": status, "output": output,
                        "offset": written.load(Ordering::Relaxed),
                    }));
                }
            }
            Event::Stats(last) => {
                *stats.lock().unwrap() = Some(last.clone());
                if let Some(draft) = &draft {
                    draft.stats(last);
                }
            }
            _ => {}
        }
        let (kind, data) = event_json(&event);
        emit(session_id, &input.turn, kind, data);
    };
    // 塞进这一轮的几句是哪几句：和开头那句的一起记在第一条上
    let joined: Mutex<Vec<String>> = Mutex::new(paused.map(|paused| paused.said.clone()).unwrap_or_default());
    // 工具跑完、下一段请求之前：把等着的补充塞进去
    let mut interject = || {
        let taken: Vec<Input> = {
            let mut sessions = SESSIONS.lock().unwrap();
            sessions
                .get_mut(session_id)
                .map(|state| {
                    let taken = std::mem::take(&mut state.interjections);
                    if !taken.is_empty() {
                        state.keep(session_id);
                    }
                    taken
                })
                .unwrap_or_default()
        };
        // 一条条塞进去的那一刻告诉界面（Friday 网关把它当一条用户消息接在这一轮里）
        for item in &taken {
            crate::between::joined(item.origin.between.ask);
            emit(session_id, &input.turn, "input", json!({ "text": item.text, "origin": item.origin.to_json() }));
        }
        let said: Vec<String> = taken.iter().flat_map(|item| item.said.clone()).collect();
        if let Some(draft) = &draft {
            draft.said(&said);
        }
        joined.lock().unwrap().extend(said);
        taken.iter().map(|item| stamped(&item.origin, item.origin.wrap("edith.interjection", &item.text))).collect::<Vec<_>>()
    };
    for text in [(!change.is_empty()).then(|| change.notice()), instead].into_iter().flatten().filter(|text| !told(text)) {
        emit(session_id, &input.turn, "notice", json!({ "text": text }));
    }
    let history = crate::folds::render(&session.history, &session.folds, echoes);
    let mut turn = match paused {
        Some(paused) => {
            let held = (&paused.calls[..], &paused.images[..]);
            brain::carry_on(&model, history, paused.messages.clone(), held, &cwd, cancel, &context, &mut on_event, &mut interject)
        }
        None => brain::run(&model, history, &text, &input.origin.images, &cwd, cancel, &context, &mut on_event, &mut interject),
    };
    pending.lock().unwrap().extend(turn.appended.iter().cloned());
    // 交付检查（checks.rs）：写完没验证、交的是方案、只说了下一步、问要不要修——追一条提醒接着做，每种最多一次
    let request = request_of(session_id);
    let delegates = context.tools.allows("delegate_task", false);
    let mut checked = std::collections::HashSet::new();
    // 计划模式交的就是计划：不追「只交了方案」这类提醒（同 Friday）。Claude Code 的模型不追：活是它自己的智能体干的，
    // 它停下来问权限时那句「回复『允许』…」又像在把事交回给用户——追的提醒会被桥当成用户说的下一句（同 Friday）
    while !brain::is_agent_power(&turn.model)
        && !turn.stopped
        && turn.error.is_none()
        && !cancel.load(Ordering::Relaxed)
        && !context.prefs.plan()
    {
        let followup = crate::checks::main_followup(&request, &recorder.lock().unwrap().blocks, delegates, &checked);
        let Some(followup) = followup else { break };
        checked.insert(followup.kind);
        emit(session_id, &input.turn, "notice", json!({ "text": followup.notice }));
        let previous = turn.answer.clone();
        model = turn.model;
        turn = brain::run(&model, turn.history, &followup.prompt, &[], &cwd, cancel, &context, &mut on_event, &mut interject);
        pending.lock().unwrap().extend(turn.appended.iter().cloned());
        if turn.answer.trim().is_empty() {
            turn.answer = previous;
        }
    }
    // 一轮结束时的钩子（能力管的 Stop）：不让停就把它说的当一条用户消息接着做，最多 3 次（同 Friday）
    for round in 0..3 {
        if brain::is_agent_power(&turn.model)
            || turn.stopped
            || turn.error.is_some()
            || cancel.load(Ordering::Relaxed)
            || !crate::capabilities::has_hook("Stop")
        {
            break;
        }
        let fields = json!({
            "session_id": session_id,
            "turn": input.turn,
            "cwd": cwd.to_string_lossy(),
            "stop_hook_active": round > 0,
            "last_assistant_message": turn.answer,
        });
        let outcome = crate::capabilities::run_hook("Stop", fields);
        if !outcome.block {
            break;
        }
        let first = outcome.reason.lines().next().unwrap_or("").to_string();
        emit(session_id, &input.turn, "notice", json!({ "text": format!("一轮结束的钩子让智能体接着做：{first}") }));
        let prompt = prompts::text("hooks.stop", &[("reason".to_string(), outcome.reason)].into_iter().collect(), None);
        let previous = turn.answer.clone();
        model = turn.model;
        turn = brain::run(&model, turn.history, &prompt, &[], &cwd, cancel, &context, &mut on_event, &mut interject);
        pending.lock().unwrap().extend(turn.appended.iter().cloned());
        if turn.answer.trim().is_empty() {
            turn.answer = previous;
        }
    }
    // 话里说了还能接着做、却没出卡片的：单独问一句是哪一块（next.rs）。用户已经说了下一句的不问
    let mut next = Value::Null;
    if !brain::is_agent_power(&turn.model)
        && !turn.stopped
        && turn.error.is_none()
        && !awaits(session_id)
        && !queued(session_id)
        && offered(session_id).is_none()
        && let Some(given) = crate::next::ask(&turn, &cwd, cancel, &context, &mut on_event)
    {
        // 界面和平时一样看到它用了这个工具（不经 on_event：历史里没有这次调用，步骤里也就不记）
        let id = uuid::Uuid::new_v4().to_string();
        let name = crate::next::NAME.to_string();
        for event in [
            Event::Tool { id: id.clone(), name: name.clone(), arguments: given.clone() },
            Event::Result { id, name, ok: true, text: String::new(), lines: None, media: Vec::new() },
        ] {
            let (kind, data) = event_json(&event);
            emit(session_id, &input.turn, kind, data);
        }
        next = given;
    }
    // 存原样的：这一轮接上的全部（第一条是用户交来的那条，记上第几轮）
    let mut appended = std::mem::take(&mut *pending.lock().unwrap());
    if let Some(message) = appended.first_mut().filter(|message| message["role"] == "user") {
        for (key, value) in first.as_object().into_iter().flatten() {
            message[key] = value.clone();
        }
        let said: Vec<String> = input.said.iter().chain(joined.lock().unwrap().iter()).cloned().collect();
        if !said.is_empty() {
            message[SAID] = json!(said);
        }
    }
    // Claude Code 的工具活动记在这一轮最后那条回答上（x_ 开头的键存着、发给模型前去掉）
    let externals = std::mem::take(&mut *externals.lock().unwrap());
    if !externals.is_empty()
        && let Some(answer) = appended.iter_mut().rev().find(|message| message["role"] == "assistant")
    {
        answer[EXTERNAL_TOOLS] = json!(externals);
    }
    // 每一步什么时候做的、做了多久（界面画时间线；没做完就停下、出错的也记一笔）
    let mut steps = std::mem::take(&mut *steps.lock().unwrap());
    if turn.stopped || turn.error.is_some() {
        steps.push(json!({ "type": "end", "at": now_ms(), "stopped": turn.stopped, "error": turn.error }));
        if let Some(fault) = turn.fault.as_ref().filter(|_| turn.error.is_some()) {
            steps.last_mut().unwrap()["fault"] = fault.clone();
        }
    }
    if let Some(stats) = stats.lock().unwrap().take()
        && let Some(answer) = appended.iter_mut().rev().find(|message| message["role"] == "assistant")
    {
        answer[STATS] = stats;
    }
    if next.is_object()
        && let Some(answer) = appended.iter_mut().rev().find(|message| message["role"] == "assistant")
    {
        answer[NEXT] = next;
    }
    close(&mut appended, steps);
    let start = session.history.len();
    session.history.extend(appended);
    // 旁注存好了才从单子上划掉
    let mut sessions = SESSIONS.lock().unwrap();
    let notes = sessions.get_mut(session_id).map(|state| std::mem::take(&mut state.notes)).unwrap_or_default();
    let noted = !notes.is_empty();
    session.history.extend(notes.into_iter().map(|note| json!({ "role": "user", "content": note })));
    forget(session_id);
    let saved = session.save().err().map(|error| {
        session.keep();
        format!("这一轮还没存下来：{error}。先在内存里留着，弄好以后再说一句就补上")
    });
    if let Some(draft) = draft.filter(|_| saved.is_none()) {
        draft.done();
    }
    if let Some(state) = sessions.get(session_id).filter(|_| noted) {
        state.keep(session_id);
    }
    drop(sessions);
    let mut done = json!({ "answer": turn.answer, "stopped": turn.stopped, "error": turn.error.or(saved), "start": start });
    if let Some(fault) = turn.fault.filter(|_| !done["error"].is_null()) {
        done["fault"] = fault;
    }
    done
}

/// 每一步记在这一轮最后那条回答上；一个字都没回的（出错、中途没了）记在用户那条上
pub fn close(appended: &mut [Value], steps: Vec<Value>) {
    let at = appended.iter().rposition(|message| message["role"] == "assistant").unwrap_or(0);
    if !steps.is_empty()
        && let Some(message) = appended.get_mut(at)
    {
        message[STEPS] = json!(steps);
    }
}

/// 回答那条消息上记的 Claude Code 工具活动（[{id, name, input, status, output, offset}]；网关画成只显示的工具行）
pub const EXTERNAL_TOOLS: &str = "x_edith_tools";
/// 一轮的第一条用户消息上记的：什么时候开始的（Unix 毫秒）
pub const AT: &str = "x_edith_at";
/// 一轮最后那条回答上记的每一步：[{type: text / thinking / tool / end, at, ms, call?, ok?, lines?, stopped?, error?}]
pub const STEPS: &str = "x_edith_steps";
/// 同一条回答上记的最后一次请求的用量（stats 事件的内容，`turn` 是这一轮各段请求加起来的）：重新打开会话时界面还看得到上下文用了多少、这一轮多快
pub const STATS: &str = "x_edith_stats";
/// 同一条回答上记的：交付完单独问出来的「可以接着做」（offer_next 的参数）
pub const NEXT: &str = "x_edith_next";

/// 这一轮（子智能体是它从头）到现在各段请求加起来（stats 里的 `turn`）。waits：等首个 token 的时间分得出来的有几段（没真正流式输出的分不出）
pub fn whole_turn(before: &Value, last: &Value) -> Value {
    let count = |key: &str| before[key].as_i64().unwrap_or(0) + last[key].as_i64().unwrap_or(0);
    let seconds = |key: &str| before[key].as_f64().unwrap_or(0.0) + last[key].as_f64().unwrap_or(0.0);
    json!({
        "model": last["model"],
        "requests": before["requests"].as_i64().unwrap_or(0) + 1,
        "promptTokens": count("promptTokens"),
        "generatedTokens": count("generatedTokens"),
        "cachedTokens": count("cachedTokens"),
        "promptTime": seconds("promptTime"),
        "generateTime": seconds("generateTime"),
        "waits": before["waits"].as_i64().unwrap_or(0) + i64::from(last["promptTime"].as_f64().unwrap_or(0.0) > 0.0),
    })
}

/// 一轮的第一条用户消息上记的：这一轮听到的几句的编号（Origin.once），断开了又来一遍的靠它认
pub const SAID: &str = "x_edith_said";

/// 打的是「/命令」时用户那条上记的原话（content 是展开的）
pub const TYPED: &str = "x_edith_typed";

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 一个事件记进这一轮的步骤：同一种的字接在一起算一步，工具从开始到出结果
fn step(steps: &mut Vec<Value>, event: &Event) {
    let now = now_ms();
    let lasted = |step: &Value| json!(now - step["at"].as_i64().unwrap_or(now));
    match event {
        Event::Text(_) | Event::Thinking(_) => {
            let kind = if matches!(event, Event::Text(_)) { "text" } else { "thinking" };
            match steps.last_mut() {
                Some(last) if last["type"] == kind => last["ms"] = lasted(last),
                _ => steps.push(json!({ "type": kind, "at": now, "ms": 0 })),
            }
        }
        Event::Tool { id, .. } => steps.push(json!({ "type": "tool", "call": id, "at": now })),
        Event::Result { id, ok, lines, media, .. } => {
            if let Some(tool) = steps.iter_mut().rev().find(|step| step["type"] == "tool" && step["call"] == json!(id)) {
                tool["ms"] = lasted(tool);
                tool["ok"] = json!(ok);
                if let Some([added, removed]) = lines {
                    tool["lines"] = json!({ "added": added, "removed": removed });
                }
                if !media.is_empty() {
                    tool["media"] = json!(media);
                }
            }
        }
        _ => {}
    }
}

pub fn event_json(event: &Event) -> (&'static str, Value) {
    match event {
        Event::Text(text) => ("text", json!({ "text": text })),
        Event::Thinking(text) => ("thinking", json!({ "text": text })),
        Event::Tool { id, name, arguments } => ("tool", json!({ "id": id, "name": name, "arguments": arguments })),
        Event::Result { id, name, ok, text, lines, media } => {
            let mut data = json!({ "id": id, "name": name, "ok": ok, "text": text });
            if let Some([added, removed]) = lines {
                data["lines"] = json!({ "added": added, "removed": removed });
            }
            if !media.is_empty() {
                data["media"] = json!(media);
            }
            ("result", data)
        }
        Event::Stats(stats) => ("stats", stats.clone()),
        Event::Notice(text) => ("notice", json!({ "text": text })),
        Event::Quota { text, kind, resume_at } => ("notice", json!({ "text": text, "quota": { "kind": kind, "resumeAt": resume_at } })),
        Event::External { id, name, input, status, output } => {
            let mut data = json!({ "id": id, "name": name, "input": input, "status": status });
            if let Some(output) = output {
                data["output"] = json!(output);
            }
            ("external", data)
        }
    }
}

/// 交一段话、等它那一轮做完（ask）：先登记收听再交，免得做得太快错过结果。返回怎么处理的、哪一轮、done 的内容
pub fn ask(
    session: &str,
    text: &str,
    origin: Origin,
    urgency: Urgency,
    turn: Option<String>,
) -> Result<(Disposition, Option<String>, Value), String> {
    let (sender, receiver) = std::sync::mpsc::channel::<(String, Value)>();
    let sender = Mutex::new(sender);
    let id = listen(move |envelope| {
        if envelope.kind == "done" {
            let _ = sender.lock().unwrap().send((envelope.turn.clone(), envelope.data.clone()));
        }
    });
    let submitted = submit(session, text, origin, urgency, turn);
    let (disposition, turn) = match submitted {
        Ok(result) => result,
        Err(message) => {
            unlisten(id);
            return Err(message);
        }
    };
    let Some(wanted) = turn.clone() else {
        unlisten(id);
        return Ok((disposition, None, json!({ "answer": "", "stopped": false, "error": null })));
    };
    let value = loop {
        match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok((done_turn, value)) if done_turn == wanted => break value,
            Ok(_) => {}
            // 不在干了：也可能是正看着的这一下做完的（先说做完再换下一轮，那句已经到了）
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !pending(&wanted) => {
                let late = receiver.try_iter().find(|(done_turn, _)| *done_turn == wanted);
                break late
                    .map_or_else(|| json!({ "answer": "", "stopped": true, "error": "这一轮没有干（会话被停下了）" }), |(_, value)| value);
            }
            Err(_) => {}
        }
    };
    unlisten(id);
    Ok((disposition, turn, value))
}

/// 这一轮还在干或者排着
fn pending(turn: &str) -> bool {
    SESSIONS.lock().unwrap().values().any(|state| {
        (state.working && state.turn == turn)
            || state.queue.iter().any(|input| input.turn == turn)
            || state.interjections.iter().any(|input| input.turn == turn)
    })
}

/// 等到这个会话闲下来（命令行干完一件事再退出：中途补充、排着的、派出去的也干完）
pub fn wait_idle(session: &str) {
    while working(session).is_some() || awaits(session) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_adds_up_its_requests() {
        let one = |model: &str, prompt: i64, wait: f64| json!({ "model": model, "promptTokens": prompt, "generatedTokens": 30, "cachedTokens": 1000, "promptTime": wait, "generateTime": 2.0 });
        let first = whole_turn(&Value::Null, &one("a", 1200, 1.5));
        let both = whole_turn(&first, &one("b", 1400, 0.0));
        assert_eq!((&first["requests"], &both["requests"], &both["waits"]), (&json!(1), &json!(2), &json!(1)));
        assert_eq!((&both["promptTokens"], &both["generatedTokens"], &both["cachedTokens"]), (&json!(2600), &json!(60), &json!(2000)));
        assert_eq!((&both["generateTime"], &both["promptTime"]), (&json!(4.0), &json!(1.5)));
        assert_eq!((&first["model"], &both["model"]), (&json!("a"), &json!("b")), "中途换了模型的写后来那个");
    }
}
