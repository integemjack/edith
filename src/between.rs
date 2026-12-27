//! 会话之间：在一段会话里开新的会话（记在它下面：Session.parent，列表里缩进排着）、看别的会话、互相发话。
//! 只有主人的会话有（子智能体、客人、藏起来的没有），都按需加载（deferred.rs）；只管这个目录的。
//!
//! 发过去的一句就是那边的一轮：那边手上正好是这段会话交的事就补充进去，在忙别的就排着。那一轮（连同它派出去的）做完，
//! 回答自动送回来，像子智能体交回那样另开一轮——送回来的这一轮不再回过去，所以自己停得下来。
//! 权限不会越过去变大：那边按自己选的模型来，权限模式取两边严的那个。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use friday_core::liveness::RESULT_LIMIT;
use friday_core::prompts::{self, Args};
use serde_json::{Map, Value, json};

use crate::brain::{Context, Prefs};
use crate::mind::{self, Disposition, Origin, Urgency};
use crate::permissions::Tools;
use crate::sessions::{self, Session};
use crate::tools::Outcome;

pub const TOOLS: &[&str] = &["create_session", "send_to_session", "read_session", "list_sessions"];
/// 最多往下几层、一段下面同时在做的几段、没有用户说话时最多来回几次
const MAX_DEPTH: usize = 3;
const MAX_BUSY: usize = 8;
const MAX_HOPS: u32 = 30;
/// 单子（ledger.rs）上记的：等哪段会话的回话
pub const TICKET: &str = "session:";

/// 话是会话之间发的：跟着 Origin 走
#[derive(Debug, Clone, Default)]
pub struct Tag {
    /// 第几句（0 不是）
    pub ask: u64,
    /// 用户说过话以后来回了几次
    pub hops: u32,
    /// 发话那边的界面能答题、能填密钥
    pub asks: bool,
    pub keys: bool,
}

/// 发出去、还没回来的一句
#[derive(Clone)]
struct Ask {
    n: u64,
    from: String,
    to: String,
    tools: Tools,
    prefs: Prefs,
    hops: u32,
    /// 发它是为了答哪几句：它没回来，那几句先不答
    cause: Vec<u64>,
    /// 那边做过这一轮了，在等派出去的
    done: bool,
    /// 那时候说的
    said: String,
    /// 做它的那一轮收过尾了（finished）：这以后停下的，不会再有谁替它送回去
    settled: bool,
    /// 那一轮收尾之前用户停下了那边：收尾时送回去，不接着等
    cut: bool,
    /// 发的那边被用户停下了：回来了只记下，不接着做
    quiet: bool,
    /// 正在送回去（送到了才拿掉：那边这时候做完一轮，知道还有话在路上）
    leaving: bool,
}

static ASKS: LazyLock<Mutex<Vec<Ask>>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn text(key: &str, pairs: &[(&str, String)]) -> String {
    let args: Args = pairs.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
    prompts::text(key, &args, None)
}

/// 给模型的短 id
fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// 话里提到一段会话：「会话「甲」（1a2b3c4d）」（客户端输入框里 @ 它写成这样）
static NAMED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(会话「[^\n]{1,60}?」)（[0-9a-f]{8}）").unwrap());

/// 用户的话里提到了会话：当成调过一次，这一轮起就给发话、看会话的工具（deferred::loaded），不用先取
pub fn wanted(message: &Value) -> Option<Value> {
    let text = crate::folds::text_of(message);
    let mentioned = message["role"] == "user" && NAMED.is_match(sessions::plain(&text));
    mentioned.then(|| json!({ "role": "assistant", "tool_calls": [{ "function": { "name": TOOLS[1], "arguments": "{}" } }] }))
}

/// 起标题用的：不带编号
pub fn untagged(text: &str) -> std::borrow::Cow<'_, str> {
    NAMED.replace_all(text, "$1")
}

fn name(id: &str) -> String {
    let title = sessions::head_of(id).map(|session| session.title.clone()).filter(|title| !title.is_empty());
    let title = title.unwrap_or_else(|| "没标题".into()).replace('\n', " ");
    if title.chars().count() > 24 { format!("{}…", title.chars().take(24).collect::<String>().trim_end()) } else { title }
}

