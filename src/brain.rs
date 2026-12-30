//! 大脑：一轮对话——用户的话 → 调模型（流式）→ 有工具调用就用工具、把结果交回模型 → 直到给出最终回答。
//! 决定都在 friday-core 的 engine_loop（截断续写、复读、工具轮次上限、上下文压缩、统计），这里只发请求、读流、用工具。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use friday_core::chat_stream::{self, Parser, StreamError};
use friday_core::engine_loop::{self, Loop, Settings};
use friday_core::gate::Outcome as Went;
use friday_core::prompts::{self, Platform};
use friday_core::quota::{self, Limit};
use friday_core::wire::Wire;
use friday_core::{chat_request, tool_aliases};
use serde_json::{Map, Value, json};

use crate::capabilities;
use crate::home::{self, Model};
use crate::http::{self, Failure};
use crate::standin;
use crate::tools::{self, Outcome};
use crate::vision::{self, sees};

/// 一轮里最多请求几次模型（到了让模型把目前的结果交出来）
const MAX_TOOL_ROUNDS: i64 = 200;
/// 一段请求出错（断网、繁忙、限流）最多重试几次
const MAX_ATTEMPTS: i64 = 6;
/// 被限流（HTTP 429）累计最多等多久（秒）：同 Friday 的 OpenAIChatEngine——限流不算进重试次数，等一会儿重发，
/// 累计等了 10 分钟还不行、或服务说要等更久，当成额度用完（这一轮先停下，到点接着做）。EDITH_RATE_LIMIT_PATIENCE 只给测试用
fn rate_limit_patience() -> f64 {
    std::env::var("EDITH_RATE_LIMIT_PATIENCE").ok().and_then(|value| value.parse::<f64>().ok()).unwrap_or(600.0)
}

/// 干活过程中交给外面（终端、对外接口）的事
#[derive(Debug, Clone)]
pub enum Event {
    /// 回答的文字（一块块）
    Text(String),
    /// 思考（模型给了才有）
    Thinking(String),
    /// 开始用一个工具
    Tool { id: String, name: String, arguments: Value },
    /// 用完（lines：改文件、跑命令这一步加了几行、删了几行）
    /// media：这一步读到、写出来的图片、声音、视频（这台上的路径）
    Result { id: String, name: String, ok: bool, text: String, lines: Option<[usize; 2]>, media: Vec<String> },
    /// 一段请求的用量（engine_loop 的统计）
    Stats(Value),
    /// 顺带说一句（重试、压了上下文……）
    Notice(String),
    /// 2026-11-26 额度用完 / 余额不足，在等它恢复（同 Friday 的「等额度」）：发出去还是 notice（text 给人看），数据里多带
    /// quota {kind: usage / balance, resumeAt}——看会话动静的（Friday 助手的状态板）据此标「等额度」，不当成卡住。
    /// 2026-12-28 kind 是 network 的在等网（用成过的服务连不上了）：通了就接着做，resumeAt 是几时开始等的
    Quota { text: String, kind: String, resume_at: String },
    /// 别处执行的工具的活动（Friday 的 Claude Code 能力：Claude Code 自己的智能体跑的工具，流里 chunk 顶层的 x_friday.tool）：
    /// 只显示、不执行；同一个 id 先 running，再 success / failed / waiting（等用户确认，用户回「允许」就放行）
    External { id: String, name: String, input: Value, status: String, output: Option<String> },
}

/// 交给别的智能体做的 Friday 能力（power.json 的 agentChat）：Claude Code（用户自己的 Claude Code 和它的登录）；
/// 2026-11-14 去掉了 OpenCode（同 Friday）
pub const AGENT_POWERS: [&str; 1] = ["power://claudecode"];

/// 这个模型是交给别的智能体做的 Friday 能力：活交给那边自己的智能体，EDITH 的工具、追问都不给它
pub fn is_agent_power(model: &Model) -> bool {
    AGENT_POWERS.contains(&model.base_url.as_str())
}

/// 这一轮在哪个会话、是哪一轮（能力的动作要知道）、能用哪些工具（话是谁交来的定的）
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub session: String,
    /// 这一轮按什么来（Friday 客户端在会话上选的）；子智能体照派它的那一轮
    pub prefs: Prefs,
    pub turn: String,
    pub tools: crate::permissions::Tools,
    /// 话是谁交来的：能力名，终端里打的是空（审批问谁看它）
    pub origin: String,
    /// 用户现在用的界面能答题（question.rs）：给 ask_user
    pub asks: bool,
    /// 也能让用户填密钥（secrets.rs）：给 request_secret
    pub keys: bool,
    /// 也会显示「接着做哪一块」（next.rs）：给 offer_next
    pub offers: bool,
    /// 这一轮的停下标记（派出去的子智能体跟着停）
    pub cancel: Option<std::sync::Arc<AtomicBool>>,
    /// 子智能体自己是谁（主智能体是 None）
    pub me: Option<crate::team::Me>,
    /// 这段会话专用的系统提示（建会话时能力给的；接在主智能体的后面，子智能体不带）
    pub instructions: String,
    /// v2.86 主智能体这一轮是第几轮（read_history 的轮次、省略步骤的说明按它）；子智能体 None
    pub history_turn: Option<i64>,
    /// v2.86 会话原样历史里调过的工具（只留助手消息的 tool_calls）：按需工具按它算——交给模型的那份较早的轮次可能折成了骨架、省略了
    pub prior_calls: Option<std::sync::Arc<Vec<Value>>>,
    /// v2.86 这一轮前面几段（交付检查追的、钩子让接着做的）已经接上、还没存档的消息（read_history 看这一轮用）
    pub pending: Option<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
    /// 边做边记的那份（draft.rs；派出去的子智能体也各有一份）
    pub draft: Option<std::sync::Arc<crate::draft::Draft>>,
    /// 用户这一轮打的命令（allowed-tools）放开的调用：不用批准（子智能体不带）
    pub grants: Vec<crate::commands::Grant>,
    /// 会话之间来回了几次、手上在答哪几句（between.rs）
    pub hops: u32,
    pub cause: Vec<u64>,
}

impl Context {
    /// 现在按哪个权限模式（这一轮里用户改选了马上算数，同 Friday；派出去的子智能体也是这段会话的，一起变）
    pub fn mode(&self) -> Option<String> {
        self.prefs.now(&self.session).mode
    }

    /// 停下来等用户（批准、回答、密钥、额度）了：这一刻记进草稿，大脑没了也接得着（draft.rs）。还给的丢掉时是等到了。
    /// what：在等哪一件（事件的样子）；主智能体在等什么界面上看得到（mind::standing），不看它。等额度的是 quota：
    /// 哪家的、等到几点单记着，大脑没了，edith-friday 到点把它叫起来
    pub fn hold(&self, what: Value) -> Option<Hold> {
        let (what, quota) = if what["type"] == "quota" { (Value::Null, what["data"].clone()) } else { (what, Value::Null) };
        let mut standing = match &self.me {
            None => crate::mind::standing(&self.session)?,
            Some(_) => json!({ "n": 0, "events": [], "waiting": if what.is_null() { json!([]) } else { json!([what]) } }),
        };
        standing["quota"] = quota;
        if let Some(draft) = &self.draft {
            draft.pause(&standing);
        }
        if let Some(me) = &self.me {
            crate::team::asks_for(&me.id, what);
        }
        Some(Hold(self.draft.clone(), self.me.as_ref().map(|me| me.id.clone())))
    }

    /// 用户给这段会话另外加的目录（派出去的子智能体也算在里面）
    pub fn dirs(&self) -> Vec<String> {
        crate::desk::chosen_prefs(&self.session).dirs.or_else(|| self.prefs.dirs.clone()).unwrap_or_default()
    }
}

/// 停着等（Context::hold）
pub struct Hold(Option<std::sync::Arc<crate::draft::Draft>>, Option<String>);

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(draft) = &self.0 {
            draft.go_on();
        }
        if let Some(agent) = &self.1 {
            crate::team::asks_for(agent, Value::Null);
        }
    }
}

/// 这一轮按什么来（sense 带来的，只认全权的连接；没给的照 EDITH 自己的规则和 config.json）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prefs {
    /// 权限模式（同 Friday）：auto = 删除类、改系统的才问；plan = 先给计划、照 EDITH 的规则问；full = 都不问。读敏感的什么模式都问，访问本机 / 内网 full 以外都问
    pub mode: Option<String>,
    /// 思考档位：off / low / medium / high / ultra（按 high 发）
    pub thinking: Option<String>,
    /// 用哪个模型：config.json 的 engines 里的 id
    pub engine: Option<String>,
    /// 工作方式：workflow = 工作流（主智能体先定完整流程交给子智能体，回来验收）；default = EDITH 原来的（需要时自己派）；
    /// 没给时按 edith --workflow（DEFAULT_WORKFLOW）
    pub team: Option<String>,
    /// 2026-11-25 每次最多连着调几轮工具（1–10；Friday 助手设置的 toolRounds，助手会话用）：到了就不带工具再请求一次、交付已有的结果。
    /// 只管主智能体（派的子智能体照 EDITH 自己的上限）；没给照 MAX_TOOL_ROUNDS
    pub tool_rounds: Option<i64>,
    /// 工作目录以外，用户给这段会话加的目录（全路径）：系统提示里告诉它，读里面的不用问，打「@」也找得到
    pub dirs: Option<Vec<String>>,
    /// 交来时会话上选着的（now：之后又改选了没有）
    pub chosen: Option<std::sync::Arc<Prefs>>,
}

/// edith --workflow：这个进程里没指明工作方式的都按工作流
static DEFAULT_WORKFLOW: AtomicBool = AtomicBool::new(false);

pub fn set_default_workflow(on: bool) {
    DEFAULT_WORKFLOW.store(on, Ordering::Relaxed);
}

/// 认得的思考档位
pub const THINKING: [&str; 7] = ["off", "low", "medium", "high", "xhigh", "max", "ultra"];

impl Prefs {
    pub fn from_params(params: &Value) -> Prefs {
        let text = |key: &str, allowed: &[&str]| {
            params.get(key).and_then(Value::as_str).filter(|value| allowed.is_empty() || allowed.contains(value)).map(str::to_string)
        };
        Prefs {
            mode: text("mode", &["auto", "plan", "full"]),
            thinking: text("thinking", &THINKING),
            engine: text("engine", &[]).filter(|engine| !engine.is_empty()),
            // Friday 的任务模式「工作流」原始值是 ultra
            team: text("team", &["workflow", "ultra", "default"]).map(|team| if team == "ultra" { "workflow".into() } else { team }),
            tool_rounds: params.get("toolRounds").and_then(Value::as_i64).filter(|rounds| (1..=10).contains(rounds)),
            dirs: params
                .get("dirs")
                .and_then(Value::as_array)
                .map(|dirs| dirs.iter().filter_map(Value::as_str).filter(|dir| !dir.trim().is_empty()).map(str::to_string).collect()),
            chosen: params.get("chosen").filter(|chosen| chosen.is_object()).map(|chosen| std::sync::Arc::new(Prefs::from_params(chosen))),
        }
    }

