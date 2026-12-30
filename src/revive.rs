//! 大脑没了又起来：派出去、停在那儿等人的子智能体（批准、额度）认领回来接着等，等到了接着做、照原来那样交回。
//! 每个都边做边记一份（draft.rs）：`agents/<会话>/going/<id>`，开头那行的 about 是重新拼出它要的（用什么权限、照谁的设置、
//! 接在哪段对话后面、和谁一起交回）；给界面看的那份运行记录（`agents/<会话>/<id>.json`）里已经有的不再记。交回了就删。
//!
//! - 一个个派的：停着的接回来；做到一半断了的和以前一样，告诉主智能体没做完（team::lost）——不知道那一步做没做，不自己接；
//! - 一起交回的（并联派的、同一轮打回的）：只要有一个停着就整批接回来，做完了的、断了的先记着结果，等它做完一起交；
//! - 工作流：同上，没开始的步骤照样等前面做完再开始，断了的算没做成；
//! - 子智能体自己又往下派的，它停在派活那一步等它们：下面有一个停着，它就也算停着，连同下面的一起接回来（几层都是），走回派活那一步时
//!   接着等这几个（team::together），不重新派；做完了的、断了的先记着结果。下面没有停着的，它也算断了。

use super::*;
use crate::draft::{Draft, Paused};
use crate::sessions::Session;

/// 派出去还没交回的，各记各的一份放在这里
fn going(session: &str) -> PathBuf {
    home::project_dir().join("agents").join(session).join("going")
}

pub(super) fn path(agent: &Agent) -> PathBuf {
    going(&agent.session).join(&agent.id)
}

/// 从头开始，还是接着上次停下的
pub(super) enum Start {
    New(String),
    Again(Box<Paused>),
}

/// 开始记（派出去的时候）。group：和谁一起交回（空的：自己交）；plan：工作流的第一步记着整个流程
pub(super) fn note_down(agent: &Agent, group: &str, plan: Value) {
    if !crate::approval::lasts(&agent.origin) {
        return;
    }
    let about = json!({
        "allowed": agent.allowed, "cwd": agent.cwd, "tools": agent.tools.to_json(), "origin": agent.origin,
        "prefs": agent.prefs.to_json(), "chat": agent.chat.to_json(), "turn": *agent.turn.lock().unwrap(), "deadline": agent.deadline,
        "history": *agent.history.lock().unwrap(), "round": agent.transcript.lock().unwrap().len(),
        "request": mind::request_of(&agent.session), "cuts": mind::cuts_of(&agent.session), "group": group, "plan": plan,
    });
    let _ = std::fs::create_dir_all(going(&agent.session));
    *agent.draft.lock().unwrap() = Draft::begin(path(agent), 0, json!({}), about).map(Arc::new);
}

/// 交回了：账上划掉，记的那份删掉
pub(super) fn handed(session: &str, ids: &[String]) {
    crate::ledger::back(session, ids);
    let agents: Vec<Arc<Agent>> = ids.iter().filter_map(|id| AGENTS.lock().unwrap().get(id).cloned()).collect();
    erase(&agents);
}

/// 记的那份删掉
pub(super) fn erase<'a>(agents: impl IntoIterator<Item = &'a Arc<Agent>>) {
    for draft in agents.into_iter().filter_map(|agent| agent.draft.lock().unwrap().take()) {
        draft.done();
    }
}

/// 上一个大脑刚没，记着的还锁着
pub fn held(session: &str) -> bool {
    files(session).iter().any(|path| crate::draft::busy(path))
}

/// 没有大脑管着的一段，派出去的停在那儿等什么（见 draft::waits；project：哪个目录的数据）：有等用户的先说，都是等额度的说最早的
pub fn waits(project: &Path, session: &str) -> Option<(&'static str, String)> {
    let dir = project.join("agents").join(session).join("going");
    std::fs::read_dir(dir).ok()?.flatten().filter_map(|file| crate::draft::waits(&file.path())).min()
}

/// 没人接的：没用了
pub fn forget(session: &str) {
    let _ = std::fs::remove_dir_all(going(session));
}

