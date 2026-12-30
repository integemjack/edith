//! 额度用完时换一个能用的接着做（同 Friday 的 switchForQuota）：在用户配好的模型里找同一档的（没有找相邻的档），
//! 歇着的、不支持工具的、没有密钥的、设置里不让自动换的不算；包月的先、按量的后。换不了、设置成等的就等它恢复（brain::out_of_quota）。
//! 原来那个恢复了，下一轮自己用回它。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use friday_core::engines::EngineConfig;
use friday_core::quota::{self, WaitKind};
use friday_core::{chooser, model_traits};

use crate::home::{self, Model};
use crate::{brain, desk, usage, vision};

/// 现在能换上的那个
pub fn find(current: &Model) -> Option<Model> {
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    if !desk::switches(&config) {
        return None;
    }
    let (list, off, now) = (desk::listed(&config), desk::kept_out(&config), Utc::now());
    let tier = |engine: &EngineConfig| engine.tier.clone().unwrap_or_else(|| model_traits::infer_tier(&engine.model).to_string());
    let usable = |engine: &EngineConfig| {
        engine.id != current.id
            && engine.supports_tools
            && !off.contains(&engine.id)
            && !broken(&engine.id)
            && !brain::AGENT_POWERS.contains(&engine.base_url.as_str())
            && usage::resting(&engine.base_url, engine.api_key_secret.trim(), now).is_none()
            && ready(engine)
    };
    let pool: Vec<chooser::Candidate> = list.iter().map(|engine| crate::staff::candidate(engine, usable(engine))).collect();
    let wanted = list.iter().find(|engine| engine.id == current.id).map_or_else(|| model_traits::infer_tier(&current.model).into(), tier);
    let found = chooser::pick(&pool, &wanted, None, vision::sees(current))?;
    let first = current.stands_for.clone().unwrap_or_else(|| current.id.clone());
    Model::load_engine(Some(&pool[found].id)).ok().map(|other| Model { stands_for: Some(first), ..other })
}

/// 顶上去又用不了的（连不上、密钥不对）：十分钟里不再换到它
static BROKEN: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

pub fn broken(id: &str) -> bool {
    BROKEN.lock().unwrap().iter().any(|(other, at)| other == id && at.elapsed().as_secs() < 600)
}

/// 是替哪个顶上的
pub fn first(model: &Model) -> Option<Model> {
    let first = model.stands_for.as_deref()?;
    Model::load_engine(Some(first)).ok().filter(|other| other.id == first)
}

/// 顶上去的那个用不了：记着，回到原来那个（不是顶上去的回 None）
pub fn give_up(model: &Model) -> Option<Model> {
    let first = first(model)?;
    let mut all = BROKEN.lock().unwrap();
    all.retain(|(id, _)| *id != model.id);
    all.push((model.id.clone(), Instant::now()));
    Some(first)
}

/// 密钥齐不齐（顶层那个的密钥写在一起，不在密钥库里）
pub fn ready(engine: &EngineConfig) -> bool {
    engine.id == desk::TOP || keyed(engine.api_key_secret.trim())
}

/// 不要密钥的，或者密钥在这台
fn keyed(secret: &str) -> bool {
    secret.is_empty() || secret.eq_ignore_ascii_case("none") || home::secret(secret).is_some()
}

/// 一轮开头：选的那个额度还没恢复，就先用能换上的；第二个是告诉用户的那句
pub fn instead(model: Model) -> (Model, Option<String>) {
    let Some(rest) = usage::resting(&model.base_url, &model.secret_name, Utc::now()) else { return (model, None) };
    let Some(other) = find(&model) else { return (model, None) };
    let said = format!("{}，这一轮先用 {}", out(&model, rest.kind, rest.known, &other), name(&other, &model));
    (other, Some(said))
}

/// 现在选这个的话实际用哪个、到几点（没歇着、换不了的是 None）：模型表里给界面看
pub fn acting(engine: &EngineConfig) -> Option<(String, DateTime<Utc>)> {
    let rest = usage::resting(&engine.base_url, engine.api_key_secret.trim(), Utc::now())?;
    let model = Model::load_engine(Some(&engine.id)).ok().filter(|model| model.id == engine.id)?;
    Some((find(&model)?.id, rest.until))
}

/// 做到一半换了：告诉用户的那句
pub fn switched(from: &Model, kind: WaitKind, until: Option<DateTime<Utc>>, to: &Model) -> String {
    format!("{}，换成 {} 接着做", out(from, kind, until, to), name(to, from))
}

/// 「glm-5 额度用完（约 14:07 恢复）」
fn out(from: &Model, kind: WaitKind, until: Option<DateTime<Utc>>, to: &Model) -> String {
    let why = if kind == WaitKind::Balance { "余额不足" } else { "额度用完" };
    let when = until
        .filter(|until| kind == WaitKind::Usage && *until > Utc::now())
        .map(|until| format!("（约 {} 恢复）", quota::clock_text(until, Utc::now())));
    format!("{} {why}{}", name(from, to), when.unwrap_or_default())
}

/// 两家的模型同名时写起的名字
fn name<'a>(model: &'a Model, other: &Model) -> &'a str {
    if model.model == other.model { &model.title } else { &model.model }
}

// MARK: - 在等的

/// 在等额度、等网的：主智能体、子智能体各一条
static WAITING: Mutex<Vec<Arc<One>>> = Mutex::new(Vec::new());

struct One {
    session: String,
    /// 等着的是哪个子智能体
    agent: Option<String>,
    /// 用户叫它现在再试
    nudged: AtomicBool,
    /// 叫它换成这个接着做（用哪个不记在会话上的：助手）
    engine: Mutex<Option<String>>,
}

/// 在等额度（丢掉就是不等了）
pub struct Waiting(Arc<One>);

pub fn wait(session: &str, agent: Option<&str>) -> Waiting {
    let one = Arc::new(One {
        session: session.to_string(),
        agent: agent.map(str::to_string),
        nudged: AtomicBool::new(false),
        engine: Mutex::new(None),
    });
    WAITING.lock().unwrap().push(one.clone());
    Waiting(one)
}

impl Waiting {
    /// 用户叫现在再试
    pub fn nudged(&self) -> bool {
        self.0.nudged.load(Ordering::Relaxed)
    }

    /// 叫它换成的那个（就是正在等的这个不算）
    pub fn wanted(&self, model: &Model) -> Option<Model> {
        let engine = self.0.engine.lock().unwrap().take()?;
        Model::load_engine(Some(&engine)).ok().filter(|other| other.id != model.id)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.lock().unwrap().retain(|one| !Arc::ptr_eq(one, &self.0));
        // 界面上不再写着在等
        if let Some(agent) = &self.0.agent {
            crate::team::queued(agent, false);
        }
    }
}

/// `sessions.retry`：这段会话里在等额度的马上再试，给了 agent 的只叫那一个，给了 engine 的换成它接着做；没有在等的回 false
pub fn nudge(session: &str, agent: Option<&str>, engine: Option<&str>) -> bool {
    let all = WAITING.lock().unwrap();
    let ours = all.iter().filter(|one| one.session == session && (agent.is_none() || one.agent.as_deref() == agent));
    let call = |one: &Arc<One>| match engine {
        Some(engine) => *one.engine.lock().unwrap() = Some(engine.to_string()),
        None => one.nudged.store(true, Ordering::Relaxed),
    };
    ours.map(call).count() > 0
}