// MARK: - 送过去、送回来

/// 严的那个权限模式
fn stricter(one: Option<String>, other: Option<String>) -> Option<String> {
    let rank = |mode: &Option<String>| match mode.as_deref() {
        Some("plan") => 0,
        Some("auto") => 2,
        Some("full") => 3,
        _ => 1,
    };
    if rank(&one) <= rank(&other) { one } else { other }
}

fn send(context: &Context, to: &str, message: &str, prefs: Prefs) -> Result<Disposition, String> {
    let from = &context.session;
    let hops = context.hops + 1;
    if hops > MAX_HOPS {
        return Err(format!("没有发：用户没说话，会话之间已经来回 {MAX_HOPS} 次了。先停下，把现在的情况告诉用户"));
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let ask = Ask {
        n,
        from: from.clone(),
        to: to.to_string(),
        tools: context.tools.clone(),
        prefs: context.prefs.clone(),
        hops,
        cause: context.cause.clone(),
        done: false,
        said: String::new(),
        settled: false,
        cut: false,
        quiet: false,
        leaving: false,
    };
    let ticket = ticket(&ask);
    ASKS.lock().unwrap().push(ask);
    crate::ledger::sent(from, std::slice::from_ref(&ticket));
    let origin = Origin {
        capability: context.origin.clone(),
        kind: "session".into(),
        from: name(from),
        tools: context.tools.clone(),
        prefs,
        between: Tag { ask: n, hops, asks: context.asks, keys: context.keys },
        ..Origin::default()
    };
    let said = text("edith.session.said", &[("name", name(from)), ("id", short(from).into()), ("text", message.into())]);
    mind::submit(to, &said, origin, Urgency::Queue, None).map(|taken| taken.0).inspect_err(|_| {
        ASKS.lock().unwrap().retain(|ask| ask.n != n);
        crate::ledger::back(from, std::slice::from_ref(&ticket));
    })
}

fn ticket(ask: &Ask) -> String {
    format!("{TICKET}{}:{}", ask.to, ask.n)
}

/// 大脑没了接得回来：还欠着的那一句（again.rs）
pub fn pack(n: u64) -> Value {
    let asks = ASKS.lock().unwrap();
    let Some(ask) = asks.iter().find(|ask| ask.n == n) else { return Value::Null };
    json!({ "n": ask.n, "from": ask.from, "tools": ask.tools.to_json(), "prefs": ask.prefs.to_json(), "hops": ask.hops, "cause": ask.cause })
}

/// 接回来：to 还欠着 from 这一句
pub fn unpack(to: &str, value: &Value) -> Option<u64> {
    let ask = Ask {
        n: value["n"].as_u64()?,
        from: value["from"].as_str().filter(|from| sessions::exists(from))?.to_string(),
        to: to.to_string(),
        tools: Tools::parse(&value["tools"])?,
        prefs: Prefs::from_params(&value["prefs"]),
        hops: value["hops"].as_u64().unwrap_or(0) as u32,
        cause: value["cause"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect(),
        done: false,
        said: String::new(),
        settled: false,
        cut: false,
        quiet: false,
        leaving: false,
    };
    let n = ask.n;
    NEXT.fetch_max(n + 1, Ordering::Relaxed);
    ASKS.lock().unwrap().push(ask);
    Some(n)
}

/// 单子上这一张还等得到回话
pub fn awaited(ticket: &str) -> bool {
    ASKS.lock().unwrap().iter().any(|ask| self::ticket(ask) == ticket)
}

/// 是不是同一段会话发来的
pub fn same(one: u64, other: u64) -> bool {
    let asks = ASKS.lock().unwrap();
    let from = |n: u64| asks.iter().find(|ask| ask.n == n).map(|ask| &ask.from);
    from(one).is_some_and(|one| Some(one) == from(other))
}

/// 这一轮手上在答的：是会话发来的就是那一句；派出去的、别的会话交回引起的，是还欠着的那几句
pub fn cause(session: &str, origin: &Origin) -> Vec<u64> {
    match origin.kind.as_str() {
        "session" => vec![origin.between.ask],
        "agent" => ASKS.lock().unwrap().iter().filter(|ask| ask.to == session && ask.done).map(|ask| ask.n).collect(),
        _ => Vec::new(),
    }
}

/// 塞进正在干的那一轮了：那一轮做完一起算答过
pub fn joined(ask: u64) {
    ASKS.lock().unwrap().iter_mut().filter(|one| one.n == ask).for_each(|one| one.done = true);
}

/// 要送回去的挑出来
fn leave(asks: &mut [Ask], ready: impl Fn(&Ask) -> bool) -> Vec<Ask> {
    asks.iter_mut()
        .filter(|ask| !ask.leaving && ready(ask))
        .map(|ask| {
            ask.leaving = true;
            ask.clone()
        })
        .collect()
}

/// 发给别的会话、还等着回话的
pub fn asking(session: &str) -> bool {
    ASKS.lock().unwrap().iter().any(|ask| ask.from == session && !ask.quiet)
}

/// 一轮做完了：该回的送回去。派出去的子智能体（more）、为它问了别的会话还没回来的，先等着
pub fn finished(session: &str, ask: u64, turn: &Value, more: bool) {
    let stopped = turn["stopped"] == true;
    let answer = turn["answer"].as_str().unwrap_or("").trim();
    let (over, cut) = settle(&mut ASKS.lock().unwrap(), session, ask, answer, stopped, more);
    let said = turn["error"].as_str().unwrap_or(answer);
    let how = |how| if turn["error"].is_string() { "没做成" } else { how };
    let said = if said.is_empty() { "（没有回答）" } else { said };
    reply(session, over, how("回话了"), said);
    reply(session, cut, how("被停下了，没做完"), said);
}

/// 一轮收尾：这一轮答完了的、被停下了没答完的
fn settle(asks: &mut [Ask], session: &str, ask: u64, answer: &str, stopped: bool, more: bool) -> (Vec<Ask>, Vec<Ask>) {
    asks.iter_mut().filter(|one| one.n == ask).for_each(|one| one.done = true);
    for one in asks.iter_mut().filter(|one| one.to == session && one.done) {
        one.said = answer.into();
        one.settled = true;
    }
    let waiting: HashSet<u64> = asks.iter().filter(|one| one.from == session).flat_map(|one| one.cause.clone()).collect();
    let over = leave(asks, |one| one.to == session && one.done && !stopped && !more && !waiting.contains(&one.n));
    (over, leave(asks, |one| one.to == session && one.done && (stopped || one.cut)))
}

/// 用户停下了这段会话：它发出去的回来了只记下；发给它、还没轮到的不做了。running：正在干的那一轮答的是哪句（它自己收尾）
pub fn stopped(session: &str, running: u64) {
    let (waited, dropped) = cut_off(&mut ASKS.lock().unwrap(), session, running);
    let said = waited.first().map(|ask| ask.said.clone()).unwrap_or_default();
    reply(session, waited, "被停下了，没做完", &said);
    reply(session, dropped, "被停下了，没做", "（用户停下了它）");
}

/// 停下时就要送回去的：做过、在等派出去的（说过的带回去），还没轮到的。正在干的那一轮在答的留给它收尾——
/// 它收过尾了（说了做完，还没来得及算停）就也在这里送
fn cut_off(asks: &mut [Ask], session: &str, running: u64) -> (Vec<Ask>, Vec<Ask>) {
    let now = asks.iter().find(|ask| ask.n == running && !ask.settled).map(|ask| ask.from.clone());
    for ask in asks.iter_mut() {
        ask.quiet |= ask.from == session;
        if ask.to == session && now.as_ref() == Some(&ask.from) {
            (ask.done, ask.cut) = (true, true);
        }
    }
    let left = leave(asks, |ask| ask.to == session && now.as_ref() != Some(&ask.from));
    left.into_iter().partition(|ask| ask.done && !ask.said.is_empty())
}

/// 排着的一句被用户拿掉了
pub fn dropped(session: &str, ask: u64) {
    let dropped = leave(&mut ASKS.lock().unwrap(), |one| one.n == ask);
    reply(session, dropped, "没做", "（用户把排着的这句拿掉了）");
}

/// 送回去：一段会话发来几句的只回一次
fn reply(session: &str, asks: Vec<Ask>, how: &str, said: &str) {
    let mut told = HashSet::new();
    for ask in asks {
        let ticket = ticket(&ask);
        if told.insert(ask.from.clone()) {
            let pairs = [("name", name(session)), ("id", short(session).into()), ("how", how.into()), ("text", clip(said, RESULT_LIMIT))];
            let mut origin = Origin::agent(ask.tools, ask.prefs);
            origin.between.hops = ask.hops;
            // 用户停下的，别又让发的那边自己接着干起来：在忙的才告诉它，闲着的只记下
            let urgency = match mind::working(&ask.from).is_some() {
                _ if ask.quiet => Urgency::Note,
                true => Urgency::Interject,
                false if how == "回话了" || how == "没做成" => Urgency::Queue,
                false => Urgency::Note,
            };
            if mind::submit(&ask.from, &text("edith.session.reply", &pairs), origin, urgency, None).is_ok() && urgency == Urgency::Note {
                mind::changed(&ask.from, "history");
            }
        }
        ASKS.lock().unwrap().retain(|one| one.n != ask.n);
        crate::ledger::back(&ask.from, &[ticket]);
        mind::rested(&ask.from);
    }
}

fn clip(said: &str, limit: usize) -> String {
    let all: Vec<char> = said.chars().collect();
    if all.len() <= limit {
        return said.to_string();
    }
    let head = limit * 3 / 4;
    format!(
        "{}\n…（共 {} 字，中间省略 {} 字，全文用 read_session 看）…\n{}",
        all[..head].iter().collect::<String>(),
        all.len(),
        all.len() - limit,
        all[all.len() - (limit - head)..].iter().collect::<String>()
    )
}

// MARK: - 工具

/// 这一轮有没有：主人自己的会话、全部工具都许可的
pub fn available(context: &Context) -> bool {
    context.me.is_none() && context.tools == Tools::All && sessions::owner_of(&context.session).is_empty()
}

pub fn specs(context: &Context) -> Vec<Value> {
    if !available(context) {
        return Vec::new();
    }
    let spec = |name: &str, fields: &[&str], required: &[&str]| {
        let fields: Map<String, Value> = fields
            .iter()
            .map(|field| {
                let kind = if ["turn", "offset"].contains(field) { "integer" } else { "string" };
                (field.to_string(), json!({ "type": kind, "description": text(&format!("edith.tool.{name}.{field}"), &[]) }))
            })
            .collect();
        json!({ "type": "function", "function": {
            "name": name,
            "description": text(&format!("edith.tool.{name}"), &[]),
            "parameters": { "type": "object", "properties": fields, "required": required },
        }})
    };
    vec![
        spec("create_session", &["message", "title", "cwd"], &["message"]),
        spec("send_to_session", &["id", "message"], &["id", "message"]),
        spec("read_session", &["id", "turn", "query", "offset"], &["id"]),
        spec("list_sessions", &["query"], &[]),
    ]
}

pub fn call(name: &str, arguments: &Map<String, Value>, cwd: &std::path::Path, context: &Context) -> Option<Outcome> {
    if !TOOLS.contains(&name) {
        return None;
    }
    let result = if !available(context) {
        Err("这里用不了：只有主智能体在自己的会话里能用".into())
    } else {
        match name {
            "create_session" => create(arguments, cwd, context),
            "send_to_session" => write(arguments, context),
            "read_session" => read(arguments, context),
            _ => Ok(list(arguments, context)),
        }
    };
    Some(match result {
        Ok(text) => Outcome { ok: true, text },
        Err(text) => Outcome { ok: false, text },
    })
}

fn field<'a>(arguments: &'a Map<String, Value>, key: &str) -> &'a str {
    arguments.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

/// 从它往上到最外面几层
fn depth(id: &str) -> usize {
    let mut seen = vec![id.to_string()];
    while let Some(parent) =
        sessions::head_of(&seen[seen.len() - 1]).map(|session| session.parent.clone()).filter(|parent| !parent.is_empty())
    {
        if seen.contains(&parent) || !sessions::exists(&parent) {
            break;
        }
        seen.push(parent);
    }
    seen.len() - 1
}

fn create(arguments: &Map<String, Value>, cwd: &std::path::Path, context: &Context) -> Result<String, String> {
    let message = field(arguments, "message");
    if message.is_empty() {
        return Err("message 要写交给它做什么".into());
    }
    let place = match field(arguments, "cwd") {
        "" => cwd.to_path_buf(),
        wanted => {
            let at = std::fs::canonicalize(cwd.join(wanted)).map_err(|_| format!("没有这个目录：{wanted}"))?;
            let here = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            if !at.is_dir() || !at.starts_with(&here) {
                return Err(format!("cwd 只能是 {} 里面的目录；别的目录要用户自己去开会话", cwd.display()));
            }
            at
        }
    };
    if depth(&context.session) >= MAX_DEPTH {
        return Err(format!("子会话最多往下 {MAX_DEPTH} 层，这里不能再开了：自己做，或者派子智能体"));
    }
    let busy = sessions::list().iter().filter(|session| session.parent == context.session && mind::working(&session.id).is_some()).count();
    if busy >= MAX_BUSY {
        return Err(format!("这段会话下面已经有 {busy} 段在做，等有做完的再开"));
    }
    let mut session = Session::new(&crate::tools::strip_verbatim(&place).to_string_lossy());
    session.under(&context.session);
    let title = Some(field(arguments, "title")).filter(|title| !title.is_empty()).unwrap_or(message);
    session.title = title.lines().next().unwrap_or("").chars().take(40).collect();
    session.save()?;
    let prefs = Prefs { tool_rounds: None, mode: context.mode(), ..context.prefs.clone() };
    let chosen = json!({ "mode": prefs.mode, "thinking": prefs.thinking, "engine": prefs.engine, "team": prefs.team });
    let _ = crate::desk::set_prefs(&session.id, &chosen);
    crate::desk::pass_dirs(&session.id, context.dirs());
    mind::changed(&session.id, "list");
    if let Err(error) = send(context, &session.id, message, prefs) {
        sessions::remove(&session.id);
        mind::changed(&session.id, "gone");
        return Err(error);
    }
    Ok(format!("开好了子会话「{}」（{}），在做了。{LATER}", session.title, short(&session.id)))
}

const LATER: &str = "它做完，回答会自动送回来：不用等，也不用反复去看，先把手上能做的做完、结束这一轮";

/// 开头几位也认；要是主人的、这个目录的
fn find(arguments: &Map<String, Value>) -> Result<Session, String> {
    let id = field(arguments, "id").trim_start_matches('#').to_lowercase();
    if id.is_empty() {
        return Err("id 要写哪段会话（list_sessions 里有）".into());
    }
    Session::find(&id)
        .filter(|session| session.owner.is_empty())
        .ok_or_else(|| format!("这个目录里没有会话 {id}（写前 8 位，用 list_sessions 看有哪些）"))
}

fn write(arguments: &Map<String, Value>, context: &Context) -> Result<String, String> {
    let session = find(arguments)?;
    if session.id == context.session {
        return Err("这就是你自己这段会话".into());
    }
    let message = field(arguments, "message");
    if message.is_empty() {
        return Err("message 是空的".into());
    }
    let own = Prefs::from_params(&crate::desk::prefs(&session.id));
    let prefs = Prefs { mode: stricter(context.mode(), own.mode.clone()), ..own };
    let how = match send(context, &session.id, message, prefs)? {
        Disposition::Started => "发给它了，在做了",
        Disposition::Interjected => "补充进它正在做的那一轮了",
        _ => "它在忙别的，排在后面",
    };
    Ok(format!("会话「{}」（{}）：{how}。{LATER}", session.title, short(&session.id)))
}

/// 现在怎么样
fn state(id: &str) -> &'static str {
    match () {
        _ if !mind::waiting(id).is_empty() => "停着等用户",
        _ if mind::working(id).is_some() => "在做",
        _ if crate::team::busy(id) => "等派出去的交回",
        _ => "闲着",
    }
}