    /// from_params 认得的样子（chosen 也带着）
    pub fn to_json(&self) -> Value {
        let mut value = json!({ "mode": self.mode, "thinking": self.thinking, "engine": self.engine, "team": self.team,
            "toolRounds": self.tool_rounds, "dirs": self.dirs });
        if let Some(chosen) = &self.chosen {
            value["chosen"] = chosen.to_json();
        }
        value
    }

    /// 交来之后用户在会话上改选了哪几样，那几样照现在的；没改的照交来时给的
    pub fn now(&self, session: &str) -> Prefs {
        let Some(was) = &self.chosen else { return self.clone() };
        let now = crate::desk::chosen_prefs(session);
        let pick = |given: &Option<String>, was: &Option<String>, now: &Option<String>| {
            if now.is_some() && now != was { now.clone() } else { given.clone() }
        };
        Prefs {
            mode: pick(&self.mode, &was.mode, &now.mode),
            thinking: pick(&self.thinking, &was.thinking, &now.thinking),
            engine: pick(&self.engine, &was.engine, &now.engine),
            team: pick(&self.team, &was.team, &now.team),
            tool_rounds: self.tool_rounds,
            dirs: now.dirs.clone().or_else(|| self.dirs.clone()),
            chosen: Some(std::sync::Arc::new(now)),
        }
    }

    /// 这一轮按工作流做
    pub fn workflow(&self) -> bool {
        match self.team.as_deref() {
            Some(team) => team == "workflow",
            None => DEFAULT_WORKFLOW.load(Ordering::Relaxed),
        }
    }

    pub fn plan(&self) -> bool {
        self.mode.as_deref() == Some("plan")
    }
}

/// 一轮的结果
pub struct Turn {
    /// 这一轮之后交给模型的历史（折叠、压缩过的；接着追一段时用它）
    pub history: Vec<Value>,
    /// v2.86 这一段接上的消息（原样：存进会话的是它）
    pub appended: Vec<Value>,
    /// 用的哪个模型：额度用完中途换过的是换上的那个，接着追一段时照它
    pub model: Model,
    /// 最终回答
    pub answer: String,
    pub error: Option<String>,
    /// 出错的那次请求：{model, url, status?, body?}（界面上点开出错那行看）
    pub fault: Option<Value>,
    pub stopped: bool,
}

/// 装提示词：自带的三份 + 数据目录里可改的那份（~/.edith/Prompts）
pub fn setup_prompts() {
    let bundled = [
        ("prompts-edith.md", include_str!("../prompts/prompts-edith.md")),
        ("prompts-tools.md", include_str!("../prompts/prompts-tools.md")),
        ("prompts-framework.md", include_str!("../prompts/prompts-framework.md")),
    ]
    .into_iter()
    .map(|(name, text)| (name.to_string(), text.to_string()))
    .collect();
    let dir = home::dir().join("Prompts");
    let value = |name: &str, text: String| (name.to_string(), Platform::Value(text));
    let section = |name: &str, key: &str| (name.to_string(), Platform::Section(key.to_string()));
    let platform = vec![
        value("trash", if cfg!(target_os = "macos") { "废纸篓".into() } else { "回收站".into() }),
        value("shell", tools::shell_title()),
        if cfg!(windows) { section("shellHint", "platform.shell-hint.powershell") } else { value("shellHint", String::new()) },
        section("speakResult", "platform.speak-result.file"),
        section("toolCodeCwd", "platform.tool-code-cwd"),
        section("scriptCwd", "platform.script-cwd"),
        value("promptsDir", dir.to_string_lossy().into_owned()),
    ];
    prompts::setup(bundled, Some(dir.clone()), platform);
    *PROMPT_FILES.lock().unwrap() = prompt_signature(&dir);
}

/// 上次读提示词时各文件的修改时间和大小
static PROMPT_FILES: std::sync::Mutex<Vec<(String, Option<std::time::SystemTime>, u64)>> = std::sync::Mutex::new(Vec::new());

fn prompt_signature(dir: &Path) -> Vec<(String, Option<std::time::SystemTime>, u64)> {
    prompts::prompt_files(dir)
        .into_iter()
        .map(|name| {
            let info = std::fs::metadata(dir.join(&name)).ok();
            let modified = info.as_ref().and_then(|info| info.modified().ok());
            (name, modified, info.map_or(0, |info| info.len()))
        })
        .collect()
}

/// 提示词文件变了（用户、智能体改的，Friday 设置里回滚 / 恢复成自带的）：这一段请求前重新读，在跑着的大脑不用重起
pub fn refresh_prompts() {
    let Some(dir) = prompts::directory() else { return };
    let now = prompt_signature(&dir);
    let mut last = PROMPT_FILES.lock().unwrap();
    if *last != now {
        *last = now;
        prompts::reload();
    }
}

fn args(pairs: &[(&str, String)]) -> prompts::Args {
    pairs.iter().map(|(name, value)| (name.to_string(), value.clone())).collect()
}

/// 系统提示
pub fn instructions(cwd: &Path) -> String {
    let list = capabilities::summary();
    let capabilities = if list.is_empty() { String::new() } else { prompts::text("edith.capabilities", &args(&[("list", list)]), None) };
    prompts::text(
        "edith.main",
        &args(&[
            ("cwd", cwd.to_string_lossy().into_owned()),
            ("os", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)),
            ("shell", tools::shell_title()),
            ("capabilities", capabilities),
        ]),
        None,
    ) + "\n\n"
        + &prompts::text("edith.team", &args(&[]), None)
}

