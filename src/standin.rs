//! 额度用完时换一个能用的接着做（同 Friday 的 switchForQuota）：在用户配好的模型里找同一档的（没有找相邻的档），
//! 歇着的、不支持工具的、没有密钥的、设置里不让自动换的不算；包月的先、按量的后。换不了、设置成等的就等它恢复（brain::out_of_quota）。
//! 原来那个恢复了，下一轮自己用回它。

use std::collections::HashMap;
use std::sync::Mutex;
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
            && (engine.id == desk::TOP || keyed(engine.api_key_secret.trim()))
    };
    let pool: Vec<chooser::Candidate> = list
        .iter()
        .map(|engine| chooser::Candidate {
            id: engine.id.clone(),
            tier: tier(engine),
            billing: engine
                .billing
                .clone()
                .unwrap_or_else(|| model_traits::infer_billing(&engine.base_url, &engine.title, &engine.model).to_string()),
            is_chat: model_traits::is_chat_model(&engine.model),
            vision: engine.supports_vision,
            usable: usable(engine),
            ..Default::default()
        })
        .collect();
    let wanted = list.iter().find(|engine| engine.id == current.id).map_or_else(|| model_traits::infer_tier(&current.model).into(), tier);
    let found = chooser::pick(&pool, &wanted, None, vision::sees(current))?;
    let first = current.stands_for.clone().unwrap_or_else(|| current.id.clone());
    Model::load_engine(Some(&pool[found].id)).ok().map(|other| Model { stands_for: Some(first), ..other })
}

/// 顶上去又用不了的（连不上、密钥不对）：十分钟里不再换到它
static BROKEN: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn broken(id: &str) -> bool {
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

/// 会话 → 在等额度的有几个（主智能体、子智能体）、用户叫了几次「现在再试」
static WAITING: Mutex<Option<HashMap<String, (usize, u64)>>> = Mutex::new(None);

/// 在等额度（丢掉就是不等了）
pub struct Waiting {
    session: String,
    nudges: u64,
}

pub fn wait(session: &str) -> Waiting {
    let mut all = WAITING.lock().unwrap();
    let entry = all.get_or_insert_default().entry(session.to_string()).or_default();
    entry.0 += 1;
    Waiting { session: session.to_string(), nudges: entry.1 }
}

impl Waiting {
    /// 用户叫现在再试
    pub fn nudged(&self) -> bool {
        WAITING.lock().unwrap().as_ref().and_then(|all| all.get(&self.session)).is_some_and(|entry| entry.1 != self.nudges)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut all = WAITING.lock().unwrap();
        let all = all.get_or_insert_default();
        if let Some(entry) = all.get_mut(&self.session) {
            entry.0 -= 1;
            if entry.0 == 0 {
                all.remove(&self.session);
            }
        }
    }
}

/// `sessions.retry`：这段会话里在等额度的马上再试；没有在等的回 false
pub fn nudge(session: &str) -> bool {
    WAITING.lock().unwrap().as_mut().and_then(|all| all.get_mut(session)).map(|entry| entry.1 += 1).is_some()
}