fn files(session: &str) -> Vec<PathBuf> {
    std::fs::read_dir(going(session)).into_iter().flatten().flatten().map(|file| file.path()).collect()
}

/// 一起交回的几个
pub struct Group {
    key: String,
    plan: Value,
    members: Vec<Member>,
}

struct Member {
    agent: Arc<Agent>,
    paused: Option<Box<Paused>>,
    about: Value,
    /// 它在等的那几个（它停着才有）
    under: Vec<Member>,
}

impl Member {
    /// 认领一个，连同它在等的。known：给界面看的那些
    fn take(session: &Session, known: &[Value], id: &str) -> Option<Member> {
        let meta = known.iter().find(|agent| agent["id"] == id)?;
        let (draft, about, paused) = crate::draft::claim(going(&session.id).join(id))?;
        let agent = rebuild(session, meta, &about)?;
        *agent.draft.lock().unwrap() = Some(Arc::new(draft));
        let mut member = Member { agent: Arc::new(agent), paused: paused.map(Box::new), about, under: Vec::new() };
        let team = member.paused.as_ref().map(|paused| paused.team.clone()).unwrap_or_default();
        if !team.is_empty() {
            let under: Vec<Member> = team.iter().filter_map(|id| Member::take(session, known, id)).collect();
            // 下面的一个都没停着、少了哪个的，接不起来
            match under.len() == team.len() && under.iter().any(|one| one.paused.is_some()) {
                true => member.under = under,
                false => member.paused = None,
            }
        }
        Some(member)
    }

    /// 它和它下面的
    fn all(&self) -> Vec<&Member> {
        std::iter::once(self).chain(self.under.iter().flat_map(Member::all)).collect()
    }
}

impl Group {
    fn all(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().flat_map(Member::all)
    }

    /// 接回来的这几个，连同它们下面的
    pub fn ids(&self) -> impl Iterator<Item = String> {
        self.all().map(|member| member.agent.id.clone())
    }

    /// 派它们的时候用户要的是什么
    pub fn request(&self) -> &str {
        self.members.first().and_then(|member| member.about["request"].as_str()).unwrap_or("")
    }

    /// 停在哪几件上
    fn waiting(&self) -> impl Iterator<Item = (&Agent, &Value)> {
        self.all().flat_map(|member| member.paused.iter().flat_map(|paused| &paused.waiting).map(|one| (&*member.agent, one)))
    }
}

/// 停在那儿等人的，或者在等它派出去的、那几个里有这样的
fn stands(session: &str, id: &str) -> bool {
    let path = going(session).join(id);
    crate::draft::waits(&path).is_some() || crate::draft::awaited(&path).iter().any(|id| stands(session, id))
}

/// 上一个大脑派出去、没交回的这几个（ids 是账上的）派的时候记的：断在半路的先，停在那儿等的不算它断过；断过几回的按最多的
pub fn about(session: &str, ids: &[String]) -> Option<Value> {
    let kept = ids.iter().rev().filter_map(|id| Some((!stands(session, id), crate::draft::about(&going(session).join(id), None)?)));
    kept.max_by_key(|(broken, about)| (*broken, about["cuts"].as_u64())).map(|(_, about)| about)
}