/// 系统提示后面接的：按需工具的清单、技能的清单（deferred.rs、skills.rs）
fn on_demand(context: &Context) -> String {
    // 能派子智能体的才列现成的子智能体
    let agents = if crate::team::available(context).contains(&"delegate_task") { crate::subagents::prompt() } else { String::new() };
    let dirs = context.dirs();
    let dirs = if dirs.is_empty() {
        String::new()
    } else {
        let list = dirs.iter().map(|dir| format!("- {dir}")).collect::<Vec<_>>().join("\n");
        prompts::text("edith.dirs", &args(&[("list", list)]), None)
    };
    [
        dirs,
        crate::deferred::prompt(context),
        agents,
        crate::skills::prompt(),
        crate::memory::prompt(),
        crate::secrets::prompt(),
        crate::home::stop_words().1,
        crate::home::extra_prompt(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// 给模型的工具（只给这一轮许可的）：一直给的（自带的、delegate_task、load_tools、有技能时 use_skill）+ 历史里取回过的按需工具
/// （按第一次取回的先后接在后面，前面不变）
/// 历史里调过的工具：只留助手消息的 tool_calls（按需工具按它算，见 deferred::loaded）
/// 同 Friday v2.92：主智能体调过的工具 + 存档折叠过时在第一处折叠的位置补一次 read_history（之后一直给它，工具顺序不变）
pub fn calls_with_folds(history: &[Value], folds: &Map<String, Value>) -> Vec<Value> {
    let first = folds.keys().filter_map(|key| key.parse::<usize>().ok()).min();
    let mut calls = Vec::new();
    for (index, message) in history.iter().enumerate() {
        if first == Some(index) {
            calls.push(json!({ "role": "assistant", "tool_calls": [{ "function": { "name": crate::history::NAME, "arguments": "{}" } }] }));
        }
        calls.extend(calls_of(std::slice::from_ref(message)));
        calls.extend(crate::between::wanted(message));
    }
    calls
}

pub fn calls_of(history: &[Value]) -> Vec<Value> {
    history
        .iter()
        .filter(|message| message["role"] == "assistant" && message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty()))
        .map(|message| json!({ "role": "assistant", "tool_calls": message["tool_calls"] }))
        .collect()
}

fn spec_name(spec: &Value) -> String {
    spec["function"]["name"].as_str().unwrap_or("").to_string()
}

/// 设置里关掉的工具（config.json 的 disabledTools，Friday 的设置 › 工具）不给；现成的子智能体限定了工具：只给这些
/// （取回按需工具的 load_tools 留着；限定的列表里写合并名也认）
fn usable(context: &Context, specs: &mut Vec<Value>) {
    let disabled = crate::home::disabled_tools();
    specs.retain(|spec| !disabled.contains(&spec_name(spec)));
    if let Some(only) = context.me.as_ref().and_then(|me| me.tools.as_ref()) {
        specs.retain(|spec| {
            only.iter().any(|listed| crate::merge::covers(listed, &spec_name(spec))) || spec_name(spec) == crate::deferred::LOAD
        });
    }
}

/// 一直给的自带工具和派发工具（合并前）
fn core_specs(context: &Context) -> Vec<Value> {
    let allowed = &context.tools;
    let mut specs: Vec<Value> = tools::given_specs().into_iter().filter(|spec| allowed.allows(&spec_name(spec), false)).collect();
    specs.extend(
        crate::team::specs(context)
            .into_iter()
            .filter(|spec| crate::team::always(context).contains(&spec_name(spec).as_str()) && allowed.allows(&spec_name(spec), false)),
    );
    usable(context, &mut specs);
    specs
}

/// 一直给的自带工具和派发工具的名字（合并前）：同组的按需工具并进它们，不单列（merge::absorbed）
pub fn given_names(context: &Context) -> Vec<String> {
    core_specs(context).iter().map(spec_name).collect()
}

pub fn tool_specs(context: &Context, history: &[Value]) -> Vec<Value> {
    let allowed = &context.tools;
    let name = spec_name;
    let mut specs = core_specs(context);
    if !crate::deferred::available(context).is_empty() || !crate::mcp::unknown().is_empty() {
        specs.push(crate::deferred::spec());
    }
    if !crate::skills::list().is_empty() {
        specs.push(crate::skills::spec());
    }
    specs.extend(crate::memory::specs().into_iter().filter(|spec| allowed.allows(&name(spec), name(spec) == crate::memory::SEARCH)));
    // 能力声明了一直给的动作（Friday 助手管会话的工具，只给助手那段会话）：不经 load_tools
    specs.extend(crate::capabilities::always_specs(allowed, &context.session));
    if context.asks && context.me.is_none() && *allowed == crate::permissions::Tools::All {
        specs.push(crate::question::spec());
    }
    if context.keys && context.me.is_none() && *allowed == crate::permissions::Tools::All {
        specs.push(crate::secrets::spec());
    }
    if crate::next::available(context) {
        specs.push(crate::next::spec());
    }
    // v2.86 看这段会话较早的原文：同 Friday v2.92 折叠过才给（按需工具里不列，calls_with_folds 在第一处折叠补一次调用）
    specs.extend(crate::deferred::specs(context, history));
    usable(context, &mut specs);
    // 同 Friday v2.90：同一组的合成一个（merge.rs）；并进来的按需成员（run_parallel_tasks）从这里补参数
    let mut pool: Vec<Value> = crate::team::specs(context).into_iter().filter(|spec| allowed.allows(&name(spec), false)).collect();
    usable(context, &mut pool);
    crate::merge::apply(specs, &pool)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn wait(seconds: f64, cancel: &AtomicBool) {
    let until = std::time::Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    while std::time::Instant::now() < until && !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 钩子的输入（同 Claude Code 交给钩子命令的标准输入）
fn hook_input(context: &Context, cwd: &Path, fields: Value) -> Value {
    let mut input = json!({
        "session_id": context.session,
        "turn": context.turn,
        "cwd": cwd.to_string_lossy(),
        "permission_mode": context.mode().unwrap_or_else(|| "default".into()),
    });
    // 派出去的在用（同 Claude Code 的 agent_id）
    if let Some(me) = &context.me {
        input["agent_id"] = json!(me.id);
    }
    if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
        input.extend(fields);
    }
    input
}

fn hook_text(key: &str, name: &str, value: &str) -> String {
    prompts::text(key, &args(&[(name, value.to_string())]), None)
}

/// 用一个工具：调用前后有能力管的钩子（PreToolUse / PostToolUse）就跑
#[allow(clippy::too_many_arguments)]
fn execute(
    call: &str,
    name: &str,
    arguments: &Map<String, Value>,
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    model: &Model,
    on: &mut dyn FnMut(Event),
) -> Outcome {
    // 合并给模型的工具（merge.rs）换回内部的细分工具：之后权限、批准、钩子、执行都按它
    let name = &crate::merge::internal(name, arguments);
    let mut outcome = run_tool(call, name, arguments, cwd, cancel, context, model, on);
    if outcome.ran && !cancel.load(Ordering::Relaxed) && capabilities::has_hook("PostToolUse") {
        let fields = json!({
            "tool_name": name,
            "tool_input": outcome.input.clone().map(Value::Object).unwrap_or_else(|| Value::Object(arguments.clone())),
            "tool_response": { "success": outcome.outcome.ok, "output": outcome.outcome.text },
        });
        let after = capabilities::run_hook("PostToolUse", hook_input(context, cwd, fields));
        let context_text = [after.context.join("\n"), if after.block { after.reason } else { String::new() }]
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !context_text.is_empty() {
            outcome.outcome.text = format!("{}\n\n{}", outcome.outcome.text, hook_text("hooks.after", "context", &context_text));
        }
    }
    outcome.outcome
}

struct Ran {
    outcome: Outcome,
    /// 真跑了（没被权限、钩子、批准拦下）
    ran: bool,
    /// 钩子改过的参数
    input: Option<Map<String, Value>>,
}

/// 用一个工具：自带的、能力的动作；名字写走样的按 Friday 的别名表认回来
#[allow(clippy::too_many_arguments)]
fn run_tool(
    call: &str,
    name: &str,
    arguments: &Map<String, Value>,
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    model: &Model,
    on: &mut dyn FnMut(Event),
) -> Ran {
    let refused = |text: String| Ran { outcome: Outcome { ok: false, text }, ran: false, input: None };
    if crate::home::disabled_tools().iter().any(|disabled| disabled == name) {
        return refused(format!("{name} 在设置里关掉了"));
    }
    let canonical = tool_aliases::canonical_name(name);
    if let Some(only) = context.me.as_ref().and_then(|me| me.tools.as_ref())
        && name != crate::deferred::LOAD
        && !only.iter().any(|tool| crate::merge::covers(tool, name) || *tool == canonical)
    {
        return refused(format!("你能用的工具只有：{}（{name} 不在里面）", only.join("、")));
    }
    let read_only = capabilities::is_read_only(name) || crate::mcp::is_read_only(name) || name == crate::memory::SEARCH;
    if !context.tools.allows(name, read_only) && !context.tools.allows(&canonical, read_only) {
        return refused(format!("没有权限用 {name}：这一轮的话来自的连接{}", context.tools.describe()));
    }
    // 调用前的钩子（能力管的：Friday 的 hooks.json、能力替自己的动作说怎么批准）：拦下、要确认、免确认、改参数
    let mut verdict = crate::approval::Verdict::default();
    let mut changed: Option<Map<String, Value>> = None;
    if capabilities::has_hook("PreToolUse") {
        let fields = json!({ "tool_name": name, "tool_input": arguments });
        let before = capabilities::run_hook("PreToolUse", hook_input(context, cwd, fields));
        if before.block || before.permission.as_deref() == Some("deny") {
            return refused(hook_text("hooks.blocked", "reason", &before.reason));
        }
        verdict.need = before.need.as_ref().and_then(|need| crate::approval::need_from(name, need));
        verdict.permission = before.permission;
        verdict.reason = before.reason;
        changed = before.input;
    }
    let arguments = changed.as_ref().unwrap_or(arguments);
    let mut ran = Ran { outcome: Outcome { ok: false, text: String::new() }, ran: true, input: changed.clone() };
    // 改东西、往外发、碰敏感的：先批准（approval.rs）；名字写走样的按认回来的那个审
    let checked = if tools::BUILTINS.contains(&name) { name } else { canonical.as_str() };
    let checked_arguments = tool_aliases::canonical_arguments(checked, arguments);
    let private_ok = match crate::approval::check(call, checked, &checked_arguments, cwd, context, cancel, &verdict) {
        Ok(private_ok) => private_ok,
        Err(text) => return refused(text),
    };
    let mut asks = model.clone();
    ran.outcome = loop {
        tools::take_away();
        let outcome = dispatch(call, name, &canonical, arguments, cwd, cancel, context, private_ok);
        // 要上网的没做成，这会儿模型也问不到：没有网，等通了再做一次。模型还答得了的（在这台上、在内网）照旧交给它看着办
        let Some(what) = tools::take_away().filter(|_| offline(&asks, &|| cancel.load(Ordering::Relaxed))) else { break outcome };
        let base = asks.base_url.clone();
        let other = out_of_service(&asks, context, Lack::Line(&base), &format!("没有网，{what}"), cancel, on);
        if cancel.load(Ordering::Relaxed) {
            break Outcome { ok: false, text: format!("（用户停下了，没等到网络：{what}）") };
        }
        asks = other.unwrap_or(asks);
    };
    ran.outcome.text = crate::secrets::take(&ran.outcome.text, &format!("工具 {name} 的结果")).0;
    ran
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    call: &str,
    name: &str,
    canonical: &str,
    arguments: &Map<String, Value>,
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    private_ok: bool,
) -> Outcome {
    if name == crate::deferred::LOAD {
        return crate::deferred::load(arguments, context, cancel);
    }
    if name == crate::skills::USE {
        return crate::skills::use_skill(arguments);
    }
    if let Some(outcome) = crate::memory::run(name, arguments) {
        return outcome;
    }
    if name == crate::question::NAME {
        return crate::question::run(call, arguments, context, cancel);
    }
    if name == crate::secrets::NAME {
        return crate::secrets::run(call, arguments, context, cancel);
    }
    if name == crate::next::NAME {
        return crate::next::run(arguments, context);
    }
    // 真要执行的这一刻才把 ${secret:名字} 换成值；派给子智能体的话、写给以后用的脚本（create_*）留着名字
    let named = arguments;
    let arguments = &crate::secrets::fill(arguments);
    let kept = name.rsplit(capabilities::SEPARATOR).next().is_some_and(|action| action.starts_with("create_"));
    if let Some(outcome) = tools::run(name, arguments, cwd, cancel, &context.session, private_ok)
        .or_else(|| crate::team::call(name, named, cwd, context, call))
        .or_else(|| crate::between::call(name, named, cwd, context))
        .or_else(|| capabilities::call(name, if kept { named } else { arguments }, context, cancel))
        .or_else(|| crate::mcp::call(name, arguments, cancel))
    {
        return outcome;
    }
    if canonical != name
        && let Some(outcome) =
            tools::run(canonical, &tool_aliases::canonical_arguments(canonical, arguments), cwd, cancel, &context.session, private_ok)
    {
        return outcome;
    }
    // 2026-11-26 能力的动作用了光名字（提示词里写的「调用 analyze_image」，给模型的是「friday__analyze_image」；glm-4.7-flash 实测
    // 被拒收图后就这样调）：有这个动作的能力就认成它（这一轮许可的才行）
    if !name.contains(capabilities::SEPARATOR)
        && let Some(full) = capabilities::action_named(name)
        && context.tools.allows(&full, capabilities::is_read_only(&full))
        && let Some(outcome) = capabilities::call(&full, arguments, context, cancel)
    {
        return outcome;
    }
    Outcome { ok: false, text: format!("没有这个工具：{name}") }
}

enum Request {
    Done {
        pass: engine_loop::Pass,
        started: i64,
        finished: i64,
        first: Option<i64>,
        /// 这段请求带着图、接口收了
        images: bool,
        /// 回答到一半断了：pass 当成被长度截断的，下一段接着写
        cut: Option<Cut>,
    },
    /// 用成过的服务现在连不上（base 是问哪里）：等通了接着做，不算进重试次数
    Away {
        base: String,
        message: String,
    },
    /// 服务连着几次都说自己不行：等它缓过来接着做。its：说的就是它一时忙（502、503、529、忙不过来），不会是这段请求的问题
    Busy {
        its: bool,
        message: String,
    },
    Retry,
    /// 被限流（HTTP 429）：等多久、要不要转成等额度由 run 按累计等了多久定（同 Friday），不算进重试次数。reset：服务说的多久后恢复（秒）
    RateLimited {
        status: u16,
        reset: Option<f64>,
        message: String,
    },
    Failed(String),
    /// 额度用完 / 余额不足（同 Friday：等它恢复后接着做，不算进重试次数）：服务说了几点恢复就是 resume_at
    Quota {
        kind: quota::WaitKind,
        resume_at: Option<chrono::DateTime<chrono::Utc>>,
        message: String,
    },
}

/// 回答到一半怎么断的
struct Cut {
    message: String,
    /// 连接好好地关上了，只是没有结束标记
    clean: bool,
}

/// 哪个模型的回答有结束标记（[DONE]、结束原因）：见过的是 true；false 是认定它从来不给的——没有标记也算说完了，不当成断了
static MARKS: std::sync::Mutex<Option<std::collections::HashMap<String, bool>>> = std::sync::Mutex::new(None);

fn marks(engine: &str) -> Option<bool> {
    MARKS.lock().unwrap().as_ref()?.get(engine).copied()
}

fn note_marks(engine: &str, marks: bool) {
    MARKS.lock().unwrap().get_or_insert_default().insert(engine.to_string(), marks);
}

/// 记下这次请求的用量（usage.rs，同 Friday 的顺手记），推 usage 事件给能力（edith-friday 转成 Friday 的 serviceUsage）
fn note_usage(model: &Model, context: &Context, observed: bool) {
    let key = crate::usage::observed_key(&model.base_url, &model.secret_name);
    crate::mind::emit(&context.session, &context.turn, "usage", json!({ "observedKey": key, "observed": observed }));
}

fn wait_kind(limit: Limit) -> Option<quota::WaitKind> {
    match limit {
        Limit::Usage => Some(quota::WaitKind::Usage),
        Limit::Balance => Some(quota::WaitKind::Balance),
        Limit::RateLimit | Limit::Denied => None,
    }
}

fn kind_name(kind: quota::WaitKind) -> &'static str {
    match kind {
        quota::WaitKind::Usage => "usage",
        quota::WaitKind::Balance => "balance",
    }
}

/// 发一段请求、读完流
/// 图片在历史里只记路径（file://…，存档不变大）：发请求时才读成 base64；模型看不了图、文件没了的换成一句话
const IMAGE_PREFIX: &str = "file://";

/// 带图的用户消息：图记路径。模型看不了图也照样记（发请求时 inline_images 换成写着路径的一句话，模型能照路径调 analyze_image；
/// 存档里留着图，换成能看图的模型时还能看）
/// 用户那条消息
pub fn said(text: &str, images: &[String]) -> Value {
    json!({ "role": "user", "content": user_content(text, images) })
}

fn user_content(text: &str, images: &[String]) -> Value {
    if images.is_empty() {
        return json!(text);
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    parts.extend(images.iter().map(|path| json!({ "type": "image_url", "image_url": { "url": format!("{IMAGE_PREFIX}{path}") } })));
    Value::Array(parts)
}

/// 2026-11-26 带着图被拒、接口说这个模型不收图（chat_request::refused 的 `vision: false`）：记成看不了（vision::refused，
/// 这个进程里 + config.json），这个循环历史里每条带图的消息末尾先写上图在哪，再由 Loop::drop_images 去掉图、接上说明
/// （vision.refused-images）——重发时不再带图，之后工具的图也不再接上，模型要看就照路径调 analyze_image
fn refuse_images(brain: &mut Loop, model: &Model) {
    vision::refused(model);
    let labeled: Vec<Value> = brain
        .history()
        .iter()
        .cloned()
        .map(|mut message| {
            if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
                let paths: Vec<String> = parts
                    .iter()
                    .filter_map(|part| part["image_url"]["url"].as_str()?.strip_prefix(IMAGE_PREFIX).map(str::to_string))
                    .collect();
                parts.extend(paths.into_iter().map(|path| json!({ "type": "text", "text": format!("（附了一张图片：{path}）") })));
            }
            message
        })
        .collect();
    brain.set_history(labeled);
    brain.drop_images(None);
}

/// 请求体（还没换成别的接口的写法）里真发出去的图各多大（inline_images 读成了 base64 的）
fn image_sizes(body: &Value) -> Vec<u64> {
    let messages = body["messages"].as_array().into_iter().flatten();
    messages
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "image_url")
        .map(|part| part["image_url"]["url"].as_str().map_or(0, |url| url.len() as u64))
        .collect()
}

/// 2026-11-26 第一次带图用这个模型、接口收了图，这一轮做完时等后台核对的结果（同 Friday 的 checkImagesDelivered）：
/// 核对出它其实看不了（接口把图悄悄丢了，刚才说的图里的内容是猜的）——这一轮用户发的图先用看图能力描述成文字（有 analyze_image 时），
/// 历史里的图换成写着路径（和描述）的一句话、之后不再给它图，接一条 vision.dropped 让它按实际内容核对（同 Friday 的
/// resumeAfterDroppedImages）。返回要不要接着做
fn images_dropped(brain: &mut Loop, model: &Model, context: &Context, cancel: &AtomicBool, on: &mut dyn FnMut(Event)) -> bool {
    vision::settle(model, vision::SETTLE);
    if cancel.load(Ordering::Relaxed) || vision::verdict(model) != Some(false) {
        return false;
    }
    let path_of = |part: &Value| part["image_url"]["url"].as_str()?.strip_prefix(IMAGE_PREFIX).map(str::to_string);
    // 这个循环里用户发的图（跟在工具结果后面的截图不算）
    let attached: Vec<String> = brain
        .appended()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_array())
        .filter(|parts| !parts.iter().any(|part| part["text"].as_str().is_some_and(|text| text.contains(engine_loop::IMAGE_MARKER))))
        .flat_map(|parts| parts.iter().filter_map(path_of).collect::<Vec<_>>())
        .collect();
    let mut described: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(tool) = capabilities::action_named("analyze_image").filter(|_| !attached.is_empty()) {
        on(Event::Notice("这个模型其实看不了图，正在用看图模型描述附件…".into()));
        for path in attached.iter().filter(|path| Path::new(path).is_file()) {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let mut arguments = Map::new();
            arguments.insert("image".into(), json!(path));
            arguments.insert("question".into(), json!("详细描述这张图片的内容；如果图里有文字，逐字转录。"));
            if let Some(outcome) = capabilities::call(&tool, &arguments, context, cancel).filter(|outcome| outcome.ok) {
                described.insert(path.clone(), outcome.text);
            }
        }
    }
    let relabeled: Vec<Value> = brain
        .history()
        .iter()
        .cloned()
        .map(|mut message| {
            if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts.iter_mut() {
                    let Some(path) = path_of(part) else { continue };
                    let text = match described.get(&path) {
                        Some(description) => format!("（附了一张图片：{path}。看图模型的描述：{}）", description.trim()),
                        None => format!("（附了一张图片：{path}）"),
                    };
                    *part = json!({ "type": "text", "text": text });
                }
            }
            message
        })
        .collect();
    brain.set_history(relabeled);
    // 图都换成文字了：只是让循环记下看不了图（之后工具的图不再接上）
    brain.drop_images(None);
    on(Event::Notice("这个模型其实看不了图（接口把图悄悄丢了），已改成先用看图能力看图、让它按实际内容核对".into()));
    brain.append(vec![json!({ "role": "user", "content": prompts::text("vision.dropped", &args(&[]), None) })]);
    true
}