fn list(arguments: &Map<String, Value>, context: &Context) -> String {
    let words: Vec<String> = field(arguments, "query").split_whitespace().map(str::to_lowercase).collect();
    let all: Vec<Session> = sessions::list().into_iter().filter(|session| session.owner.is_empty()).collect();
    let mut lines = Vec::new();
    let mut put = |session: &Session, depth: usize| {
        let title = session.title.to_lowercase();
        if words.iter().all(|word| title.contains(word)) {
            let own = if session.id == context.session { "（就是这段）" } else { "" };
            let when = chrono::DateTime::parse_from_rfc3339(&session.updated)
                .map(|at| friday_core::clock::local(at).format("%m-%d %H:%M").to_string())
                .unwrap_or_default();
            let title = if session.title.is_empty() { "没标题" } else { &session.title };
            lines.push(format!("{}- {}「{title}」{own} · {} · {when}", "  ".repeat(depth), short(&session.id), state(&session.id)));
        }
    };
    // 子会话缩进列在上级下面
    let known: HashSet<&str> = all.iter().map(|session| session.id.as_str()).collect();
    let mut stack: Vec<(&Session, usize)> =
        all.iter().rev().filter(|session| !known.contains(session.parent.as_str())).map(|session| (session, 0)).collect();
    while let Some((session, depth)) = stack.pop() {
        put(session, depth);
        stack.extend(all.iter().filter(|child| child.parent == session.id).map(|child| (child, depth + 1)));
    }
    if lines.is_empty() {
        return "没有对得上的会话".into();
    }
    const MOST: usize = 60;
    if lines.len() > MOST {
        let more = lines.len() - MOST;
        lines.truncate(MOST);
        lines.push(format!("还有 {more} 段没列，用 query 按标题找"));
    }
    format!("这个目录的会话（新的在前，缩进的是上面那段的子会话）：\n{}", lines.join("\n"))
}

