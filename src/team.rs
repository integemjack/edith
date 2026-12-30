//! 子智能体和工作流（照 Friday 的 AgentTeamTools、SubAgentRunner、Workflow；规则在 friday-core 的 agents、delivery、liveness）：
//! - delegate_task / run_parallel_tasks：派临时子 Agent。主智能体派的在后台跑，立刻返回 id，做完结果作为一段话交回这个会话
//!   （正在干活就补充进这一轮，闲着就开始新的一轮去验收）；子 Agent 往下派的等它们做完再返回（最多 MAX_DEPTH 层）；
//! - run_workflow：主智能体定好流程（目标 + 步骤：任务、验收标准、依赖），依赖都做完的步骤同时开始（并联），写了 after 的
//!   等前面做完、带着它们的结果再开始（串联），前置没做成的不做；全部结束后各步结果连同验收标准一起交回验收；
//! - rework_agent：验收不合格打回，原来那个子 Agent 带着它的上下文接着改；同一轮打回的几个都改完一起交回；
//! - read_agent_log、message_agent、stop_agent：看运行记录、追加指示、停掉。
//!
//! 子 Agent 交回之前自己查一遍（checks.rs：没写结果、只说下一步、只交方案、写完没验证 → 原地打回），交给上级的结果后面附验收提示。
//! 派几个就同时跑几个，请求模型时按那家的限流排队（gate.rs）。子 Agent 只在这个进程里活着（打回要它原来的上下文），
//! 停在那儿等人时大脑没了的，连同正等着它的上级，再起来接着等（revive.rs）；给界面看的（Friday 的 Agent 树、卡片里的运行记录）另外推事件、存一份：`agent`（谁、谁派的、哪个调用派的、在做什么）、
//! `agent.event`（它的每一块字、每个工具），状态一变就把运行记录存进 `<项目数据目录>/agents/<会话>/<id>.json`；`agents.list` 列在跑的。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use friday_core::agents;
use friday_core::prompts::{self, Args};
use serde_json::{Map, Value, json};

use crate::brain::{self, Context, Event};
use crate::checks::{self, Recorder};
use crate::home::{self, Model};
use crate::mind::{self, Origin, Urgency};
use crate::permissions::Tools;
use crate::tools::Outcome;

#[path = "revive.rs"]
mod revive;
pub use revive::{Group, about, claim, forget, go_on, held, waits};
use revive::{Start, handed, note_down};

/// 最多几层（主智能体是第 0 层）
pub const MAX_DEPTH: usize = 3;
/// 一直给的派发工具（其余的按需取回：deferred.rs）
pub const ALWAYS: &[&str] = &["delegate_task"];

/// 这一轮一直给的派发工具：ALWAYS；按工作流做时主智能体还有 run_workflow（不用先取回）
pub fn always(context: &Context) -> Vec<&'static str> {
    let mut list = ALWAYS.to_vec();
    if context.me.is_none() && context.prefs.workflow() {
        list.push("run_workflow");
    }
    list
}
/// 派子智能体的工具
pub const TOOLS: &[&str] =
    &["delegate_task", "run_parallel_tasks", "run_workflow", "rework_agent", "read_agent_log", "message_agent", "stop_agent"];

/// 正在干活的是哪个子智能体（Context 里带着；主智能体是 None）
#[derive(Debug, Clone, Default)]
pub struct Me {
    pub id: String,
    pub name: String,
    pub role: String,
    pub task: String,
    pub depth: usize,
    /// 现成的子智能体限定了能用的工具（None = 和主智能体一样）
    pub tools: Option<Vec<String>>,
    /// 这段对话选着的模型、思考档：它再往下派时照这个挑，不照它自己的
    pub chat: brain::Prefs,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum State {
    #[default]
    Waiting,
    Running,
    Done,
    Failed,
    Stopped,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            State::Waiting => "awaitingApproval",
            State::Running => "running",
            State::Done => "succeeded",
            State::Failed | State::Stopped => "failed",
        }
    }

    /// 给界面看的状态（agent 事件、agents.list）
    fn name(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Stopped => "stopped",
        }
    }
}

#[derive(Default)]
struct Agent {
    id: String,
    name: String,
    role: String,
    /// 派它时点名的现成子智能体限定的工具
    allowed: Option<Vec<String>>,
    /// 派给它的任务（自己查、验收提示按它）
    task: String,
    session: String,
    /// 上级是哪个子智能体（主智能体派的是 None）
    parent: Option<String>,
    depth: usize,
    cwd: PathBuf,
    /// 派它的那一轮的权限、来源（审批问谁看它）
    tools: Tools,
    origin: String,
    /// 派它的那一轮按什么来（权限模式；模型、思考档位照 staff::assign 定的）
    prefs: brain::Prefs,
    /// 这段对话选着的（它再往下派时照这个挑）
    chat: brain::Prefs,
    /// 通知记在哪一轮（打回时换成打回它的那一轮）
    turn: Mutex<String>,
    deadline: Option<u64>,
    state: Mutex<State>,
    /// 最后交出的话（工作流把它交给后面的步骤）
    reply: Mutex<String>,
    history: Mutex<Vec<Value>>,
    recorder: Mutex<Recorder>,
    cancel: Mutex<Arc<AtomicBool>>,
    /// 用户停下整段会话时停的：交回只记下，不叫醒主智能体
    quiet: AtomicBool,
    /// 等它做完当前这一步再看的话（追加指示、到时限的提醒）
    inbox: Mutex<Vec<Inbox>>,
    /// 要交回了，再说它看不到：拿着 inbox 看、改
    shut: AtomicBool,
    /// 报状态一次一份：不然先算好的后报出去，界面、存着的就停在旧的
    telling: Mutex<()>,
    /// 说给它、它看过的（断了要重派时上级得知道）
    told: Mutex<Vec<String>>,
    /// 派它的那个工具调用（上级运行记录里的 delegate_task / run_parallel_tasks / run_workflow 的调用 id）、它是那一批里第几个、哪种派法
    call: String,
    slot: usize,
    kind: &'static str,
    started: Mutex<Option<String>>,
    finished: Mutex<Option<String>>,
    /// 调过几次工具、现在在做什么（{kind: generating / tool / queued, title}）
    steps: AtomicUsize,
    activity: Mutex<Value>,
    /// 给界面看的运行记录：[{type: text / thinking, text} | {type: tool, call, name, arguments, status, result}]，都带 at（Unix 毫秒）、ms（多久）
    transcript: Mutex<Vec<Value>>,
    /// 这一次（派、打回）从运行记录的第几段开始
    round: AtomicUsize,
    /// 最近写的那段从第几段开始（同 Recorder 的 piece）
    piece: AtomicUsize,
    /// 用的哪个模型、各段请求加起来用了多少（mind::whole_turn）
    usage: Mutex<Value>,
    /// 停下来等用户的那件（事件的样子，没有是空的）
    asking: Mutex<Value>,
    /// 边做边记的那份（revive.rs）
    draft: Mutex<Option<Arc<crate::draft::Draft>>>,
    /// 大脑断的时候它正等着的那几个、停在哪（没停着的已经有结果了）：接着做到派活那一步时等它们，不重新派
    under: Mutex<Vec<Under>>,
}

type Under = (Arc<Agent>, Option<Box<crate::draft::Paused>>);

/// 一条等着它看的话：id（界面上拿掉用）、给模型的那段、原话（给界面看；系统自己加的提醒是空的，不列）
struct Inbox {
    id: String,
    prompt: String,
    text: String,
}

impl Inbox {
    fn new(prompt: String, text: &str) -> Inbox {
        Inbox { id: uuid::Uuid::new_v4().simple().to_string(), prompt, text: text.to_string() }
    }
}

impl Agent {
    /// 说给它，回这条的 id；已经交回、正要交回的说不了
    fn tell(&self, message: &str) -> Option<String> {
        let item = Inbox::new(text("edith.sub.message", &[("text", message.to_string())]), message);
        let id = item.id.clone();
        {
            let mut inbox = self.inbox.lock().unwrap();
            let open = match *self.state.lock().unwrap() {
                State::Waiting => true,
                State::Running => !self.shut.load(Ordering::Relaxed),
                _ => false,
            };
            if !open {
                return None;
            }
            inbox.push(item);
        }
        publish(self);
        Some(id)
    }

    /// 说给它的，它要看了
    fn heard(&self) -> Vec<Inbox> {
        let taken = std::mem::take(&mut *self.inbox.lock().unwrap());
        self.read(&taken);
        taken
    }

    fn read(&self, taken: &[Inbox]) {
        if !taken.is_empty() {
            self.told.lock().unwrap().extend(taken.iter().map(|item| item.text.clone()).filter(|said| !said.is_empty()));
            publish(self);
        }
    }