/// 图片读出来放进请求（整理成各家接口都收的样子，见 pictures.rs）；发不了的换成一句话，不然整个请求被打回来
fn inline_images(mut body: Value, vision: bool, room: crate::pictures::Room) -> Value {
    fn path_of(part: &Value) -> Option<&str> {
        part["image_url"]["url"].as_str()?.strip_prefix(IMAGE_PREFIX)
    }
    let all = body["messages"].as_array().into_iter().flatten().filter_map(|message| message["content"].as_array()).flatten();
    let from = if vision { crate::pictures::first(&all.filter_map(path_of).collect::<Vec<_>>(), room) } else { 0 };
    let mut at = 0;
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else { continue };
        let said = |text: String| vec![json!({ "type": "text", "text": text })];
        let ready = |part: Value| {
            let Some(path) = path_of(&part) else { return vec![part] };
            at += 1;
            if !vision && Path::new(path).is_file() {
                return said(format!("（附了一张图片：{path}；这个模型看不了图）"));
            }
            if room.none() && Path::new(path).is_file() {
                return said(format!("（附了一张图片：{path}。这个服务收不下图，没给你看到）"));
            }
            if at <= from {
                return said(format!("（之前的一张图片：{path}。图太多，这次没带上；要再看就用 read_file 读它）"));
            }
            crate::pictures::parts(path, room).unwrap_or_else(|why| said(format!("（附过一张图片：{path}，没给你看到：{why}）")))
        };
        *parts = std::mem::take(parts).into_iter().flat_map(ready).collect();
    }
    body
}

/// 模型的真地址：http 的照用；别的（Friday 本地模型的 power://llm）问管它的能力（model.endpoint，可能要先拉起模型服务），
/// 它回的 body 并进请求体
fn endpoint(model: &Model, context: &Context) -> Result<(String, String, Map<String, Value>), String> {
    if model.base_url.starts_with("http://") || model.base_url.starts_with("https://") {
        return Ok((model.base_url.clone(), model.api_key.clone(), Map::new()));
    }
    let agent = context.me.as_ref().map(|me| me.id.as_str());
    let cwd = crate::home::workspace().to_string_lossy().into_owned();
    let endpoint = capabilities::model_endpoint(&model.base_url, &model.model, &context.session, agent, &cwd, context.mode().as_deref())?;
    let base = endpoint["baseURL"].as_str().filter(|base| !base.is_empty()).ok_or("能力回的模型地址是空的")?;
    let key = endpoint["apiKey"].as_str().map(str::to_string).unwrap_or_else(|| model.api_key.clone());
    Ok((base.trim_end_matches('/').to_string(), key, endpoint["body"].as_object().cloned().unwrap_or_default()))
}

/// 一句没说、一个工具没调（写到一半被长度截断的、复读的不算，friday-core 会接着处理）
fn silent(pass: &engine_loop::Pass) -> bool {
    pass.content.trim().is_empty()
        && pass.tool_calls.is_empty()
        && pass.repetition.is_none()
        && pass.finish_reason.as_deref() != Some("length")
}

/// 模型一步步原样重复：调的一样、结果也一样，而且马上又来（等着看进度的隔一会儿才来一次，不算）
#[derive(Default)]
struct Stuck {
    calls: String,
    results: String,
    times: usize,
}

impl Stuck {
    /// 连着这么多次一样的，下一次不再执行、告诉它换个做法；还这样就停下
    const WARN: usize = 5;
    const STOP: usize = 10;

    fn calls_of(calls: &Value) -> String {
        calls.as_array().into_iter().flatten().map(|call| format!("{}{}{}\n", call["name"], call["arguments"], call["rejected"])).collect()
    }

    fn blocks(&self, calls: &str) -> bool {
        self.times >= Self::WARN && self.calls == calls
    }

    fn note(&mut self, calls: String, results: String, quick: bool) {
        // 拦下的那几次结果是拦下的话，和前面不一样，照样算重复
        let same = quick && self.calls == calls && (self.results == results || self.times >= Self::WARN);
        self.times = if same { self.times + 1 } else { 1 };
        (self.calls, self.results) = (calls, results);
    }
}

/// 对话太长了：压短重发；(这次多少 token, 最多多少)，报错里没写的是 0
fn shorten(brain: &mut Loop, (asked, most): (i64, i64), attempt: i64, on: &mut dyn FnMut(Event)) -> Request {
    if brain.overflow(asked, most)["retry"] == true && attempt < MAX_ATTEMPTS {
        on(Event::Notice("上下文太长，压短了重发".into()));
        return Request::Retry;
    }
    let most = if most > 0 { format!("（{most}）") } else { String::new() };
    Request::Failed(format!("上下文超过了模型的上限{most}：开个新会话，或把要做的拆小"))
}

/// 服务回的整段：JSON 排好、网页不要（报错页，没有能看的）、太长的截掉
fn raw(reply: &str) -> String {
    let text = match serde_json::from_str::<Value>(reply) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_default(),
        Err(_) if reply.trim_start().starts_with('<') => String::new(),
        Err(_) => reply.trim().to_string(),
    };
    text.chars().take(4000).collect()
}