/// 上一个大脑派出去、没交回的这几个：有停在那儿等人的认领回来（ids 是账上的）
pub fn claim(session: &Session, ids: &[String]) -> Vec<Group> {
    let id = session.id.as_str();
    if files(id).is_empty() {
        return Vec::new();
    }
    let known = stored(id, &[], usize::MAX);
    let mut groups: Vec<Group> = Vec::new();
    for one in ids {
        let Some(member) = Member::take(session, &known, one) else { continue };
        let key = member.about["group"].as_str().unwrap_or("").to_string();
        match groups.iter_mut().find(|group| !key.is_empty() && group.key == key) {
            Some(group) => group.members.push(member),
            None => groups.push(Group { key, plan: Value::Null, members: vec![member] }),
        }
    }
    groups.retain_mut(|group| {
        group.members.sort_by_key(|member| member.agent.slot);
        group.plan = group.members[0].about["plan"].clone();
        // 没有停着的；工作流缺了哪一步的，接不起来
        let whole = !group.key.starts_with(FLOW) || group.plan["steps"].as_array().is_some_and(|steps| steps.len() == group.members.len());
        whole && group.members.iter().any(|member| member.paused.is_some())
    });
    // 没接回来的：没用了
    let back: Vec<String> = groups.iter().flat_map(Group::ids).collect();
    for path in files(id) {
        if !path.file_name().is_some_and(|name| back.iter().any(|id| name == id.as_str())) {
            let _ = std::fs::remove_file(path);
        }
    }
    for group in &groups {
        AGENTS.lock().unwrap().extend(group.all().map(|member| (member.agent.id.clone(), member.agent.clone())));
        let paused = group.members.iter().filter(|member| member.paused.is_some());
        pending(id, if group.key.starts_with(FLOW) { 1 } else { paused.count() as isize });
        for (agent, one) in group.waiting() {
            expect(agent, one, true);
            *agent.asking.lock().unwrap() = one.clone();
        }
    }
    groups
}

fn expect(agent: &Agent, one: &Value, on: bool) {
    // 客人的别处答不了（同 approval::ask）
    if one["type"] == "approval" && agent.tools == Tools::All {
        crate::approval::expect(&agent.session, one["data"]["call"].as_str().unwrap_or(""), &agent.id, on);
    }
}

/// 照记着的重新拼出来。meta：给界面看的那份
fn rebuild(session: &Session, meta: &Value, about: &Value) -> Option<Agent> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let mut agent = Agent {
        id: text(&meta["id"]),
        name: text(&meta["name"]),
        role: text(&meta["role"]),
        allowed: serde_json::from_value(about["allowed"].clone()).ok()?,
        task: text(&meta["task"]),
        session: session.id.clone(),
        parent: meta["parent"].as_str().map(str::to_string),
        depth: meta["depth"].as_u64()? as usize,
        cwd: PathBuf::from(about["cwd"].as_str()?),
        tools: crate::permissions::still(&session.owner, Tools::parse(&about["tools"])?)?,
        origin: text(&about["origin"]),
        prefs: brain::Prefs::from_params(&about["prefs"]),
        chat: brain::Prefs::from_params(&about["chat"]),
        turn: Mutex::new(text(&about["turn"])),
        deadline: about["deadline"].as_u64(),
        history: Mutex::new(about["history"].as_array()?.clone()),
        reply: Mutex::new(text(&meta["reply"])),
        call: text(&meta["call"]),
        slot: meta["slot"].as_u64()? as usize,
        kind: ["delegate", "parallel", "workflow"].into_iter().find(|kind| meta["kind"] == *kind)?,
        started: Mutex::new(meta["started"].as_str().map(str::to_string)),
        finished: Mutex::new(meta["finished"].as_str().map(str::to_string)),
        steps: AtomicUsize::new(meta["steps"].as_u64().unwrap_or(0) as usize),
        round: AtomicUsize::new(about["round"].as_u64().unwrap_or(0) as usize),
        transcript: Mutex::new(meta["transcript"].as_array().cloned().unwrap_or_default()),
        usage: Mutex::new(meta["usage"].clone()),
        ..Agent::default()
    };
    *agent.inbox.get_mut().unwrap() = meta["inbox"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let said = item["text"].as_str()?;
            let new = Inbox::new(super::text("edith.sub.message", &[("text", said.to_string())]), said);
            // id 不变：界面上看着的那条照样撤得掉
            Some(Inbox { id: item["id"].as_str().map_or(new.id, str::to_string), ..new })
        })
        .collect();
    *agent.told.get_mut().unwrap() =
        meta["told"].as_array().into_iter().flatten().filter_map(|said| said.as_str().map(str::to_string)).collect();
    // 断在半路的 stored 里已经标成没做成
    *agent.state.get_mut().unwrap() = match meta["state"].as_str()? {
        "done" => State::Done,
        "stopped" => State::Stopped,
        _ => State::Failed,
    };
    let round = *agent.round.get_mut();
    let recorder = agent.recorder.get_mut().unwrap();
    for (at, piece) in agent.transcript.get_mut().unwrap().iter().enumerate() {
        if at == round {
            recorder.mark();
        }
        if piece["apart"] == true {
            recorder.apart();
        }
        for event in happened(piece) {
            recorder.on(&event);
        }
    }
    if agent.transcript.get_mut().unwrap().len() <= round {
        recorder.mark();
    }
    Some(agent)
}