    /// 写着最后那段话（那段在等额度、等网也是）时说给它的：它还没看到，得接着做一段，回那段的开头。
    /// last：没有就要交回了，不再收
    fn late(&self, last: bool) -> Option<String> {
        let taken = {
            let mut inbox = self.inbox.lock().unwrap();
            if inbox.iter().all(|item| item.text.is_empty()) {
                if last {
                    self.shut.store(true, Ordering::Relaxed);
                    inbox.clear();
                }
                return None;
            }
            std::mem::take(&mut *inbox)
        };
        self.read(&taken);
        let (said, warned): (Vec<&Inbox>, Vec<&Inbox>) = taken.iter().partition(|item| !item.text.is_empty());
        let said = said.iter().map(|item| item.text.as_str()).collect::<Vec<_>>().join("\n");
        let warned = warned.iter().map(|item| format!("\n{}", item.prompt)).collect::<String>();
        Some(text("edith.sub.late", &[("text", said)]) + &warned)
    }
}

static AGENTS: LazyLock<Mutex<HashMap<String, Arc<Agent>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// 在跑的工作流：id → (会话, 停下的标记)
type Running = HashMap<String, (String, Arc<AtomicBool>)>;
static WORKFLOWS: LazyLock<Mutex<Running>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// 会话里还有几件后台的事没交回（交回时会话已经在干活了才减：命令行等它们都交回再退出）
static PENDING: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// 一起交回的一批（同一轮打回的、一次并联派出的）：键 → (还在做的 id, 做完的结果, 交回时的开头那段提示词)
type Batch = (HashSet<String>, Vec<(String, String)>, &'static str);
static BATCHES: LazyLock<Mutex<HashMap<String, Batch>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn pending(session: &str, change: isize) {
    let mut all = PENDING.lock().unwrap();
    let count = all.entry(session.to_string()).or_default();
    *count = (*count as isize + change).max(0) as usize;
}

/// 上一个大脑派出去、没交回就没了的这几个：补进历史的一句。others：还有别的在接着做
pub fn lost(session: &str, ids: &[String], others: bool) -> Option<String> {
    let known = stored(session, &[], usize::MAX);
    // 发给别的会话、还没回话的
    let asked = ids.iter().filter_map(|id| id.strip_prefix(crate::between::TICKET)?.split(':').next()).map(|id| {
        let title = crate::sessions::head_of(id).map(|session| session.title.clone()).unwrap_or_default();
        format!("- 会话「{title}」（{}）没回话", id.get(..8).unwrap_or(id))
    });
    let lines: Vec<String> = ids
        .iter()
        .filter_map(|id| known.iter().find(|agent| agent["id"] == id.as_str()))
        .map(|agent| {
            let field = |key: &str| agent[key].as_str().unwrap_or("").trim().to_string();
            if agent["state"] == "done" {
                let result = friday_core::liveness::clip_result(&field("reply"), &field("id"), &home::project_dir().join("agents"));
                return format!("- 「{}」做完了，结果：{result}", field("name"));
            }
            let task: String = field("task").lines().next().unwrap_or("").chars().take(200).collect();
            let said = [&agent["told"], &agent["inbox"]].into_iter().flat_map(|list| list.as_array().into_iter().flatten());
            let said: Vec<String> = said
                .filter_map(|one| one.as_str().or(one["text"].as_str()))
                .map(|said| format!("「{}」", said.chars().take(200).collect::<String>()))
                .collect();
            let said = if said.is_empty() { String::new() } else { format!("。中途补给它的话：{}", said.concat()) };
            format!("- 「{}」没做完。任务：{task}{said}", field("name"))
        })
        .chain(asked)
        .collect();
    let others = if others { text("edith.team.lost-others", &[]) } else { String::new() };
    (!lines.is_empty()).then(|| text("edith.team.lost", &[("agents", lines.join("\n")), ("others", others)]))
}

/// 停下这个会话派出去的全部子智能体、工作流（用户停下这一轮时）
pub fn stop_session(session: &str) {
    for agent in AGENTS.lock().unwrap().values().filter(|agent| agent.session == session) {
        agent.quiet.store(true, Ordering::Relaxed);
        agent.cancel.lock().unwrap().store(true, Ordering::Relaxed);
    }
    for (owner, flag) in WORKFLOWS.lock().unwrap().values() {
        if owner == session {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// 会话删了：它派过的也不再列（还没停下来的不动）
pub fn removed(session: &str) {
    if !busy(session) {
        AGENTS.lock().unwrap().retain(|_, agent| agent.session != session);
    }
}

/// 这个会话还有子智能体、工作流在后台没交回
pub fn busy(session: &str) -> bool {
    out(session) > 0
}

/// 没交回的都停在那儿等着（见 mind::only_waits）
pub fn only_waits(session: &str, standing: &HashSet<PathBuf>) -> bool {
    let agents = AGENTS.lock().unwrap();
    let mut running = agents.values().filter(|agent| agent.session == session && *agent.state.lock().unwrap() == State::Running).peekable();
    !busy(session) || running.peek().is_some() && running.all(|agent| standing.contains(&revive::path(agent)))
}

/// 还有几件没交回
pub fn out(session: &str) -> usize {
    PENDING.lock().unwrap().get(session).copied().unwrap_or(0)
}

pub fn text(key: &str, pairs: &[(&str, String)]) -> String {
    let args: Args = pairs.iter().map(|(name, value)| (name.to_string(), value.clone())).collect();
    prompts::text(key, &args, None)
}

// MARK: - 系统提示、工具定义

/// 子智能体的系统提示
pub fn instructions(cwd: &Path, me: &Me) -> String {
    let tail = if me.depth >= MAX_DEPTH {
        text("edith.sub.solo", &[])
    } else if me.depth >= 2 {
        text("edith.sub.deep", &[("depth", me.depth.to_string())])
    } else {
        text("edith.sub.nest", &[])
    };
    let role = if me.role.trim().is_empty() { text("edith.sub.default-role", &[]) } else { me.role.clone() };
    text(
        "edith.sub",
        &[
            ("name", me.name.clone()),
            ("role", role),
            ("tail", tail),
            ("limit", friday_core::liveness::RESULT_LIMIT.to_string()),
            ("cwd", cwd.to_string_lossy().into_owned()),
            ("os", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)),
            ("shell", crate::tools::shell_title()),
        ],
    )
}

/// 这一轮能用的派发工具：主智能体全部；子智能体没到最深一层的能往下派（等结果）、打回、看记录
pub fn available(context: &Context) -> Vec<&'static str> {
    match &context.me {
        None => TOOLS.to_vec(),
        Some(me) if me.depth < MAX_DEPTH => vec!["delegate_task", "run_parallel_tasks", "rework_agent", "read_agent_log"],
        Some(_) => Vec::new(),
    }
}

/// 派活工具的说明：几处看「子智能体用哪个模型」怎么设的（按活挑时列出有哪些模型、有 engine 这一项）
struct Words {
    chooses: bool,
    pool: String,
}

impl Words {
    fn describe(&self, tool: &str, param: &str) -> String {
        let key = if param.is_empty() { format!("tool.{tool}") } else { format!("tool.{tool}.{param}") };
        let hint = if param.is_empty() { self.pool.clone() } else { String::new() };
        let tail = match param.contains('.') {
            true => "tool-part.item-work",
            false => "tool-part.work",
        };
        let how = if self.chooses { "choose" } else { "fixed" };
        let tail = if param.ends_with("work") { text(&format!("{tail}.{how}"), &[]) } else { String::new() };
        let field = if self.chooses { "engine?, " } else { "" };
        text(&key, &[("engineHint", hint), ("workTail", tail), ("engineField", field.to_string())])
    }

    fn string(&self, tool: &str, param: &str) -> Value {
        json!({ "type": "string", "description": self.describe(tool, param) })
    }

    fn one_of(&self, tool: &str, param: &str, values: &[&str]) -> Value {
        json!({ "type": "string", "enum": values, "description": self.describe(tool, param) })
    }

    fn function(&self, name: &str, properties: Value, required: &[&str]) -> Value {
        json!({ "type": "function", "function": {
            "name": name,
            "description": self.describe(name, ""),
            "parameters": { "type": "object", "properties": properties, "required": required },
        }})
    }
}

/// 派发工具的定义（说明来自 prompts-tools.md）
pub fn specs(context: &Context) -> Vec<Value> {
    let names = available(context);
    if names.is_empty() {
        return Vec::new();
    }
    let (chooses, ready) = (crate::staff::chooses(), !crate::subagents::all().is_empty());
    let words = Words { chooses, pool: crate::staff::pool() };
    let item = |tool: &str, prefix: &str| {
        let key = |name: &str| if prefix.is_empty() { name.to_string() } else { format!("{prefix}.{name}") };
        let mut item = json!({
            "task": words.string(tool, &key("task")),
            "name": words.string(tool, &key("name")),
            "role": words.string(tool, &key("role")),
            "work": words.one_of(tool, &key("work"), &["look", "change", "hard"]),
            "thinking": words.one_of(tool, &key("thinking"), &["off", "low", "medium", "high"]),
        });
        if chooses {
            item["engine"] = words.string(tool, &key("engine"));
        }
        if ready {
            item["subagent_type"] = words.string(tool, &key("subagent_type"));
        }
        item
    };
    let mut delegate = item("delegate_task", "");
    delegate["deadline_seconds"] = json!({ "type": "integer", "description": words.describe("delegate_task", "deadline_seconds") });
    let mut step = item("run_workflow", "steps");
    step["id"] = words.string("run_workflow", "steps.id");
    step["check"] = words.string("run_workflow", "steps.check");
    step["after"] = json!({ "type": "array", "items": { "type": "string" }, "description": words.describe("run_workflow", "steps.after") });
    names
        .into_iter()
        .map(|name| match name {
            "delegate_task" => words.function(name, delegate.clone(), &["task"]),
            "run_parallel_tasks" => words.function(
                name,
                json!({
                    "tasks": { "type": "array", "description": words.describe(name, "tasks"),
                               "items": { "type": "object", "properties": item(name, "tasks"), "required": ["task"] } },
                    "deadline_seconds": { "type": "integer", "description": words.describe(name, "deadline_seconds") },
                }),
                &["tasks"],
            ),
            "run_workflow" => words.function(
                name,
                json!({
                    "goal": words.string(name, "goal"),
                    "steps": { "type": "array", "description": words.describe(name, "steps"),
                               "items": { "type": "object", "properties": step.clone(), "required": ["id", "task", "check"] } },
                }),
                &["goal", "steps"],
            ),
            "rework_agent" => words.function(
                name,
                json!({ "id": words.string(name, "id"), "feedback": words.string(name, "feedback") }),
                &["id", "feedback"],
            ),
            "read_agent_log" => words.function(
                name,
                json!({ "id": words.string(name, "id"), "offset": { "type": "integer", "description": words.describe(name, "offset") } }),
                &["id"],
            ),
            "message_agent" => words.function(
                name,
                json!({ "id": words.string(name, "id"), "message": words.string(name, "message") }),
                &["id", "message"],
            ),
            _ => words.function(name, json!({ "id": words.string(name, "id") }), &["id"]),
        })
        .collect()
}

// MARK: - 派、跑

/// 这一轮有没有这个工具（现成子智能体的 tools 换叫法、丢掉没有的用）
fn known_tool(context: &Context, name: &str) -> bool {
    crate::tools::BUILTINS.contains(&name)
        || TOOLS.contains(&name)
        || [crate::memory::SAVE, crate::memory::SEARCH, crate::skills::USE].contains(&name)
        || crate::deferred::available(context).iter().any(|spec| spec["function"]["name"] == name)
}

/// 点名的现成子智能体、模型都有（没有的回给模型，列出有的）
fn check_types(specs: &[&Value], context: &Context) -> Result<(), String> {
    for spec in specs {
        crate::subagents::resolve(spec.get("agentType").and_then(Value::as_str), &|tool| known_tool(context, tool))?;
        crate::staff::assign(chat(context), spec, "")?;
    }
    Ok(())
}

/// 这段对话选着的模型、思考档（子智能体往下派时不照它自己的）
fn chat(context: &Context) -> &brain::Prefs {
    context.me.as_ref().map_or(&context.prefs, |me| &me.chat)
}

/// 照派发的参数建一个子智能体（还没开始跑）
/// 派出一个子 Agent。call：派它的工具调用 id；slot：那一批里第几个；kind：delegate / parallel / workflow
fn create(spec: &Value, context: &Context, cwd: &Path, call: &str, slot: usize, kind: &'static str) -> Arc<Agent> {
    let field = |key: &str| spec.get(key).and_then(Value::as_str).filter(|value| !value.trim().is_empty());
    let task = field("task").unwrap_or("").to_string();
    let used: HashSet<String> =
        AGENTS.lock().unwrap().values().filter(|agent| agent.session == context.session).map(|agent| agent.name.clone()).collect();
    // 点名了现成的子智能体：角色、能用的工具照它的文件（派之前 check_types 查过名字）
    let definition = crate::subagents::resolve(field("agentType"), &|tool| known_tool(context, tool)).ok().flatten();
    let short = definition.as_ref().map(|definition| definition.agent.short_name.clone());
    let header = definition.as_ref().map_or("", |definition| definition.agent.model.as_str());
    let prefs = crate::staff::assign(chat(context), spec, header).unwrap_or_else(|_| chat(context).clone());
    let name = agents::agent_name(field("name"), short.as_deref(), field("role"), &task, &used);
    let agent = Arc::new(Agent {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name,
        role: crate::subagents::composed_role(definition.as_ref(), field("role").unwrap_or("")),
        allowed: definition.and_then(|definition| definition.tools),
        task,
        session: context.session.clone(),
        parent: context.me.as_ref().map(|me| me.id.clone()),
        depth: context.me.as_ref().map_or(1, |me| me.depth + 1),
        cwd: cwd.to_path_buf(),
        tools: context.tools.clone(),
        origin: context.origin.clone(),
        prefs,
        chat: chat(context).clone(),
        turn: Mutex::new(context.turn.clone()),
        deadline: spec.get("deadline_seconds").and_then(Value::as_u64).filter(|seconds| *seconds > 0),
        call: call.to_string(),
        slot,
        kind,
        activity: Mutex::new(json!({ "kind": "queued" })),
        ..Agent::default()
    });
    AGENTS.lock().unwrap().insert(agent.id.clone(), agent.clone());
    publish(&agent);
    agent
}

fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// 停下来等人了（what：等用户批的那件；等额度的没有）：到现在的先存下来。等到了是空的
pub fn asks_for(id: &str, what: Value) {
    let agent = AGENTS.lock().unwrap().get(id).cloned();
    if let Some(agent) = agent {
        *agent.asking.lock().unwrap() = what;
        publish(&agent);
    }
}

/// 派出去的停着等用户的那几件
pub fn asking(session: &str) -> Vec<Value> {
    let agents: Vec<Arc<Agent>> = AGENTS.lock().unwrap().values().filter(|agent| agent.session == session).cloned().collect();
    agents.iter().map(|agent| agent.asking.lock().unwrap().clone()).filter(|asking| !asking.is_null()).collect()
}

/// 派出去的在等额度的那几个
pub fn resting(session: &str) -> Vec<Value> {
    let agents: Vec<Arc<Agent>> = AGENTS.lock().unwrap().values().filter(|agent| agent.session == session).cloned().collect();
    let one = |agent: &Arc<Agent>| {
        let activity = agent.activity.lock().unwrap();
        (activity["kind"] == "quota").then(|| json!({ "agent": agent.id, "kind": activity["of"], "resumeAt": activity["resumeAt"] }))
    };
    agents.iter().filter_map(one).collect()
}

/// 请求模型要排队了 / 轮到了：界面上标成等着
pub fn queued(id: &str, waiting: bool) {
    let Some(agent) = AGENTS.lock().unwrap().get(id).cloned() else { return };
    *agent.activity.lock().unwrap() = json!({ "kind": if waiting { "queued" } else { "generating" } });
    publish(&agent);
}

/// 给界面看的：谁、谁派的、哪个调用派的、状态、在做什么
fn meta(agent: &Agent) -> Value {
    let (state, activity) = (*agent.state.lock().unwrap(), agent.activity.lock().unwrap().clone());
    let state = if state == State::Running && activity["kind"] == "queued" { State::Waiting } else { state };
    json!({
        "id": agent.id,
        "name": agent.name,
        "role": agent.role,
        "task": agent.task,
        "session": agent.session,
        "parent": agent.parent,
        "call": agent.call,
        "slot": agent.slot,
        "kind": agent.kind,
        "depth": agent.depth,
        "state": state.name(),
        "started": *agent.started.lock().unwrap(),
        "finished": *agent.finished.lock().unwrap(),
        "steps": agent.steps.load(Ordering::Relaxed),
        "activity": activity,
        "reply": *agent.reply.lock().unwrap(),
        "usage": *agent.usage.lock().unwrap(),
        "inbox": agent.inbox.lock().unwrap().iter().filter(|item| !item.text.is_empty()).map(|item| json!({ "id": item.id, "text": item.text })).collect::<Vec<_>>(),
    })
}

/// 状态变了：存运行记录（界面重新打开时读）、推 agent 事件。先存：说了做完的，这就没了也查得到
fn publish(agent: &Agent) {
    let _steady = mind::telling();
    let _one = agent.telling.lock().unwrap();
    let turn = agent.turn.lock().unwrap().clone();
    let data = meta(agent);
    let mut stored = data.clone();
    stored["transcript"] = Value::Array(agent.transcript.lock().unwrap().clone());
    stored["told"] = json!(*agent.told.lock().unwrap());
    let dir = home::project_dir().join("agents").join(&agent.session);
    let _ = std::fs::create_dir_all(&dir);
    let _ = home::write_json(&dir.join(format!("{}.json", agent.id)), &stored);
    mind::tell(&agent.session, &turn, "agent", data);
}

/// 它干活时的一步：记进运行记录、推 agent.event；开始 / 用完一个工具时状态也推一下
fn record(agent: &Agent, event: &Event) {
    if let Event::Stats(last) = event {
        let mut usage = agent.usage.lock().unwrap();
        *usage = mind::whole_turn(&usage, last);
        return;
    }
    let steady = mind::telling();
    let now = mind::now_ms();
    let lasted = |piece: &Value| json!(now - piece["at"].as_i64().unwrap_or(now));
    let (kind, data) = {
        let mut transcript = agent.transcript.lock().unwrap();
        // 打回接着做的、重写的，不接在上一次写的后面
        let start = agent.round.load(Ordering::Relaxed).max(agent.piece.load(Ordering::Relaxed));
        let fresh = transcript.len() <= start;
        match event {
            Event::Text(text) | Event::Thinking(text) => {
                let kind = if matches!(event, Event::Text(_)) { "text" } else { "thinking" };
                let apart = fresh && !transcript.is_empty();
                // 不认 apart 的照样往后接，隔开一行
                let gap = if apart && transcript.last().is_some_and(|last| last["type"] == kind) { "\n\n" } else { "" };
                match transcript.last_mut().filter(|_| !fresh) {
                    Some(last) if last["type"] == kind => {
                        if let Value::String(existing) = &mut last["text"] {
                            existing.push_str(text);
                        }
                        last["ms"] = lasted(last);
                    }
                    _ => transcript.push(json!({ "type": kind, "text": text, "at": now, "ms": 0 })),
                }
                let mut data = json!({ "text": format!("{gap}{text}") });
                if apart {
                    data["apart"] = json!(true);
                    transcript.last_mut().unwrap()["apart"] = json!(true);
                }
                (kind, data)
            }
            Event::Tool { id, name, arguments } => {
                transcript
                    .push(json!({ "type": "tool", "call": id, "name": name, "arguments": arguments, "status": "running", "result": "", "at": now }));
                ("tool", json!({ "id": id, "name": name, "arguments": arguments }))
            }
            Event::Result { id, name, ok, text, lines, media } => {
                let lines = lines.map(|[added, removed]| json!({ "added": added, "removed": removed }));
                if let Some(tool) = transcript.iter_mut().rev().find(|piece| piece["type"] == "tool" && piece["call"] == json!(id)) {
                    tool["status"] = json!(if *ok { "succeeded" } else { "failed" });
                    tool["result"] = json!(text);
                    tool["ms"] = lasted(tool);
                    if let Some(lines) = &lines {
                        tool["lines"] = lines.clone();
                    }
                    if !media.is_empty() {
                        tool["media"] = json!(media);
                    }
                }
                let mut data = json!({ "id": id, "name": name, "ok": ok, "text": text });
                if let Some(lines) = lines {
                    data["lines"] = lines;
                }
                if !media.is_empty() {
                    data["media"] = json!(media);
                }
                ("result", data)
            }
            Event::Notice(text) => ("notice", json!({ "text": text })),
            Event::Quota { text, kind, resume_at } => ("notice", json!({ "text": text, "quota": { "kind": kind, "resumeAt": resume_at } })),
            _ => return,
        }
    };
    let turn = agent.turn.lock().unwrap().clone();
    mind::tell(&agent.session, &turn, "agent.event", json!({ "agent": agent.id, "type": kind, "data": data }));
    drop(steady);
    match event {
        Event::Tool { name, .. } => {
            agent.steps.fetch_add(1, Ordering::Relaxed);
            *agent.activity.lock().unwrap() = json!({ "kind": "tool", "title": name });
            publish(agent);
        }
        Event::Result { .. } => {
            *agent.activity.lock().unwrap() = json!({ "kind": "generating" });
            publish(agent);
        }
        Event::Quota { kind, resume_at, .. } => {
            *agent.activity.lock().unwrap() = json!({ "kind": "quota", "of": kind, "resumeAt": resume_at });
            publish(agent);
        }
        _ => {}
    }
}

/// agents.list：在跑的（和这个进程里跑过的）子 Agent，带运行记录。session：只要这段会话的，以前的进程跑过的（存着的运行记录）也算上
/// 做完的只给最近 last 个（没做完的都给）：用得久的会话派过很多，不全读一遍。
/// 存着的读好了才拿 steady（读盘要一会儿），held 发出去了再放
pub fn list(session: Option<&str>, last: usize, held: &mut Option<mind::Steady>) -> Vec<Value> {
    let known = || -> Vec<Arc<Agent>> {
        let all = AGENTS.lock().unwrap();
        all.values().filter(|agent| session.is_none_or(|session| agent.session == session)).cloned().collect()
    };
    let mut all = session.map(|session| stored(session, &known(), last)).unwrap_or_default();
    *held = Some(mind::steady());
    let mut agents = known();
    agents.sort_by(|a, b| a.started.lock().unwrap().cmp(&b.started.lock().unwrap()));
    let mut room = last;
    let mut here: Vec<Value> = agents
        .iter()
        .rev()
        .filter(|agent| {
            let over = !matches!(*agent.state.lock().unwrap(), State::Waiting | State::Running);
            let keep = !over || room > 0;
            room -= (over && keep) as usize;
            keep
        })
        .map(|agent| {
            let mut value = meta(agent);
            value["transcript"] = Value::Array(agent.transcript.lock().unwrap().clone());
            value
        })
        .collect();
    here.reverse();
    // 读盘的这一会儿派出去的
    all.retain(|old| !agents.iter().any(|agent| old["id"] == agent.id.as_str()));
    all.drain(..all.len().saturating_sub(room));
    all.extend(here);
    all
}

/// 存着的运行记录里、不在 known 里的最近 last 个（按开始的先后）。那个进程没了还记着在跑的是没做完就断了
fn stored(session: &str, known: &[Arc<Agent>], last: usize) -> Vec<Value> {
    // 会话 id 是客户端给的：只认会话 id 的字符，不拿它拼别处的路径
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Vec::new();
    }
    let Ok(files) = std::fs::read_dir(home::project_dir().join("agents").join(session)) else { return Vec::new() };
    let mut files: Vec<PathBuf> = files
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
        .filter(|path| !known.iter().any(|agent| path.file_stem().is_some_and(|name| name == agent.id.as_str())))
        .collect();
    if files.len() > last {
        files.sort_by_cached_key(|path| std::cmp::Reverse(path.metadata().and_then(|file| file.modified()).ok()));
        files.truncate(last);
    }
    let mut all: Vec<Value> = files
        .iter()
        .filter_map(|path| serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok())
        .filter(|agent: &Value| agent["id"].is_string())
        .collect();
    for agent in &mut all {
        if ["waiting", "running"].contains(&agent["state"].as_str().unwrap_or("")) {
            agent["state"] = json!("failed");
            agent["reply"] = json!("EDITH 中途退出了，没做完");
            agent["activity"] = Value::Null;
        }
    }
    all.sort_by(|a, b| a["started"].as_str().cmp(&b["started"].as_str()));
    all
}

/// 这个子 Agent 在哪段会话（权限按它看）
pub fn session_of(id: &str) -> Option<String> {
    AGENTS.lock().unwrap().get(id).map(|agent| agent.session.clone())
}

/// agents.stop：停掉它（它下面的跟着停）；返回名字
pub fn stop(id: &str) -> Option<String> {
    let agent = AGENTS.lock().unwrap().get(id).cloned()?;
    agent.cancel.lock().unwrap().store(true, Ordering::Relaxed);
    Some(agent.name.clone())
}

/// agents.send：给在做的子 Agent 追加指示（同 message_agent），它做完当前这一步就看到；返回 (名字, 这条的 id)
pub fn send(id: &str, message: &str) -> Result<(String, String), String> {
    let agent = AGENTS.lock().unwrap().get(id).cloned().ok_or_else(|| format!("没有子 Agent {id}"))?;
    let item = agent.tell(message).ok_or_else(|| format!("「{}」已经交回了", agent.name))?;
    Ok((agent.name.clone(), item))
}

/// agents.dequeue：拿掉一条它还没看的追加指示
pub fn dequeue(id: &str, item: &str) -> bool {
    let Some(agent) = AGENTS.lock().unwrap().get(id).cloned() else { return false };
    let removed = {
        let mut inbox = agent.inbox.lock().unwrap();
        let before = inbox.len();
        inbox.retain(|entry| entry.id != item);
        inbox.len() != before
    };
    if removed {
        publish(&agent);
    }
    removed
}

fn notice(agent: &Agent, text: String) {
    let turn = agent.turn.lock().unwrap().clone();
    mind::emit(&agent.session, &turn, "notice", json!({ "text": text, "agent": agent.id }));
}

/// 第一条消息：任务 + 用户的原话（子智能体看不到对话）
fn first_prompt(agent: &Agent, task: &str) -> String {
    let request = mind::request_of(&agent.session);
    let background = if request.trim().is_empty() { String::new() } else { text("edith.sub.background", &[("request", request)]) };
    text("edith.sub.task", &[("task", task.to_string()), ("background", background), ("now", mind::now_note())])
}

/// 跑一次（第一次派、打回、接着上次停下的都走这里），等它交回；返回交给上级的话。parent_cancel：上级停下了它也停
fn work(agent: &Arc<Agent>, start: Start, parent_cancel: Option<Arc<AtomicBool>>) -> String {
    // 还没轮到就停了的（工作流里等着的）：标记留着，一开始就停
    let cancel = agent.cancel.lock().unwrap().clone();
    let (prompt, mut paused) = match start {
        Start::New(prompt) => (prompt, None),
        Start::Again(paused) => (String::new(), Some(paused)),
    };
    let waiting = paused.as_ref().map(|paused| paused.waiting.clone()).unwrap_or_default();
    // 上级停下、到了时限：跟着停
    let finished = Arc::new(AtomicBool::new(false));
    // 是不是因为到了时限停的（说法不一样）
    let expired = Arc::new(AtomicBool::new(false));
    {
        let (cancel, finished, agent, expired) = (cancel.clone(), finished.clone(), agent.clone(), expired.clone());
        let deadline = agent.deadline.map(Duration::from_secs);
        std::thread::spawn(move || {
            let mut warned = false;
            // 干了多久：等人批准的不算
            let (mut elapsed, mut seen) = (Duration::ZERO, Instant::now());
            while !finished.load(Ordering::Relaxed) {
                if parent_cancel.as_ref().is_some_and(|parent| parent.load(Ordering::Relaxed)) {
                    cancel.store(true, Ordering::Relaxed);
                }
                if let Some(deadline) = deadline {
                    let since = std::mem::replace(&mut seen, Instant::now()).elapsed();
                    if !asks(&agent) {
                        elapsed += since;
                    }
                    if elapsed >= deadline && !warned {
                        agent.inbox.lock().unwrap().push(Inbox::new(text("edith.sub.deadline", &[]), ""));
                        warned = true;
                    }
                    if elapsed >= deadline + Duration::from_secs(60) && !cancel.load(Ordering::Relaxed) {
                        expired.store(true, Ordering::Relaxed);
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
    let outcome = home::guarded(|| {
        if cancel.load(Ordering::Relaxed) {
            return Err((State::Stopped, "还没开始就被停掉了".to_string()));
        }
        agent.shut.store(false, Ordering::Relaxed);
        *agent.state.lock().unwrap() = State::Running;
        agent.started.lock().unwrap().get_or_insert_with(now);
        // 接着做的停在哪个工具上
        let doing = paused.as_ref().and_then(|paused| paused.calls.first()).map(|call| json!({ "kind": "tool", "title": call["name"] }));
        *agent.activity.lock().unwrap() = doing.unwrap_or_else(|| json!({ "kind": "generating" }));
        if paused.is_none() {
            agent.round.store(agent.transcript.lock().unwrap().len(), Ordering::Relaxed);
            let first = agent.task.lines().next().unwrap_or("").chars().take(60).collect::<String>();
            let again = agent.recorder.lock().unwrap().mark() > 0;
            publish(agent);
            notice(
                agent,
                format!("子 Agent「{}」{}", agent.name, if again { "按验收意见接着改".into() } else { format!("开始：{first}") }),
            );
        } else {
            publish(agent);
            crate::capabilities::settle(&cancel);
        }
        let (mut model, instead) =
            crate::standin::instead(Model::load_engine(agent.prefs.engine.as_deref()).map_err(|error| (State::Failed, error))?);
        if let Some(text) = instead.filter(|_| paused.is_none()) {
            notice(agent, format!("子 Agent「{}」：{text}", agent.name));
        }
        // 第一段请求回来之前也说得出用的哪个
        if agent.usage.lock().unwrap().is_null() {
            *agent.usage.lock().unwrap() = json!({ "model": model.model });
            publish(agent);
        }
        let draft = agent.draft.lock().unwrap().clone();
        // 交回之前自己查的、打回的各是一段：前面几段接上了多少条（draft.keep 按它接着记）
        let before = Arc::new(Mutex::new(Vec::<Value>::new()));
        let context = Context {
            pending: draft.is_some().then(|| before.clone()),
            draft: draft.clone(),
            session: agent.session.clone(),
            prefs: agent.prefs.clone(),
            turn: agent.turn.lock().unwrap().clone(),
            tools: agent.tools.clone(),
            origin: agent.origin.clone(),
            cancel: Some(cancel.clone()),
            me: Some(Me {
                id: agent.id.clone(),
                name: agent.name.clone(),
                role: agent.role.clone(),
                task: agent.task.clone(),
                depth: agent.depth,
                tools: agent.allowed.clone(),
                chat: agent.chat.clone(),
            }),
            instructions: String::new(),
            ..Default::default()
        };
        let mut history = std::mem::take(&mut *agent.history.lock().unwrap());
        let mut message = prompt;
        let mut checked: HashSet<checks::Kind> =
            paused.iter().flat_map(|paused| &paused.said).filter_map(|kind| checks::Kind::named(kind)).collect();
        loop {
            let mut on = |event: Event| {
                agent.recorder.lock().unwrap().on(&event);
                record(agent, &event);
            };
            let mut interject = || agent.heard().into_iter().map(|item| item.prompt).collect();
            let turn = match paused.take() {
                Some(paused) => {
                    let held = (&paused.calls[..], &paused.images[..]);
                    brain::carry_on(&model, history, paused.messages, held, &agent.cwd, &cancel, &context, &mut on, &mut interject)
                }
                None => brain::run(&model, history, &message, &[], &agent.cwd, &cancel, &context, &mut on, &mut interject),
            };
            before.lock().unwrap().extend(turn.appended);
            history = turn.history;
            model = turn.model;
            if turn.stopped {
                *agent.history.lock().unwrap() = history;
                // 交回做到一半的（最后写的那段话），上级拿它接着做
                let partial = agent.recorder.lock().unwrap().reply();
                let mut reason = match agent.deadline.filter(|_| expired.load(Ordering::Relaxed)) {
                    Some(seconds) => format!("到了时限（{seconds} 秒）又过了 60 秒还没交，停掉了"),
                    None => "被停掉了".to_string(),
                };
                if !partial.is_empty() {
                    reason.push_str(&format!("。停下前写到：\n{}", partial.chars().take(1500).collect::<String>()));
                }
                return Err((State::Stopped, reason));
            }
            if let Some(error) = turn.error {
                *agent.history.lock().unwrap() = history;
                return Err((State::Failed, error));
            }
            const HEARD: &str = "收到补充，接着做";
            if let Some(said) = agent.late(false) {
                again(agent, &mut on, HEARD);
                message = said;
                continue;
            }
            // 交回之前自己查一遍：不合格原地打回
            let followup = checks::child_followup(&agent.task, &agent.recorder.lock().unwrap(), &checked);
            match followup {
                Some(followup) => {
                    checked.insert(followup.kind);
                    if let Some(draft) = &draft {
                        draft.said(&[format!("{:?}", followup.kind)]);
                    }
                    again(agent, &mut on, &followup.notice);
                    notice(agent, format!("子 Agent「{}」{}", agent.name, followup.notice));
                    message = followup.prompt;
                }
                None => match agent.late(true) {
                    Some(said) => {
                        again(agent, &mut on, HEARD);
                        message = said;
                    }
                    None => break,
                },
            }
        }
        *agent.history.lock().unwrap() = history;
        Ok(agent.recorder.lock().unwrap().reply())
    })
    .unwrap_or_else(|message| Err((State::Failed, message)));
    finished.store(true, Ordering::Relaxed);
    // 停下的、没做成的也不再收
    {
        let _inbox = agent.inbox.lock().unwrap();
        agent.shut.store(true, Ordering::Relaxed);
    }
    revive::no_longer(agent, &waiting);
    let_go(agent);
    *agent.finished.lock().unwrap() = Some(now());
    *agent.activity.lock().unwrap() = Value::Null;
    let (state, reply, said) = match outcome {
        Ok(reply) => (State::Done, reply, "交回了结果".to_string()),
        Err((state, reason)) => (state, reason.clone(), format!("没做成：{reason}")),
    };
    *agent.state.lock().unwrap() = state;
    *agent.reply.lock().unwrap() = reply;
    publish(agent);
    notice(agent, format!("子 Agent「{}」{said}", agent.name));
    report(agent)
}

/// 正等着人批准：它自己，或者它派出去、在等的那几个都是
fn asks(agent: &Agent) -> bool {
    if !agent.asking.lock().unwrap().is_null() {
        return true;
    }
    let under: Vec<Arc<Agent>> = AGENTS.lock().unwrap().values().filter(|one| one.parent.as_deref() == Some(&agent.id)).cloned().collect();
    let mut running = under.iter().filter(|one| *one.state.lock().unwrap() == State::Running).peekable();
    running.peek().is_some() && running.all(|one| asks(one))
}

/// 接回来了、还没接着等它们就停下了的：下面的跟着停
fn let_go(agent: &Agent) {
    let under = std::mem::take(&mut *agent.under.lock().unwrap());
    for (one, paused) in &under {
        if let Some(paused) = paused {
            revive::no_longer(one, &paused.waiting);
            skip(one, "上级停下了，没接着做");
        }
        let_go(one);
    }
    revive::erase(under.iter().map(|(one, _)| one));
}

/// 子智能体往下派的：一起跑，都做完一起返回。等着的时候大脑没了，下面有停着等人的就都接得回来（revive.rs）
fn together(context: &Context, under: Vec<(Arc<Agent>, Option<Start>)>) -> Outcome {
    for (agent, _) in under.iter().filter(|(_, start)| matches!(start, Some(Start::New(_)))) {
        note_down(agent, "", Value::Null);
    }
    let agents: Vec<Arc<Agent>> = under.iter().map(|(agent, _)| agent.clone()).collect();
    if let Some(draft) = &context.draft {
        draft.awaits(&agents.iter().map(|agent| agent.id.clone()).collect::<Vec<_>>());
    }
    let run = |(agent, start): (Arc<Agent>, Option<Start>)| {
        let cancel = context.cancel.clone();
        std::thread::spawn(move || match start {
            Some(start) => work(&agent, start, cancel),
            None => report(&agent),
        })
    };
    let running: Vec<_> = under.into_iter().map(run).collect();
    let results: Vec<String> = running.into_iter().map(|one| one.join().unwrap_or_default()).collect();
    if let Some(draft) = &context.draft {
        draft.go_on();
    }
    revive::erase(&agents);
    Outcome { ok: true, text: results.join("\n\n") }
}

/// 做完了的交给上级的话
fn report(agent: &Agent) -> String {
    let (reply, id) = (agent.reply.lock().unwrap().clone(), agents::short_id(&agent.id));
    if *agent.state.lock().unwrap() != State::Done {
        return text("edith.sub.failed", &[("name", agent.name.clone()), ("id", id), ("reason", reply)]);
    }
    let hint = checks::review_hint(&agent.task, &reply, agent.recorder.lock().unwrap().latest()).unwrap_or_default();
    let clipped = friday_core::liveness::clip_result(&reply, &agent.id, &home::project_dir().join("agents"));
    text("edith.sub.result", &[("name", agent.name.clone()), ("id", id), ("result", clipped), ("hint", hint)])
}

/// 交回主智能体的会话：正在干活就补充进这一轮，闲着就开始新的一轮
/// turn：派它们的是哪一轮；quiet：用户点了停的，记进历史就行，不然它又自己接着干起来（同 Friday 的 stopWithAgents）
fn deliver(session: &str, report: &str, turn: &str, tools: &Tools, prefs: &brain::Prefs, quiet: bool) {
    let urgency = match mind::working(session).is_some() {
        _ if quiet => Urgency::Note,
        true => Urgency::Interject,
        false => Urgency::Queue,
    };
    let origin = Origin { turns: vec![turn.to_string()], ..Origin::agent(tools.clone(), prefs.clone()) };
    let _ = mind::submit(session, report, origin, urgency, None);
}

fn hand_in(agent: &Agent, report: &str) {
    let turn = agent.turn.lock().unwrap().clone();
    deliver(&agent.session, report, &turn, &agent.tools, &agent.chat, agent.quiet.load(Ordering::Relaxed));
    handed(&agent.session, std::slice::from_ref(&agent.id));
}

/// 接着让它写一段：说一声，字另起一段
fn again(agent: &Agent, on: &mut dyn FnMut(Event), said: &str) {
    agent.recorder.lock().unwrap().apart();
    agent.piece.store(agent.transcript.lock().unwrap().len(), Ordering::Relaxed);
    on(Event::Notice(said.into()));
}

/// 主智能体派的：在后台跑，做完交回
fn background(agent: Arc<Agent>, prompt: String, batch: Option<String>) {
    pending(&agent.session, 1);
    note_down(&agent, batch.as_deref().unwrap_or(""), Value::Null);
    crate::ledger::sent(&agent.session, std::slice::from_ref(&agent.id));
    run_apart(agent, Start::New(prompt), batch);
}

fn run_apart(agent: Arc<Agent>, start: Start, batch: Option<String>) {
    std::thread::spawn(move || {
        let report = work(&agent, start, None);
        match batch {
            Some(key) => finish_batch(&key, &agent, report),
            None => hand_in(&agent, &report),
        }
        pending(&agent.session, -1);
        mind::rested(&agent.session);
    });
}

/// 打回的一个改完了：同一轮打回的都改完才一起交回
fn finish_batch(key: &str, agent: &Agent, report: String) {
    let ready = {
        let mut batches = BATCHES.lock().unwrap();
        let Some((waiting, done, _)) = batches.get_mut(key) else { return hand_in(agent, &report) };
        waiting.remove(&agent.id);
        done.push((agent.id.clone(), report));
        if waiting.is_empty() { batches.remove(key).map(|(_, done, header)| (done, header)) } else { None }
    };
    if let Some((done, header)) = ready {
        let (ids, done): (Vec<String>, Vec<String>) = done.into_iter().unzip();
        let report = if done.len() == 1 {
            done.into_iter().next().unwrap()
        } else {
            text(header, &[("count", done.len().to_string()), ("results", done.join("\n\n"))])
        };
        hand_in(agent, &report);
        handed(&agent.session, &ids);
    }
}

/// 一次并联派出的一批的键（同一轮打回的是「会话:轮」）
const PARALLEL: &str = "parallel:";
/// 工作流的几步
const FLOW: &str = "flow:";

/// 一起交回时的开头那段
fn header(key: &str) -> &'static str {
    if key.starts_with(PARALLEL) { "edith.sub.parallel" } else { "edith.sub.batch" }
}

// MARK: - 工具

fn refuse(message: impl Into<String>) -> Outcome {
    Outcome { ok: false, text: message.into() }
}

/// 按 id（前几位就行）找：同一个会话里、主智能体看自己派的，子智能体看自己派的
fn find(id: &str, context: &Context, any_level: bool) -> Option<Arc<Agent>> {
    let prefix = id.trim().to_lowercase();
    if prefix.chars().count() < 4 {
        return None;
    }
    let mine = context.me.as_ref().map(|me| me.id.clone());
    let all = AGENTS.lock().unwrap();
    let matches: Vec<Arc<Agent>> = all
        .values()
        .filter(|agent| agent.session == context.session && agent.id.starts_with(&prefix))
        .filter(|agent| any_level || agent.parent == mine)
        .cloned()
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

fn specs_of(args: &Map<String, Value>, key: &str) -> Result<Vec<Value>, String> {
    let items = args.get(key).and_then(Value::as_array).filter(|items| !items.is_empty()).ok_or(format!("{key} 要是非空数组"))?;
    let deadline = args.get("deadline_seconds").cloned();
    items
        .iter()
        .map(|item| {
            let object = item.as_object().ok_or("每一项都要是对象")?;
            let mut spec = agents::task_spec(object)?;
            if let Some(deadline) = &deadline {
                spec["deadline_seconds"] = deadline.clone();
            }
            Ok(spec)
        })
        .collect()
}

/// 派发工具（不是返回 None）
/// 派子智能体的工具。call：这个工具调用的 id（界面按它把子 Agent 放在这张卡片里）
pub fn call(name: &str, args: &Map<String, Value>, cwd: &Path, context: &Context, call: &str) -> Option<Outcome> {
    if !TOOLS.contains(&name) {
        return None;
    }
    if !available(context).contains(&name) {
        return Some(refuse(if context.me.is_some() {
            format!("你已经在第 {} 层了，不能用 {name}：自己把任务做完", context.me.as_ref().map_or(0, |me| me.depth))
        } else {
            format!("不能用 {name}")
        }));
    }
    // 大脑断过、接着做的：停在派活（打回）那一步上，派出去的已经接回来了
    if let Some(me) = &context.me {
        let agent = AGENTS.lock().unwrap().get(&me.id).cloned();
        let under = agent.map(|agent| std::mem::take(&mut *agent.under.lock().unwrap())).unwrap_or_default();
        if !under.is_empty() {
            let again = |(agent, paused): Under| (agent, paused.map(Start::Again));
            return Some(together(context, under.into_iter().map(again).collect()));
        }
    }
    Some(match name {
        "delegate_task" => {
            let mut spec = match agents::task_spec(args) {
                Ok(spec) => spec,
                Err(message) => return Some(refuse(message)),
            };
            // task_spec 不带时限
            if let Some(deadline) = args.get("deadline_seconds") {
                spec["deadline_seconds"] = deadline.clone();
            }
            if let Some(me) = &context.me
                && spec["task"].as_str().map(str::trim) == Some(me.task.trim())
            {
                return Some(refuse("派下去的必须比你自己的任务小：不能把你的整个任务原样交给一个下级，自己做"));
            }
            if let Err(message) = check_types(&[&spec], context) {
                return Some(refuse(message));
            }
            let agent = create(&spec, context, cwd, call, 0, "delegate");
            let prompt = first_prompt(&agent, &agent.task);
            if context.me.is_none() {
                background(agent.clone(), prompt, None);
                Outcome {
                    ok: true,
                    text: format!(
                        "已在后台派出子 Agent「{}」（id：{}），做完结果会自动送回来。不用等：先做别的，或者用一两句话告诉用户怎么分的工，然后结束这一轮。",
                        agent.name,
                        agents::short_id(&agent.id)
                    ),
                }
            } else {
                together(context, vec![(agent, Some(Start::New(prompt)))])
            }
        }
        "run_parallel_tasks" => {
            let specs = match specs_of(args, "tasks") {
                Ok(specs) => specs,
                Err(message) => return Some(refuse(message)),
            };
            if let Err(message) = check_types(&specs.iter().collect::<Vec<_>>(), context) {
                return Some(refuse(message));
            }
            let agents: Vec<Arc<Agent>> =
                specs.iter().enumerate().map(|(slot, spec)| create(spec, context, cwd, call, slot, "parallel")).collect();
            if context.me.is_none() {
                let lines: Vec<String> =
                    agents.iter().map(|agent| format!("- 「{}」（id：{}）", agent.name, agents::short_id(&agent.id))).collect();
                // 一起交回：一个个回来各开一轮验收，每轮都要把整段上下文再发一遍
                let key = format!("{PARALLEL}{}", uuid::Uuid::new_v4().simple());
                let ids = agents.iter().map(|agent| agent.id.clone()).collect();
                BATCHES.lock().unwrap().insert(key.clone(), (ids, Vec::new(), header(&key)));
                for agent in &agents {
                    background(agent.clone(), first_prompt(agent, &agent.task), Some(key.clone()));
                }
                Outcome {
                    ok: true,
                    text: format!(
                        "已在后台派出 {} 个子 Agent，全部做完后结果一起送回来：\n{}\n不用等：先做别的，或者用一两句话告诉用户怎么分的工，然后结束这一轮。",
                        agents.len(),
                        lines.join("\n")
                    ),
                }
            } else {
                let start = |agent: Arc<Agent>| {
                    let prompt = first_prompt(&agent, &agent.task);
                    (agent, Some(Start::New(prompt)))
                };
                together(context, agents.into_iter().map(start).collect())
            }
        }
        "run_workflow" => start_workflow(args, context, cwd, call),
        "rework_agent" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let feedback = args.get("feedback").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let Some(agent) = find(id, context, false) else {
                return Some(refuse(format!("没有你派的子 Agent {id}（id 写结果末尾运行记录 id 的前 8 位）")));
            };
            if feedback.is_empty() {
                return Some(refuse("feedback 要写清哪里不合格、要交付什么"));
            }
            if matches!(*agent.state.lock().unwrap(), State::Waiting | State::Running) {
                return Some(refuse(format!("「{}」还在做，没交回结果：要补充要求用 message_agent", agent.name)));
            }
            *agent.turn.lock().unwrap() = context.turn.clone();
            *agent.state.lock().unwrap() = State::Waiting;
            *agent.finished.lock().unwrap() = None;
            *agent.cancel.lock().unwrap() = Arc::new(AtomicBool::new(false));
            agent.quiet.store(false, Ordering::Relaxed);
            *agent.activity.lock().unwrap() = json!({ "kind": "queued" });
            publish(&agent);
            let prompt = text("edith.sub.rework", &[("feedback", feedback)]);
            if context.me.is_none() {
                let key = format!("{}:{}", context.session, context.turn);
                BATCHES
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_insert_with(|| (HashSet::new(), Vec::new(), header(&key)))
                    .0
                    .insert(agent.id.clone());
                background(agent.clone(), prompt, Some(key));
                Outcome {
                    ok: true, text: format!("已打回「{}」，它在后台接着改；这一轮打回的都改完会一起送回来。", agent.name)
                }
            } else {
                together(context, vec![(agent, Some(Start::New(prompt)))])
            }
        }
        "read_agent_log" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let Some(agent) = find(id, context, true) else { return Some(refuse(format!("没有子 Agent {id}"))) };
            let state = *agent.state.lock().unwrap();
            let log = checks::log_text(&agent.name, state.text(), &agent.recorder.lock().unwrap().blocks);
            let offset = args.get("offset").and_then(Value::as_i64);
            Outcome { ok: true, text: friday_core::tool_files::page(&log, offset) }
        }
        "message_agent" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let message = args.get("message").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let Some(agent) = find(id, context, true) else { return Some(refuse(format!("没有子 Agent {id}"))) };
            if agent.tell(&message).is_none() {
                return Some(refuse(format!("「{}」已经交回了：要它改就用 rework_agent", agent.name)));
            }
            Outcome { ok: true, text: format!("已经告诉「{}」，它做完当前这一步就会看到", agent.name) }
        }
        _ => {
            // stop_agent：子智能体，或者整个工作流
            let id = args.get("id").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
            let workflow = WORKFLOWS
                .lock()
                .unwrap()
                .iter()
                .find(|(key, (session, _))| key.starts_with(&id) && id.len() >= 4 && *session == context.session)
                .map(|(_, (_, flag))| flag.clone());
            if let Some(flag) = workflow {
                flag.store(true, Ordering::Relaxed);
                return Some(Outcome {
                    ok: true, text: "工作流停下了：在跑的步骤停掉，没开始的不再做；结束通知会送回来".into()
                });
            }
            let Some(agent) = find(&id, context, true) else { return Some(refuse(format!("没有子 Agent {id}"))) };
            agent.cancel.lock().unwrap().store(true, Ordering::Relaxed);
            Outcome { ok: true, text: format!("「{}」停下了；它的结束通知会送回来", agent.name) }
        }
    })
}

// MARK: - 工作流

/// 任务里说要用前面的结果、却没写 after 的步骤（会和前面的同时开始，拿不到前面的结果）
const UPSTREAM_MARKERS: &[&str] = &[
    "上一步",
    "前一步",
    "上一个步骤",
    "前面的步骤",
    "前面步骤",
    "上面的步骤",
    "上一步骤",
    "之前的步骤",
    "前面整理",
    "上面整理",
    "前一步骤",
    "previous step",
    "prior step",
    "earlier step",
];

fn missing_after(args: &Map<String, Value>) -> Option<String> {
    let steps = args.get("steps")?.as_array()?;
    let ids: Vec<&str> = steps.iter().filter_map(|step| step.get("id").and_then(Value::as_str)).collect();
    steps.iter().enumerate().skip(1).find_map(|(index, step)| {
        let task = step.get("task").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let after = step.get("after").filter(|after| !after.is_null() && after.as_array().is_none_or(|list| !list.is_empty()));
        let id = step.get("id").and_then(Value::as_str).unwrap_or("");
        (after.is_none() && UPSTREAM_MARKERS.iter().any(|marker| task.contains(marker))).then(|| {
            format!(
                "步骤「{id}」的任务里要用前面步骤的结果，却没写 after：没写 after 的步骤一开始就同时做，拿不到前面的结果。要先后做的写上依赖（比如 \"after\": [\"{}\"]），前面的做完、结果会自动附进它的任务；互不依赖的才不写。改好再调 run_workflow",
                ids.get(index - 1).copied().unwrap_or("前一步的 id")
            )
        })
    })
}

fn start_workflow(args: &Map<String, Value>, context: &Context, cwd: &Path, call: &str) -> Outcome {
    if let Some(message) = missing_after(args) {
        return refuse(message);
    }
    let plan = match agents::workflow_plan(args) {
        Ok(plan) => plan,
        Err(message) => return refuse(message),
    };
    let goal = plan["goal"].as_str().unwrap_or("").to_string();
    let steps: Vec<Value> = plan["steps"].as_array().cloned().unwrap_or_default();
    if let Err(message) = check_types(&steps.iter().map(|step| &step["spec"]).collect::<Vec<_>>(), context) {
        return refuse(message);
    }
    // 没起名字的步骤用它的 id（比从任务里截一段好认）
    let agents: Vec<Arc<Agent>> = steps
        .iter()
        .enumerate()
        .map(|(slot, step)| {
            let mut spec = step["spec"].clone();
            if spec.get("name").is_none() {
                spec["name"] = step["key"].clone();
            }
            create(&spec, context, cwd, call, slot, "workflow")
        })
        .collect();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let started_text = agents::workflow_started(
        &id,
        &steps
            .iter()
            .zip(&agents)
            .map(|(step, agent)| json!({ "key": step["key"], "name": agent.name, "card": agent.id, "after": step["after"] }))
            .collect::<Vec<_>>(),
        None,
    );
    pending(&context.session, 1);
    let plan = json!({ "id": id, "goal": goal, "steps": steps });
    for agent in &agents {
        note_down(agent, &format!("{FLOW}{id}"), if agent.slot == 0 { plan.clone() } else { Value::Null });
    }
    crate::ledger::sent(&context.session, &agents.iter().map(|agent| agent.id.clone()).collect::<Vec<_>>());
    let paused = agents.iter().map(|_| None).collect();
    run_flow_apart(plan, agents, paused);
    Outcome { ok: true, text: started_text }
}

/// 在后台把工作流做完、交回。paused：接着做的那几步停在哪（和 agents 一个对一个）
fn run_flow_apart(plan: Value, agents: Vec<Arc<Agent>>, paused: Vec<Option<Box<crate::draft::Paused>>>) {
    let (id, goal) = (plan["id"].as_str().unwrap_or("").to_string(), plan["goal"].as_str().unwrap_or("").to_string());
    let steps: Vec<Value> = plan["steps"].as_array().cloned().unwrap_or_default();
    // 派它们的那一轮的：几步都一样
    let (session, tools, prefs) = (agents[0].session.clone(), agents[0].tools.clone(), agents[0].chat.clone());
    let turn = agents[0].turn.lock().unwrap().clone();
    let stop = Arc::new(AtomicBool::new(false));
    WORKFLOWS.lock().unwrap().insert(id.clone(), (session.clone(), stop.clone()));
    std::thread::spawn(move || {
        run_workflow(&goal, &steps, &agents, paused, &stop);
        WORKFLOWS.lock().unwrap().remove(&id);
        // 用户点了停的：只记下，也别说成「都结束了、等你验收」
        let quiet = agents.iter().any(|agent| agent.quiet.load(Ordering::Relaxed));
        let report = text(if quiet { "edith.workflow.stopped" } else { "edith.workflow.header" }, &[("id", agents::short_id(&id))])
            + "\n"
            + &agents::workflow_report(
                &goal,
                &steps
                    .iter()
                    .zip(&agents)
                    .map(|(step, agent)| {
                        let outcome = match outcome(agent) {
                            Some(agents::Outcome::Done) => "done",
                            Some(agents::Outcome::Skipped) => "skipped",
                            _ => "failed",
                        };
                        let result = agent.reply.lock().unwrap().clone();
                        let result = friday_core::liveness::clip_result(&result, &agent.id, &home::project_dir().join("agents"));
                        json!({ "key": step["key"], "name": agent.name, "card": agent.id, "outcome": outcome, "check": step["check"], "result": result })
                    })
                    .collect::<Vec<_>>(),
                None,
            );
        deliver(&session, &report, &turn, &tools, &prefs, quiet);
        handed(&session, &agents.iter().map(|agent| agent.id.clone()).collect::<Vec<_>>());
        pending(&session, -1);
        mind::rested(&session);
    });
}

/// 工作流的一步怎样了（还没做完的没有）
fn outcome(agent: &Agent) -> Option<agents::Outcome> {
    match *agent.state.lock().unwrap() {
        State::Waiting | State::Running => None,
        State::Done => Some(agents::Outcome::Done),
        State::Stopped if agent.recorder.lock().unwrap().blocks.is_empty() => Some(agents::Outcome::Skipped),
        State::Failed | State::Stopped => Some(agents::Outcome::Failed),
    }
}

/// 工作流里不做了的一步：告诉界面，不然它一直显示「等着」
fn skip(agent: &Agent, reason: &str) {
    *agent.state.lock().unwrap() = State::Stopped;
    *agent.reply.lock().unwrap() = reason.to_string();
    *agent.finished.lock().unwrap() = Some(now());
    publish(agent);
}

/// 按依赖推进：能开始的同时开始，一个做完再推进一次，直到每一步都有结果
fn run_workflow(goal: &str, steps: &[Value], agents: &[Arc<Agent>], paused: Vec<Option<Box<crate::draft::Paused>>>, stop: &AtomicBool) {
    let keys: Vec<String> = steps.iter().map(|step| step["key"].as_str().unwrap_or("").to_string()).collect();
    let names: Vec<String> = agents.iter().map(|agent| agent.name.clone()).collect();
    let after: Vec<Vec<String>> = steps
        .iter()
        .map(|step| step["after"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect())
        .collect();
    // 接着做的：上次已经有结果的照旧，停着的接着做
    let mut outcomes: Vec<Option<agents::Outcome>> = agents.iter().map(|agent| outcome(agent)).collect();
    let mut started: HashSet<usize> = (0..agents.len()).filter(|at| outcomes[*at].is_some()).collect();
    let (sender, finished) = mpsc::channel::<(usize, bool)>();
    let mut running = 0;
    let run = |index: usize, start: Start| {
        let (agent, sender) = (agents[index].clone(), sender.clone());
        std::thread::spawn(move || {
            work(&agent, start, None);
            let _ = sender.send((index, *agent.state.lock().unwrap() == State::Done));
        });
    };
    for (index, paused) in paused.into_iter().enumerate() {
        if let Some(paused) = paused {
            started.insert(index);
            running += 1;
            run(index, Start::Again(paused));
        }
    }
    loop {
        let advance = agents::workflow_advance(&keys, &names, &after, &mut outcomes, &started, stop.load(Ordering::Relaxed));
        for skipped in advance["skip"].as_array().into_iter().flatten() {
            if let Some(index) = skipped["index"].as_u64().map(|index| index as usize) {
                skip(&agents[index], skipped["reason"].as_str().unwrap_or(""));
            }
        }
        for index in advance["launch"].as_array().into_iter().flatten().filter_map(Value::as_u64).map(|index| index as usize) {
            started.insert(index);
            running += 1;
            let upstream: Vec<Value> = after[index]
                .iter()
                .filter_map(|key| keys.iter().position(|other| other == key))
                .map(|other| json!({ "key": keys[other], "name": names[other], "result": agents[other].reply.lock().unwrap().clone() }))
                .collect();
            let task = agents::workflow_step_task(goal, &agents[index].task, steps[index]["check"].as_str().unwrap_or(""), &upstream, None);
            run(index, Start::New(first_prompt(&agents[index], &task)));
        }
        if advance["finished"].as_bool() == Some(true) || (running == 0 && started.len() == steps.len()) {
            break;
        }
        if running == 0 {
            // 没有在跑的、也没有能开始的（都被跳过时 finished 已经是 true）：防御
            break;
        }
        // 等一步做完；停下了就把在跑的都停掉；还没轮到的那步单独被停了，马上算数
        loop {
            let dropped = (0..agents.len()).find(|index| {
                !started.contains(index) && outcomes[*index].is_none() && agents[*index].cancel.lock().unwrap().load(Ordering::Relaxed)
            });
            if let Some(index) = dropped.filter(|_| !stop.load(Ordering::Relaxed)) {
                skip(&agents[index], "还没开始就被停掉了");
                outcomes[index] = Some(agents::Outcome::Failed);
                break;
            }
            match finished.recv_timeout(Duration::from_millis(200)) {
                Ok((index, done)) => {
                    running -= 1;
                    outcomes[index] = Some(if done { agents::Outcome::Done } else { agents::Outcome::Failed });
                    break;
                }
                Err(_) if stop.load(Ordering::Relaxed) => {
                    for (index, agent) in agents.iter().enumerate() {
                        if started.contains(&index) && outcomes[index].is_none() {
                            agent.cancel.lock().unwrap().store(true, Ordering::Relaxed);
                        }
                    }
                }
                Err(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn workflow_steps_that_need_earlier_results_must_say_so() {
        let args = |after: serde_json::Value| {
            json!({ "goal": "g", "steps": [
                { "id": "read", "task": "读 notes.md", "check": "c" },
                { "id": "write", "task": "根据上一步整理出的清单写 todo.py", "check": "c", "after": after },
            ]})
            .as_object()
            .unwrap()
            .clone()
        };
        let refused = super::missing_after(&args(json!(null))).expect("该退回");
        assert!(refused.contains("「write」") && refused.contains("\"read\""), "{refused}");
        assert!(super::missing_after(&args(json!([]))).is_some());
        assert!(super::missing_after(&args(json!(["read"]))).is_none());
    }
}