#[allow(clippy::too_many_arguments)]
fn request(
    brain: &mut Loop,
    model: &Model,
    context: &Context,
    include_tools: bool,
    show_reasoning: bool,
    attempt: i64,
    fault: &mut Option<Value>,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Event),
) -> Request {
    // 这次要是没成，问的是谁
    let asked = model.base_url.split('?').next().unwrap_or("");
    *fault = Some(json!({ "model": model.model, "url": asked }));
    let (base, api_key, extra) = match endpoint(model, context) {
        Ok(endpoint) => endpoint,
        Err(message) => return Request::Failed(message),
    };
    let engine_id = model.engine_id();
    // 用哪种接口：看地址；OpenAI 专有的那种，模型的报错点名要它才换（refused 记下，见下面）
    let wire = Wire::of(&base, &engine_id);
    let mut body = inline_images(brain.body(include_tools, None, false), sees(model), crate::pictures::Room::of(&engine_id));
    let images = image_sizes(&body);
    body = wire.body(body, &engine_id, context.prefs.thinking.as_deref() != Some("off"));
    if let Some(body) = body.as_object_mut() {
        body.extend(extra);
    }
    let mut parser = Parser::for_engine(show_reasoning, true, &engine_id);
    let mut first: Option<i64> = None;
    let mut stream_error: Option<StreamError> = None;
    let mut tripped = false;
    let mut in_reasoning = false;
    let mut finished = false;
    let mut headers: Vec<(String, String)> = Vec::new();
    let stop = || cancel.load(Ordering::Relaxed);
    // 停下了：调用方会看到
    let Some(lane) = crate::gate::enter(model, context, cancel, on) else { return Request::Retry };
    let started = now_ms();
    let outcome = http::post_sse(&wire.url(&base), wire.headers(&base, &api_key, &body), &body, &mut headers, None, stop, |data| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else { return true };
        let feed = parser.feed(&chunk, chrono::Utc::now());
        if feed.first_token {
            first = Some(now_ms());
        }
        for piece in feed.chunks {
            match piece.as_str() {
                "<think>" => in_reasoning = true,
                "</think>" => in_reasoning = false,
                _ => on(if in_reasoning { Event::Thinking(piece) } else { Event::Text(piece) }),
            }
        }
        // Claude Code 的桥：它自己的智能体跑的工具（只显示）
        for tool in feed.tools {
            let text = |key: &str| tool[key].as_str().unwrap_or("").to_string();
            on(Event::External {
                id: text("id"),
                name: text("name"),
                input: tool["input"].clone(),
                status: tool["status"].as_str().unwrap_or("running").to_string(),
                output: tool["output"].as_str().map(str::to_string),
            });
        }
        if let Some(error) = feed.error {
            tripped = stumbled(&chunk);
            stream_error = Some(error);
            return false;
        }
        // Responses、Messages 接口没有 [DONE]，结束事件就是
        finished = feed.done;
        !feed.looped && !feed.done
    });
    let header = |name: &str| headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.clone());
    let went = match (&outcome, &stream_error) {
        (Ok(_), None) => Went::Ok,
        (_, Some(StreamError::RateLimit { .. })) => Went::RateLimited,
        // 额度用完的也回 429：那不是发得太快
        (Err(Failure::Status { status: 429, body, .. }), _) if matches!(quota::classify(429, body), None | Some(Limit::RateLimit)) => {
            Went::RateLimited
        }
        _ => Went::Failed,
    };
    lane.leave(went, header("X-Friday-Parallel").and_then(|n| n.trim().parse().ok()));
    // 在流里说自己出错了：同忙不过来，过一会儿重发（装不下的除外，那要压短）
    let too_long = |message: &str| chat_request::context_overflow(400, &json!({ "error": { "message": message } }).to_string());
    if let Some(StreamError::Failed { message }) = &stream_error
        && tripped
        && too_long(message).is_none()
    {
        stream_error = Some(StreamError::RateLimit { message: message.clone() });
    }
    // 出了字以后断的、说自己不行的：同没有结束标记的，出来的照收
    let (outcome, broken) = match (outcome, &stream_error) {
        (Err(Failure::Network(message)), _) if first.is_some() => (Ok(false), Some(message)),
        (Ok(_), Some(StreamError::RateLimit { message })) if first.is_some() && !is_agent_power(model) => {
            let message = message.clone();
            stream_error = None;
            (Ok(false), Some(message))
        }
        (outcome, _) => (outcome, None),
    };
    // its：是它自己一时忙。答过话的模型几次都不行，就等它缓过来；没答过的（多半名字写错了）、顶上来的（换别的）算没做成
    let again = |its: bool, message: String, delay: f64, on: &mut dyn FnMut(Event)| {
        if attempt >= MAX_ATTEMPTS {
            let patient = model.stands_for.is_none()
                && !model.base_url.starts_with("power:")
                && crate::usage::answered(&model.base_url, &model.secret_name, &model.model, None);
            return if patient { Request::Busy { its, message } } else { Request::Failed(message) };
        }
        on(Event::Notice(format!("{message}——{delay:.0} 秒后重试（第 {attempt} 次）")));
        wait(delay, cancel);
        Request::Retry
    };
    // 没连上、断了，手上什么也没有：用成过的服务现在问都问不到，等它；问得到的照旧重试几次。Friday 的能力（自己起的）不等
    let lost = |message: String, on: &mut dyn FnMut(Event)| {
        if offline(model, &stop) {
            return Request::Away { base: base.clone(), message };
        }
        again(false, message, chat_request::retry_delay(attempt, None), on)
    };
    let now = chrono::Utc::now();
    let resume = |seconds: Option<f64>| seconds.map(|seconds| now + chrono::Duration::milliseconds((seconds * 1000.0).round() as i64));
    match outcome {
        Ok(saw_done) => {
            match stream_error {
                Some(StreamError::RateLimit { message }) => {
                    return again(!tripped, message, chat_request::retry_delay(attempt, None), on);
                }
                Some(StreamError::Quota { limit, reset, message }) => {
                    return match wait_kind(limit) {
                        Some(kind) => Request::Quota { kind, resume_at: resume(reset), message },
                        None => Request::Failed(format!("额度用完了：{message}")),
                    };
                }
                Some(StreamError::Failed { message }) => {
                    return match too_long(&message).filter(|_| first.is_none()) {
                        Some(found) => shorten(brain, found, attempt, on),
                        None => Request::Failed(message),
                    };
                }
                None => {}
            }
            let mut object = parser.result().as_object().cloned().unwrap_or_default();
            // 智谱：太长了不报错，一个字不出就停
            if first.is_none() && object.get("finishReason").and_then(Value::as_str) == Some("model_context_window_exceeded") {
                return shorten(brain, (0, 0), attempt, on);
            }
            let mut cut = None;
            let marked = saw_done || finished || object.get("finishReason").is_some_and(Value::is_string);
            let ended = marked || broken.is_none() && marks(&engine_id) == Some(false);
            if marked {
                note_marks(&engine_id, true);
            }
            if !cancel.load(Ordering::Relaxed)
                && let Some((transient, message)) = chat_stream::interrupted(
                    object.get("finishReason").and_then(Value::as_str),
                    ended || object.get("loop").is_some_and(|found| !found.is_null()),
                )
            {
                let clean = broken.is_none();
                let message = broken.unwrap_or(message);
                // 被拦下的；Claude Code 自己的智能体做到哪了接不回来
                if !transient || is_agent_power(model) && first.is_some() {
                    return Request::Failed(message);
                }
                // 断在参数中间的工具当没调（接着写的时候重新调）；前面说完整的照做
                let mut called = false;
                if let Some(calls) = object.get_mut("toolCalls").and_then(Value::as_array_mut) {
                    calls.retain(|call| call["arguments"].as_str().is_some_and(|text| chat_stream::arguments_object(text).is_some()));
                    called = !calls.is_empty();
                }
                let said = object.get("content").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty());
                // 还没说出什么（只想了一会儿）就断了：重发；说了一半的照收，下一段从断的地方接着写
                if !said && !called {
                    return lost(message, on);
                }
                on(Event::Notice(format!("{message}——从断的地方接着写")));
                object.insert("finishReason".into(), json!("length"));
                cut = Some(Cut { message, clean });
            }
            // 还没回话就被停下的，不知道成没成
            if !headers.is_empty() {
                let recovered = crate::usage::note_success(&model.base_url, &model.secret_name, &model.model, &header, now);
                note_usage(model, context, recovered);
            }
            Request::Done { pass: engine_loop::pass_from(&object), started, finished: now_ms(), first, images: !images.is_empty(), cut }
        }
        Err(Failure::Network(message)) => lost(message, on),
        Err(Failure::Status { status, body: reply, retry_after }) => {
            let status_code = status as i64;
            *fault = Some(json!({ "model": model.model, "url": asked, "status": status, "body": raw(&reply) }));
            if let Some(found) = chat_request::context_overflow(status_code, &reply) {
                return shorten(brain, found, attempt, on);
            }
            // 改了什么记在引擎上，重发时请求体、地址按记下的拼
            if attempt < MAX_ATTEMPTS
                && let Some(fixed) = wire.refused(status_code, &reply, &body, &engine_id)
            {
                if fixed["vision"] == json!(false) {
                    refuse_images(brain, model);
                }
                on(Event::Notice(match (fixed["note"].as_str(), fixed["dropped"].as_array()) {
                    // 思考关不掉 / 只认某几档、不收图（friday-core 2026-11-26）：它说改成了什么
                    (Some(note), _) => note.to_string(),
                    (None, Some(names)) => {
                        let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
                        format!("模型不接受参数 {}，去掉重发", names.join("、"))
                    }
                    (None, None) => "模型要用 Responses 接口，换过去重发".into(),
                }));
                return Request::Retry;
            }
            if attempt < MAX_ATTEMPTS {
                let size = if images.is_empty() { 0 } else { body.to_string().len() as u64 };
                if let Some(note) = crate::pictures::refused(&engine_id, status, &reply, &images, size) {
                    on(Event::Notice(note));
                    return Request::Retry;
                }
                // 没带图还说整个请求太大：只能是话太多
                if crate::pictures::oversized(status, &reply) {
                    return shorten(brain, (0, 0), attempt, on);
                }
            }
            match quota::classify(status_code, &reply) {
                Some(limit @ (Limit::Usage | Limit::Balance)) => {
                    let kind = wait_kind(limit).unwrap();
                    let message = Failure::Status { status, body: reply.clone(), retry_after }.detail();
                    return Request::Quota { kind, resume_at: resume(quota::reset_delay(header, &reply, now)), message };
                }
                Some(Limit::Denied) => {
                    return Request::Failed(Failure::Status { status, body: reply, retry_after }.message());
                }
                Some(Limit::RateLimit) => {
                    let reset = quota::reset_delay(header, &reply, now);
                    return Request::RateLimited { status, reset, message: Failure::Status { status, body: reply, retry_after }.detail() };
                }
                _ => {}
            }
            if status == 429 || status >= 500 {
                let its = matches!(status, 429 | 502 | 503 | 529);
                return again(its, format!("服务繁忙（HTTP {status}）"), chat_request::retry_delay(attempt, retry_after), on);
            }
            Request::Failed(Failure::Status { status, body: reply, retry_after }.message())
        }
    }
}

/// 流里的报错是服务自己出了错（不是这段请求不对）：OpenAI 的 server_error、智谱的 500 / 1234（网络错误）……
fn stumbled(chunk: &Value) -> bool {
    let error = [&chunk["error"], &chunk["response"]["error"]].into_iter().find(|error| error.is_object()).unwrap_or(chunk);
    let says = |value: &Value| match value {
        Value::String(text) => {
            matches!(
                text.as_str(),
                "server_error"
                    | "api_error"
                    | "internal_error"
                    | "internal_server_error"
                    | "timeout_error"
                    | "service_unavailable"
                    | "service_unavailable_error"
                    | "1234"
            ) || text.len() == 3 && text.starts_with('5') && text.parse::<u16>().is_ok()
        }
        value => value.as_i64().is_some_and(|code| (500..600).contains(&code) || code == 1234),
    };
    says(&error["type"]) || says(&error["code"])
}