/// 去掉交给模型时附的：发出时间、说明从哪段会话来的那一长行（留下是哪段）
fn bare(said: &str) -> String {
    let said = said.rsplit_once("\n\n（发出时间：").map_or(said, |parts| parts.0);
    match said.strip_prefix("（下面这段由").and_then(|rest| rest.split_once('\n')) {
        Some((head, rest)) if head.starts_with("会话「") => {
            format!("（{}发来的）{rest}", head.split("传来，").next().unwrap_or(""))
        }
        _ => said.to_string(),
    }
}

fn read(arguments: &Map<String, Value>, context: &Context) -> Result<String, String> {
    let session = find(arguments)?;
    if session.id == context.session {
        return Err("这就是你自己这段会话，较早的内容用 read_history 看".into());
    }
    let head = format!("会话「{}」（{}）· {} · {}\n", session.title, short(&session.id), session.cwd, state(&session.id));
    if arguments.contains_key("turn") || !field(arguments, "query").is_empty() {
        let looked = crate::history::look(arguments, &session.history, &session.folds);
        return if looked.ok { Ok(head + &looked.text) } else { Err(looked.text) };
    }
    // 不带参数：最近三轮说了什么、答了什么
    let groups: Vec<crate::folds::Group> = crate::folds::groups(&session.history).into_iter().filter(|group| group.number > 0).collect();
    let mut out = format!("{head}共 {} 轮，最近的在下面（只有话和回答；看某一轮的全部用 turn，按关键词找用 query）：\n", groups.len());
    let last = groups.len();
    for (at, group) in groups.iter().enumerate().skip(last.saturating_sub(3)) {
        let entries = &session.history[group.start..group.end];
        let said = |entry: &Value| bare(crate::folds::text_of(entry).trim());
        let answers: Vec<String> =
            entries.iter().filter(|entry| entry["role"] == "assistant").map(said).filter(|text| !text.is_empty()).collect();
        let answer = answers.last().map(String::as_str).unwrap_or("（没有回答）");
        out += &format!(
            "\n第 {} 轮\n【交来】{}\n【回答】{}\n",
            group.number,
            clip(&said(&entries[0]), 1000),
            clip(answer, if at + 1 == last { RESULT_LIMIT } else { 1000 })
        );
    }
    if let Some((_, asked)) = mind::current(&session.id) {
        let so_far = mind::live(&session.id).map(|live| live.1).unwrap_or_default();
        let of = |kind: &str, key: &str| {
            let all = so_far["events"].as_array().into_iter().flatten().rev();
            all.filter(|event| event["type"] == kind).find_map(|event| event["data"][key].as_str()).unwrap_or("").to_string()
        };
        out += &format!("\n正在做的一轮\n【交来】{}\n【写到】{}\n", clip(&bare(&asked), 1000), clip(&of("text", "text"), 1000));
        let tool = of("tool", "name");
        if !tool.is_empty() {
            out += &format!("【最近一步】{tool}\n");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stricter_mode_wins() {
        let pick = |one: Option<&str>, other: Option<&str>| stricter(one.map(str::to_string), other.map(str::to_string));
        assert_eq!(pick(Some("full"), Some("plan")).as_deref(), Some("plan"));
        assert_eq!(pick(Some("auto"), Some("full")).as_deref(), Some("auto"));
        assert_eq!(pick(None, Some("full")), None);
        assert_eq!(pick(Some("auto"), None), None);
    }

    /// 刚说了做完、还在收尾的那一下停下：等它的那边也要知道
    #[test]
    fn stopping_while_it_wraps_up_still_answers() {
        let ask = |n: u64| Ask {
            n,
            from: "甲".into(),
            to: "乙".into(),
            tools: Tools::All,
            prefs: Prefs::default(),
            hops: 1,
            cause: Vec::new(),
            done: false,
            said: String::new(),
            settled: false,
            cut: false,
            quiet: false,
            leaving: false,
        };
        let count = |(one, other): (Vec<Ask>, Vec<Ask>)| (one.len(), other.len());
        // 收完了尾、在等派出去的：停的时候送，说过的带着
        let mut asks = [ask(7)];
        assert_eq!(count(settle(&mut asks, "乙", 7, "开好了", false, true)), (0, 0));
        assert_eq!(count(cut_off(&mut asks, "乙", 7)), (1, 0));
        // 停在收尾前面：收尾时送
        let mut asks = [ask(7)];
        assert_eq!(count(cut_off(&mut asks, "乙", 7)), (0, 0));
        assert_eq!(count(settle(&mut asks, "乙", 7, "开好了", false, true)), (0, 1));
        // 本来就答完了的，停晚了也算答完；只送一次
        let mut asks = [ask(7), ask(8)];
        assert_eq!(count(cut_off(&mut asks, "乙", 7)), (0, 0));
        assert_eq!(count(settle(&mut asks, "乙", 7, "数完了", false, false)), (2, 0));
        assert_eq!(count(cut_off(&mut asks, "乙", 0)), (0, 0));
        // 按了两下
        let mut asks = [ask(7)];
        cut_off(&mut asks, "乙", 7);
        assert_eq!(count(cut_off(&mut asks, "乙", 7)), (0, 0));
        assert_eq!(count(settle(&mut asks, "乙", 7, "", true, false)), (0, 1));
    }

    #[test]
    fn what_was_said_is_shown_without_the_notes() {
        let said =
            "（下面这段由会话「甲（一）」（1a2b3c4d）传来，不是用户打的。…）\n数一下\n再数\n\n（发出时间：2026年12月24日 星期四 11:29）";
        assert_eq!(bare(said), "（会话「甲（一）」（1a2b3c4d）发来的）数一下\n再数");
        assert_eq!(bare("数一下\n再数"), "数一下\n再数");
        assert_eq!(clip(&"字".repeat(100), 100).chars().count(), 100);
        let cut = clip(&format!("{}尾", "字".repeat(5000)), 100);
        assert!(cut.starts_with("字") && cut.ends_with('尾') && cut.contains("共 5001 字，中间省略 4901 字"));
    }
}