/// 运行记录里的一段当时是怎样的
fn happened(piece: &Value) -> Vec<Event> {
    let text = |key: &str| piece[key].as_str().unwrap_or("").to_string();
    match piece["type"].as_str() {
        Some("text") => vec![Event::Text(text("text"))],
        Some("thinking") => vec![Event::Thinking(text("text"))],
        Some("tool") => {
            let mut events = vec![Event::Tool { id: text("call"), name: text("name"), arguments: piece["arguments"].clone() }];
            if piece["status"] != "running" {
                events.push(Event::Result {
                    id: text("call"),
                    name: text("name"),
                    ok: piece["status"] == "succeeded",
                    text: text("result"),
                    lines: None,
                    media: Vec::new(),
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

/// 接回来的一个摆成现在的样子，它在等的那几个交给它。flow：工作流的一步
fn ready(member: &mut Member, flow: bool) {
    let Member { agent, paused, under, .. } = member;
    if paused.is_some() {
        *agent.state.lock().unwrap() = State::Running;
        agent.reply.lock().unwrap().clear();
    } else if flow && agent.started.lock().unwrap().is_none() && agent.finished.lock().unwrap().is_none() {
        // 工作流里还没轮到的
        *agent.state.lock().unwrap() = State::Waiting;
        agent.reply.lock().unwrap().clear();
        *agent.activity.lock().unwrap() = json!({ "kind": "queued" });
    } else {
        agent.finished.lock().unwrap().get_or_insert_with(now);
        // 打回时它原来的对话没留下：任务、它交的
        let reply = agent.reply.lock().unwrap().clone();
        let task = text("edith.sub.task", &[("task", agent.task.clone()), ("background", String::new()), ("now", mind::now_note())]);
        *agent.history.lock().unwrap() = vec![json!({ "role": "user", "content": task }), json!({ "role": "assistant", "content": reply })];
    }
    publish(agent);
    under.iter_mut().for_each(|one| ready(one, false));
    *agent.under.lock().unwrap() = std::mem::take(under).into_iter().map(|one| (one.agent, one.paused)).collect();
}

/// 认领回来的接着做（会话已经接好了）
pub fn go_on(groups: Vec<Group>) {
    for Group { key, plan, mut members } in groups {
        let flow = key.starts_with(FLOW);
        members.iter_mut().for_each(|member| ready(member, flow));
        if flow {
            let (agents, paused): (Vec<_>, Vec<_>) = members.into_iter().map(|member| (member.agent, member.paused)).unzip();
            run_flow_apart(plan, agents, paused);
            continue;
        }
        if !key.is_empty() {
            let (waiting, over): (Vec<_>, Vec<_>) = members.iter().partition(|member| member.paused.is_some());
            let done = over.iter().map(|member| (member.agent.id.clone(), report(&member.agent))).collect();
            let waiting = waiting.iter().map(|member| member.agent.id.clone()).collect();
            BATCHES.lock().unwrap().insert(key.clone(), (waiting, done, header(&key)));
        }
        for Member { agent, paused, .. } in members {
            if let Some(paused) = paused {
                run_apart(agent, Start::Again(paused), (!key.is_empty()).then(|| key.clone()));
            }
        }
    }
}

/// 接着做的停下了、不问了：等着的那件划掉
pub(super) fn no_longer(agent: &Agent, waiting: &[Value]) {
    waiting.iter().for_each(|one| expect(agent, one, false));
    *agent.asking.lock().unwrap() = Value::Null;
}