/// 额度用完 / 余额不足（同 Friday）：记下来，能换别的模型就换（返回换上的那个，见 standin.rs）；换不了就等它恢复，返回 None 是照原来的再试。
/// 等着的时候：这家恢复了（充了值、提前重置）、用户叫现在再试（sessions.retry）、在会话上改选了别的模型、有了能换的，都不再等
#[allow(clippy::too_many_arguments)]
fn out_of_quota(
    model: &Model,
    context: &Context,
    kind: quota::WaitKind,
    resume_at: Option<chrono::DateTime<chrono::Utc>>,
    message: &str,
    quota_waits: &mut i64,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Event),
) -> Option<Model> {
    let now = chrono::Utc::now();
    crate::usage::note_quota(&model.base_url, &model.secret_name, kind_name(kind), resume_at, now);
    note_usage(model, context, true);
    let mut chosen = context.prefs.engine.clone();
    let mut elsewhere = |on: &mut dyn FnMut(Event)| {
        let other = picked(&mut chosen, model, context);
        let said = other.as_ref().map(|other| format!("改用 {} 接着做", other.model));
        let other = other.or_else(|| standin::find(model))?;
        on(Event::Notice(said.unwrap_or_else(|| standin::switched(model, kind, resume_at, &other))));
        Some(other)
    };
    // 顶上来的这个也用完了、又没有别的能换：等的是原来那个
    if let Some(other) = elsewhere(on).or_else(|| standin::first(model)) {
        return Some(other);
    }
    *quota_waits += 1;
    let planned = quota::wait_for(kind, resume_at, *quota_waits, now);
    let text = quota::wait_text(kind, planned.resume_at, planned.known, now);
    // 先记上再说：界面一看到在等，马上就能叫它再试。派出去的停在哪也先记，这时大脑没了也接得着（主智能体的要带上说的这句，说了再记）
    let waiting = standin::wait(&context.session, context.me.as_ref().map(|me| me.id.as_str()));
    // Claude Code 的不记：它自己的智能体做到哪了接不回来
    let key = crate::usage::observed_key(&model.base_url, &model.secret_name);
    let rests = json!({ "kind": kind_name(kind), "resumeAt": planned.resume_at.to_rfc3339(), "key": key });
    let hold = || if is_agent_power(model) { None } else { context.hold(json!({ "type": "quota", "data": rests })) };
    let early = context.me.as_ref().and_then(|_| hold());
    on(Event::Quota {
        text: format!("{text}（{}）", message.chars().take(200).collect::<String>()),
        kind: kind_name(kind).to_string(),
        resume_at: planned.resume_at.to_rfc3339(),
    });
    let _held = early.or_else(hold);
    let mut seconds = (planned.resume_at - now).num_milliseconds().max(0) as f64 / 1000.0;
    // 测试用：最多等这么多秒（真用时没有这个变量）
    if let Some(most) = std::env::var("EDITH_QUOTA_WAIT_MAX").ok().and_then(|value| value.parse::<f64>().ok()) {
        seconds = seconds.min(most);
    }
    // 两样谁先到算谁：电脑睡着的时候只有钟点在走，钟点往回拨了还有过了多久
    let until = std::time::Instant::now() + Duration::from_secs_f64(seconds);
    let at = now + chrono::Duration::milliseconds((seconds * 1000.0) as i64);
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
        let left = left.min((at - chrono::Utc::now()).num_milliseconds() as f64 / 1000.0);
        if left <= 0.0 || cancel.load(Ordering::Relaxed) {
            return None;
        }
        wait(left.min(1.0), cancel);
        if let Some(other) = waiting.wanted(model) {
            on(Event::Notice(format!("改用 {} 接着做", other.model)));
            return Some(other);
        }
        if waiting.nudged() {
            // 自己叫的不算：下次照旧隔这么久再试
            *quota_waits -= 1;
            on(Event::Notice("现在再试一次".into()));
            return None;
        }
        if crate::usage::recovered(&model.base_url, &model.secret_name) {
            on(Event::Notice("额度恢复了，接着做".into()));
            return None;
        }
        if let Some(other) = elsewhere(on) {
            return Some(other);
        }
    }
}

/// 用户在会话上改选了、又不是这个。和用完的是同一家也给它试：有的服务每个模型各算各的。chosen：上回看的时候选的
fn picked(chosen: &mut Option<String>, model: &Model, context: &Context) -> Option<Model> {
    let wanted = context.prefs.now(&context.session).engine;
    if wanted == *chosen {
        return None;
    }
    *chosen = wanted;
    Model::load_engine(chosen.as_deref()).ok().filter(|other| other.id != model.id)
}

/// 用成过的服务现在问都问不到：没有网，或者它那边停了。Friday 的能力（自己起的）不算
fn offline(model: &Model, stop: &dyn Fn() -> bool) -> bool {
    let known = !model.base_url.starts_with("power:") && crate::usage::worked(&model.base_url, &model.secret_name);
    // 顶上来的：原来那家还问得到，就是它自己那边停了，换别的（standin::give_up）
    let alone = || standin::first(model).is_none_or(|other| !http::reachable(&other.base_url, stop));
    known && !http::reachable(&model.base_url, stop) && alone() && !stop()
}

/// 断网前刚做完的几步里有自己会上网的（命令、能力和 MCP 的工具；搜网页、看网页没网时自己等过了）：给模型补的一句。
/// 它读得到就是网通了，可结果里写的还是那时候的「连不上」，光看这个多半就去跟用户说做不了
fn offline_note(messages: &[Value]) -> Option<Value> {
    let note = json!({ "role": "user", "content": prompts::text("edith.back-online", &args(&[]), None) });
    let since = messages.iter().rposition(|message| message["role"] == "assistant")?;
    let outside = |name: &str| name == "run_shell" || name.contains("__");
    let went = messages[since..].iter().any(|one| one["role"] == "tool" && one["name"].as_str().is_some_and(outside));
    (went && !messages[since..].contains(&note)).then_some(note)
}

/// 等服务什么
enum Lack<'a> {
    /// 连不上了（没网、它那边停了）：问哪里
    Line(&'a str),
    /// 连得上，它说自己不行：小请求答得了几回、这段还是不行
    Strength(&'a mut i64),
}

/// 用过的服务连不上了、不行了：隔一会儿问一声，好了接着做。多久都等，同等额度：界面上看得到，能叫现在再试、改选别的模型
/// （返回改选的那个），大脑没了也接得着
fn out_of_service(
    model: &Model,
    context: &Context,
    mut lack: Lack,
    message: &str,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Event),
) -> Option<Model> {
    let since = chrono::Utc::now();
    // 忙的时候问得稀一些：每问一次它都要答一句
    let (kind, text, over, mut pause, most) = match lack {
        Lack::Line(_) => ("network", "等连上了自己接着做", "连上了，接着做", 2.0, 20.0),
        Lack::Strength(_) => ("busy", "等它缓过来自己接着做", "缓过来了，接着做", 30.0, 120.0),
    };
    if let Some(test) = std::env::var("EDITH_QUOTA_WAIT_MAX").ok().and_then(|value| value.parse::<f64>().ok()) {
        pause = f64::min(pause, test);
    }
    let waiting = standin::wait(&context.session, context.me.as_ref().map(|me| me.id.as_str()));
    let resume_at = since.to_rfc3339();
    let key = crate::usage::observed_key(&model.base_url, &model.secret_name);
    let hold = || context.hold(json!({ "type": "quota", "data": { "kind": kind, "resumeAt": resume_at, "key": key } }));
    let early = context.me.as_ref().and_then(|_| hold());
    on(Event::Quota { text: format!("{message}——{text}"), kind: kind.into(), resume_at: resume_at.clone() });
    let _held = early.or_else(hold);
    let mut chosen = context.prefs.engine.clone();
    let mut asked = 0;
    loop {
        let until = std::time::Instant::now() + Duration::from_secs_f64(pause);
        while std::time::Instant::now() < until {
            wait(0.5, cancel);
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if waiting.nudged() {
                on(Event::Notice("现在再试一次".into()));
                return None;
            }
            if let Some(other) = waiting.wanted(model).or_else(|| picked(&mut chosen, model, context)) {
                on(Event::Notice(format!("改用 {} 接着做", other.model)));
                return Some(other);
            }
        }
        let stop = || cancel.load(Ordering::Relaxed) || waiting.nudged();
        let well = match &mut lack {
            Lack::Line(base) => http::reachable(base, stop),
            Lack::Strength(times) => {
                let one = model.clone();
                // 别的会话刚用成了，不用再问
                let well = crate::usage::answered(&model.base_url, &model.secret_name, &model.model, Some(since))
                    || http::unless(stop, move || vision::awake(&one));
                **times += i64::from(well);
                well
            }
        };
        if well {
            on(Event::Notice(over.into()));
            return None;
        }
        // 最短的那句不一定准（有的服务偏不答）：问了几回都没答，拿这一段真的试一次
        asked += 1;
        if asked == 4 && kind == "busy" {
            return None;
        }
        pause = f64::min(pause * 1.5, most);
    }
}

/// 循环要的：这个模型的地址、名字、能做什么；顺便问一次它家装得下多长
fn loop_config(model: &Model) -> engine_loop::Config {
    crate::limits::ask(model);
    engine_loop::Config {
        engine_id: model.engine_id(),
        model: model.model.clone(),
        base_url: model.base_url.clone(),
        supports_vision: sees(model),
        // Claude Code 用它自己的工具（EDITH 的不发）
        supports_tools: !is_agent_power(model),
        thinking: model.thinking.clone(),
        extra_body: model.extra_body.clone(),
        context_tokens: Some(model.context_tokens),
    }
}

/// 设置里跟着模型走的那几样
fn tune(settings: &mut Settings, model: &Model, context: &Context) {
    settings.temperature = model.temperature;
    settings.enable_thinking = model.enable_thinking;
    settings.reasoning_effort = None;
    // Friday 选的思考档位（这个模型能调的才管用）
    if let Some(level) = context.prefs.thinking.as_deref().filter(|_| model.thinking != "none") {
        settings.enable_thinking = level != "off";
        settings.reasoning_effort = match level {
            "low" | "medium" | "high" => Some(level.to_string()),
            // 更高的两档只有 Claude 自己的接口认
            "xhigh" | "max" if friday_core::claude::speaks(&model.base_url) => Some(level.to_string()),
            "xhigh" | "max" | "ultra" => Some("high".into()),
            _ => None,
        };
    }
    // Claude Code：被截断时也不追一条「接着写」（桥会当成用户说的下一句）
    settings.continues_when_truncated = !is_agent_power(model);
    // v2.86 同 Friday：一次运行里越跑越长时折叠较早的步骤（预算两倍），折过的步骤也有上限
    let echoes = crate::folds::echoes_reasoning(&model.base_url, &model.model);
    settings.folding = Some((crate::folds::session_budget(), echoes, crate::folds::special(context.history_turn.is_some())));
}

/// 做到一半换成 other 接着做（None 是照原来的）
fn change(brain: &mut Loop, settings: &mut Settings, model: &mut Model, other: Option<Model>, context: &Context) {
    if let Some(other) = other {
        *model = other;
        tune(settings, model, context);
        brain.switch(loop_config(model));
        brain.configure(settings.clone());
    }
}

/// 一段请求的用量，写上是哪个模型答的
fn counted(model: &Model, mut stats: Value) -> Event {
    stats["model"] = json!(model.model);
    Event::Stats(stats)
}

/// 系统提示、工具和别的几样：calls 是调过的工具（按需的那些照它给）
fn settle(model: &Model, cwd: &Path, context: &Context, calls: &[Value]) -> Settings {
    refresh_prompts();
    let base = match &context.me {
        Some(me) => crate::team::instructions(cwd, me),
        None => instructions(cwd),
    };
    let mut extra = on_demand(context);
    if context.me.is_none() && !context.instructions.trim().is_empty() {
        extra =
            [context.instructions.trim().to_string(), extra].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    }
    // 计划模式、工作流（工作流只给主智能体：它定流程、子智能体照步骤做）
    let modes = [
        context.prefs.plan().then(|| prompts::text("edith.plan-mode", &args(&[]), None)),
        (context.me.is_none() && context.prefs.workflow()).then(|| prompts::text("edith.workflow-mode", &args(&[]), None)),
    ];
    for mode in modes.into_iter().flatten() {
        extra = [extra, mode].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    }
    let mut settings = Settings {
        instructions: if extra.is_empty() { base } else { format!("{base}\n\n{extra}") },
        tools: tool_specs(context, calls),
        // 请求数 = 轮数 + 1（到上限时不带工具再请求一次，交付已有的结果；同 Friday 助手）
        max_tool_rounds: context.prefs.tool_rounds.filter(|_| context.me.is_none()).map_or(MAX_TOOL_ROUNDS, |rounds| rounds + 1),
        has_dispatch: true,
        folded_budget: crate::folds::session_folded_budget(),
        history_turn: context.history_turn,
        ..Settings::default()
    };
    tune(&mut settings, model, context);
    settings
}

/// 一轮做完了，单独再问一句：给的还是那一套系统提示和工具（前面的都命中缓存），回的话不给人看、不进历史。
/// 要的是它调 name 这个工具：调了的返回参数。出错、没调都算没有。on 只收得到用量（算进这一轮）
pub fn aside(
    turn: &Turn,
    text: &str,
    name: &str,
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    on: &mut dyn FnMut(Event),
) -> Option<Map<String, Value>> {
    let model = &turn.model;
    let mut calls = context.prior_calls.as_ref().map_or_else(Vec::new, |prior| prior.to_vec());
    calls.extend(calls_of(&turn.appended));
    let mut brain = Loop::new(loop_config(model), turn.history.clone());
    brain.begin(settle(model, cwd, context, &calls));
    brain.fold_from_here();
    brain.append(vec![json!({ "role": "user", "content": text })]);
    if brain.prepare(None, None)["probe"].as_bool() == Some(true) {
        brain.prepare(Some(None), None);
    }
    let Request::Done { pass, started, finished, first, .. } =
        request(&mut brain, model, context, true, false, 1, &mut None, cancel, &mut |_| {})
    else {
        return None;
    };
    on(counted(model, brain.pass_done(pass, started, finished, first, 1_000_000)));
    let decision = brain.decide(!cancel.load(Ordering::Relaxed), None);
    let call = decision["calls"].as_array()?.iter().find(|call| call["name"] == name && !call["rejected"].is_string())?;
    call["arguments"].as_object().cloned()
}

/// 干一轮。interject：工具跑完、下一段请求之前取等着补充的话（已经包好给模型看的样子）
#[allow(clippy::too_many_arguments)]
pub fn run(
    model: &Model,
    history: Vec<Value>,
    user_text: &str,
    images: &[String],
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    on: &mut dyn FnMut(Event),
    interject: &mut dyn FnMut() -> Vec<String>,
) -> Turn {
    carry_on(model, history, vec![said(user_text, images)], (&[], &[]), cwd, cancel, context, on, interject)
}

/// 从接上了 messages 的地方往下干。held：停在那儿等人时大脑没了，手上还没做的几个工具（停在第一个上）、前面几个给的图
#[allow(clippy::too_many_arguments)]
pub fn carry_on(
    model: &Model,
    history: Vec<Value>,
    messages: Vec<Value>,
    held: (&[Value], &[String]),
    cwd: &Path,
    cancel: &AtomicBool,
    context: &Context,
    on: &mut dyn FnMut(Event),
    interject: &mut dyn FnMut() -> Vec<String>,
) -> Turn {
    let mut model = model.clone();
    // v2.86 按需工具按原样历史里调过的算（主智能体：会话存档；子智能体：它自己的历史）+ 这一段调的
    let mut calls: Vec<Value> = match &context.prior_calls {
        Some(prior) => prior.to_vec(),
        None => calls_of(&history),
    };
    calls.extend(calls_of(&messages));
    let mut settings = settle(&model, cwd, context, &calls);
    let mut brain = Loop::new(loop_config(&model), history);
    brain.begin(settings.clone());
    // 主智能体：之前几轮归会话的整理管（folds.rs），这一段只折自己的步骤；子智能体整段都折
    if context.me.is_none() {
        brain.fold_from_here();
    }
    let said = messages.iter().rev().filter(|message| message["role"] == "assistant").filter_map(|message| message["content"].as_str());
    let mut answer = said.into_iter().find(|text| !text.trim().is_empty()).unwrap_or("").to_string();
    brain.append(messages);
    let finish = |brain: &Loop, model: &Model, answer: String, error: Option<String>, stopped: bool| Turn {
        model: model.clone(),
        history: brain.history().to_vec(),
        appended: brain.appended().to_vec(),
        answer,
        error,
        fault: None,
        stopped,
    };
    let before = context.pending.as_ref().map_or(0, |pending| pending.lock().unwrap().len());
    let keep = |brain: &Loop| {
        if let Some(draft) = &context.draft {
            draft.keep(before, brain.appended());
        }
    };
    // 2026-11-26 这一轮带图用了能不能看图还没确认的模型、接口收了图（做完时等核对的结果，images_dropped）
    let mut unverified = false;
    let mut stuck = Stuck::default();
    // 断在一半、被长度截断的：前面写了的（最后说的是两半拼起来）；上一段是不是没有结束标记
    let (mut half, mut unmarked) = (String::new(), false);
    // 做手上这几个工具，结果接回去；返回的是到此为止了。given：接着做的，前面几个给的图
    let mut act = |brain: &mut Loop,
                   settings: &mut Settings,
                   model: &Model,
                   answer: &str,
                   todo: &Value,
                   given: Option<&[String]>,
                   on: &mut dyn FnMut(Event),
                   interject: &mut dyn FnMut() -> Vec<String>|
     -> Option<Turn> {
        keep(brain);
        let mut results = Vec::new();
        crate::tools::set_vision(sees(model));
        crate::tools::take_images();
        let mut images: Vec<String> = given.map(<[String]>::to_vec).unwrap_or_default();
        let (doing, begun) = (Stuck::calls_of(todo), std::time::Instant::now());
        let blocked = stuck.blocks(&doing);
        let todo = todo.as_array().map(Vec::as_slice).unwrap_or_default();
        for (at, call) in todo.iter().enumerate() {
            let id = call["id"].as_str().unwrap_or("").to_string();
            let name = call["name"].as_str().unwrap_or("").to_string();
            let arguments = call["arguments"].as_object().cloned().unwrap_or_default();
            // 接着做的那一个，界面上已经有了
            if at > 0 || given.is_none() {
                on(Event::Tool { id: id.clone(), name: name.clone(), arguments: Value::Object(arguments.clone()) });
            }
            if let Some(draft) = &context.draft {
                draft.batch(&todo[at..], &images);
            }
            crate::tools::take_lines();
            let outcome = if let Some(rejected) = call["rejected"].as_str() {
                Outcome { ok: false, text: rejected.to_string() }
            } else if cancel.load(Ordering::Relaxed) {
                Outcome { ok: false, text: "（用户停下了，没有执行）".into() }
            } else if blocked {
                let times = stuck.times;
                Outcome {
                    ok: false,
                    text: format!(
                        "没有执行：这一步和前面 {times} 次一模一样，结果也一样。换个做法；是在等什么就先等一会儿（sleep）再看；做不下去就直接说卡在哪"
                    ),
                }
            } else if name == crate::history::NAME && context.me.is_none() {
                // v2.86 看这段会话较早的原文：存档 + 这一轮还没存的
                crate::history::run(&arguments, context, brain.appended())
            } else {
                execute(&id, &name, &arguments, cwd, cancel, context, model, on)
            };
            let lines = crate::tools::take_lines();
            images.extend(crate::tools::take_images());
            let media = crate::tools::take_media();
            on(Event::Result { id: id.clone(), name: name.clone(), ok: outcome.ok, text: outcome.text.clone(), lines, media });
            if let Some(draft) = &context.draft {
                draft.result(&json!({ "role": "tool", "tool_call_id": id, "name": name, "content": outcome.text }));
            }
            results.push((id, name, outcome.text));
        }
        if let Some(draft) = &context.draft {
            draft.batch(&[], &[]);
        }
        let texts = results.iter().map(|(_, _, text)| text.as_str()).collect::<Vec<_>>().join("\n");
        stuck.note(doing, texts, begun.elapsed().as_secs() < 2);
        let added: Vec<Value> = interject().into_iter().map(|text| json!({ "role": "user", "content": text })).collect();
        if !added.is_empty() {
            on(Event::Notice(format!("收到 {} 段补充，接着做时一起考虑", added.len())));
        }
        // 截图：跟在工具结果后面一条用户消息（图片记路径、发请求时才读成 base64；较早的截图 friday-core 换成一句话）
        let image_message = (!images.is_empty()).then(|| {
            let mut parts: Vec<Value> =
                images.iter().map(|path| json!({ "type": "image_url", "image_url": { "url": format!("{IMAGE_PREFIX}{path}") } })).collect();
            parts.push(json!({ "type": "text", "text": format!("{}上面是工具给的图", friday_core::engine_loop::IMAGE_MARKER) }));
            json!({ "role": "user", "content": parts })
        });
        let wanted: Vec<Value> = added.iter().filter_map(crate::between::wanted).collect();
        brain.tool_results(results, images.len(), image_message, added, None);
        if stuck.times >= Stuck::STOP {
            return Some(finish(
                brain,
                model,
                answer.to_string(),
                Some(format!("模型连着 {} 次做一模一样的一步，先停下了：换个说法，或者换个模型", stuck.times)),
                false,
            ));
        }
        // 这一步取回了工具（load_tools）、或者调了还没给的按需工具：下一段请求就给它们
        if let Some(last) = brain.appended().iter().rev().find(|message| message["tool_calls"].is_array()) {
            calls.extend(calls_of(std::slice::from_ref(last)));
        }
        calls.extend(wanted);
        let tools_next = tool_specs(context, &calls);
        if tools_next.len() != settings.tools.len() {
            settings.tools = tools_next;
            brain.configure(settings.clone());
        }
        None
    };
    if !held.0.is_empty()
        && let Some(turn) = act(&mut brain, &mut settings, &model, &answer, &json!(held.0), Some(held.1), on, interject)
    {
        return turn;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return finish(&brain, &model, answer, None, true);
        }
        keep(&brain);
        let mut prepared = brain.prepare(None, None);
        if prepared["probe"].as_bool() == Some(true) {
            // 本地大模型先问上下文上限：EDITH 不问，按记下的 / 报错里的算
            prepared = brain.prepare(Some(None), None);
        }
        for key in ["fitted", "folded", "trimmed"] {
            if prepared[key].is_object() {
                on(Event::Notice("历史太长，压短了较早的部分".into()));
            }
        }
        let include_tools = prepared["includeTools"].as_bool().unwrap_or(true);
        let show_reasoning = prepared["showReasoning"].as_bool().unwrap_or(true);
        let mut attempt = 1;
        let mut quota_waits = 0;
        // 这一段被限流了几次、累计等了多久（秒）
        let (mut rate_limits, mut throttled) = (0, 0.0);
        let mut empty = 0;
        let mut fault = None;
        // 服务说自己不行、小请求又答得了：这样几回了
        let mut well = 0;
        let (mut pass, started, finished, first, mut cut) = loop {
            let asked = match request(&mut brain, &model, context, include_tools, show_reasoning, attempt, &mut fault, cancel, on) {
                // 别的都答，就这一段老是不行：不是它忙
                Request::Busy { its: false, message } if well >= 3 => Request::Failed(message),
                asked => asked,
            };
            match asked {
                Request::Done { pass, started, finished, first, images, cut } => {
                    // 能不能看图还没确认、接口收了图：在后台发一张小图核对它是不是真看到了（不挡这一轮）
                    if images && vision::needs_probe(&model) {
                        vision::confirm(&model);
                        unverified = true;
                    }
                    if !silent(&pass) || cancel.load(Ordering::Relaxed) || is_agent_power(&model) {
                        break (pass, started, finished, first, cut);
                    }
                    // 这一轮前面说过话的（干完活了没别的要说）就到这；一句没说过的再问两次，还是空的才算出错。空话不记进历史
                    if !answer.is_empty() {
                        on(counted(&model, brain.pass_done(pass, started, finished, first, 1_000_000)));
                        return finish(&brain, &model, answer, None, false);
                    }
                    empty += 1;
                    if empty > 2 {
                        return finish(&brain, &model, answer, Some("模型连着 3 次什么也没回：再说一次，或者换个模型".into()), false);
                    }
                    on(Event::Notice(format!("模型什么也没回，再问一次（第 {empty} 次）")));
                }
                Request::Retry => attempt += 1,
                Request::RateLimited { status, reset, message } => {
                    // 同 Friday（2026-11-26 239 上实测：智谱免费模型账号级限流 1302 时，以前退避 5 次、约 1 分钟就判这一轮失败）：
                    // 不算进重试次数，按 rate_limit_delay 等一会儿重发（服务说了多久就按它）；累计等了 10 分钟还不行、或服务说要等更久，
                    // 当成额度用完，走下面等额度的路（这一轮先停下，到点接着做）
                    rate_limits += 1;
                    let jitter = i64::from(uuid::Uuid::new_v4().as_bytes()[0]) * 1000 / 256;
                    let delay = chat_request::rate_limit_delay(rate_limits, reset, jitter);
                    throttled += delay.max(1.0);
                    let patience = rate_limit_patience();
                    if throttled <= patience {
                        on(Event::Notice(format!("限流（HTTP {status}）——{delay:.0} 秒后重试（第 {rate_limits} 次）")));
                        wait(delay, cancel);
                    } else {
                        let note =
                            if reset.unwrap_or(0.0) > patience { "" } else { "持续被限流超过 10 分钟，放弃这次请求。" };
                        let now = chrono::Utc::now();
                        let resume_at = reset
                            .filter(|seconds| *seconds > 0.0)
                            .map(|seconds| now + chrono::Duration::milliseconds((seconds * 1000.0).round() as i64));
                        (rate_limits, throttled) = (0, 0.0);
                        let message = format!("{note}{message}");
                        let other =
                            out_of_quota(&model, context, quota::WaitKind::Usage, resume_at, &message, &mut quota_waits, cancel, on);
                        change(&mut brain, &mut settings, &mut model, other, context);
                        attempt = 1;
                    }
                }
                Request::Away { base, message } => {
                    // 等之前就补上：等着的时候大脑没了，接着做的也读得到
                    if let Some(note) = offline_note(brain.appended()).filter(|_| include_tools) {
                        brain.append(vec![note]);
                        keep(&brain);
                    }
                    let other = out_of_service(&model, context, Lack::Line(&base), &message, cancel, on);
                    change(&mut brain, &mut settings, &mut model, other, context);
                    attempt = 1;
                }
                Request::Busy { message, .. } => {
                    let other = out_of_service(&model, context, Lack::Strength(&mut well), &message, cancel, on);
                    // 等过了还不行就接着等，不用再从头试六次
                    attempt = if other.is_some() { 1 } else { MAX_ATTEMPTS - 1 };
                    change(&mut brain, &mut settings, &mut model, other, context);
                }
                Request::Quota { kind, resume_at, message } => {
                    let other = out_of_quota(&model, context, kind, resume_at, &message, &mut quota_waits, cancel, on);
                    change(&mut brain, &mut settings, &mut model, other, context);
                    attempt = 1;
                }
                Request::Failed(message) => {
                    // 顶上来的这个也用不了：再换一个，没有了就等原来的
                    if let Some(first) = standin::give_up(&model).filter(|_| !cancel.load(Ordering::Relaxed)) {
                        on(Event::Notice(format!("{} 用不了（{}）", model.model, message.chars().take(120).collect::<String>())));
                        let rest = crate::usage::resting(&first.base_url, &first.secret_name, chrono::Utc::now());
                        change(&mut brain, &mut settings, &mut model, Some(first), context);
                        if let Some(rest) = rest {
                            let other =
                                out_of_quota(&model, context, rest.kind, rest.known, "没有别的能换了", &mut quota_waits, cancel, on);
                            change(&mut brain, &mut settings, &mut model, other, context);
                        }
                        attempt = 1;
                        continue;
                    }
                    if prepared["wrapUp"].as_bool() == Some(true) {
                        let text = brain.wrap_up_failed();
                        on(Event::Text(text.clone()));
                        return finish(&brain, &model, text, None, false);
                    }
                    return Turn { fault, ..finish(&brain, &model, answer, Some(message), false) };
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return finish(&brain, &model, answer, None, true);
            }
        };
        // 接着写的也没有结束标记、这个模型又从来没给过：它就是不给，不是断了
        let clean = cut.as_ref().is_some_and(|cut| cut.clean);
        if clean && unmarked && marks(&model.engine_id()) != Some(true) {
            note_marks(&model.engine_id(), false);
            pass.finish_reason = None;
            cut = None;
        }
        unmarked = clean;
        if !pass.content.trim().is_empty() {
            answer = format!("{half}{}", pass.content);
        }
        half = if pass.finish_reason.as_deref() == Some("length") && pass.tool_calls.is_empty() { answer.clone() } else { String::new() };
        on(counted(&model, brain.pass_done(pass, started, finished, first, 1_000_000)));
        let decision = brain.decide(!cancel.load(Ordering::Relaxed), None);
        for chunk in decision["chunks"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            on(Event::Text(chunk.to_string()));
        }
        match decision["next"].as_str() {
            Some("prepare") => continue,
            Some("tools") => {}
            _ => {
                if std::mem::take(&mut unverified)
                    && !cancel.load(Ordering::Relaxed)
                    && images_dropped(&mut brain, &model, context, cancel, on)
                {
                    continue;
                }
                // 接着写了几次还是断：没说完，不能当成做完了
                let stopped = cancel.load(Ordering::Relaxed);
                return finish(&brain, &model, answer, cut.map(|cut| cut.message).filter(|_| !stopped), stopped);
            }
        }
        if let Some(turn) = act(&mut brain, &mut settings, &model, &answer, &decision["calls"], None, on, interject) {
            return turn;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{IMAGE_PREFIX, Prefs, inline_images, offline_note};
    use serde_json::{Value, json};

    /// 断过网：刚做完的几步里有会上网的才补一句，补过了不再补；早先的那几步模型已经看过了，不算
    #[test]
    fn says_the_line_was_down_only_after_what_goes_out() {
        let call = || json!({ "role": "assistant", "content": "", "tool_calls": [] });
        let tool = |name: &str| json!({ "role": "tool", "tool_call_id": "a", "name": name, "content": "没连上" });
        let user = |text: &str| json!({ "role": "user", "content": text });
        let said = |messages: &[Value]| offline_note(messages).is_some();
        assert!(said(&[user("推"), call(), tool("read_file"), tool("run_shell")]));
        assert!(said(&[call(), tool("friday__run_in_terminal"), user("补一句")]));
        assert!(!said(&[user("推")]) && !said(&[call(), tool("read_file"), tool("web_search")]));
        assert!(!said(&[call(), tool("run_shell"), call(), tool("read_file")]));
        let noted = [call(), tool("run_shell")];
        let note = offline_note(&noted).unwrap();
        assert!(!said(&[&noted[..], &[note]].concat()));
    }

    /// 坏图、没了的图换成一句话：不然整个请求被打回来，这段会话之后每句都失败
    #[test]
    fn a_broken_picture_never_goes_out() {
        let bad = std::env::temp_dir().join(format!("edith-bad-{}.png", std::process::id()));
        std::fs::write(&bad, "<html>404</html>").unwrap();
        let url = |path: &str| json!({ "type": "image_url", "image_url": { "url": format!("{IMAGE_PREFIX}{path}") } });
        let content = json!([{ "type": "text", "text": "看看" }, url(&bad.to_string_lossy()), url("/没有的.png")]);
        let body = inline_images(
            json!({ "messages": [{ "role": "user", "content": content }, { "role": "user", "content": "好" }] }),
            true,
            crate::pictures::Room::of("x"),
        );
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert!(parts.len() == 3 && parts.iter().all(|part| part["type"] == "text"), "{parts:?}");
        assert!(parts[1]["text"].as_str().unwrap().contains("没给你看到") && parts[2]["text"].as_str().unwrap().contains("已经不在了"));
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn tool_rounds_only_takes_one_to_ten() {
        // Friday 助手设置「每次最多调用工具几轮」（1–10）；别的值、没给都当没设（照 EDITH 自己的上限）
        assert_eq!(Prefs::from_params(&json!({ "toolRounds": 4 })).tool_rounds, Some(4));
        assert_eq!(Prefs::from_params(&json!({ "toolRounds": 1 })).tool_rounds, Some(1));
        assert_eq!(Prefs::from_params(&json!({ "toolRounds": 10 })).tool_rounds, Some(10));
        for odd in [json!(0), json!(11), json!(-3), json!("4"), json!(2.5)] {
            assert_eq!(Prefs::from_params(&json!({ "toolRounds": odd })).tool_rounds, None, "{odd}");
        }
        assert_eq!(Prefs::from_params(&json!({})).tool_rounds, None);
    }
}
