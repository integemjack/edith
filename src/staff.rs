//! 派出去的子智能体用哪个模型、想多深（同 Friday）。
//!
//! 用哪个模型是设置里定的（config.json 的 `subAgentEngineID`，和 Friday 设置里的「子智能体用的模型」是同一样）：没写 = 和对话一样，
//! `auto` = 按活挑（查看用快的、动手用均衡的、难题用强的；主智能体也能点名），其余 = 固定那个（没有了、关掉了当成和对话一样）。
//! 想多深按活定（查看低、动手中、难题高）或者主智能体点的，不超过这段对话选的档。挑法在 friday_core::chooser。

use chrono::Utc;
use friday_core::chooser::{self, Candidate};
use friday_core::engines::EngineConfig;
use friday_core::{agents, model_traits};
use serde_json::Value;

use crate::brain::{self, Prefs};
use crate::home::{self, Model};
use crate::{desk, standin, usage};

pub const AUTO: &str = "auto";

fn config() -> Value {
    home::read_json(&home::dir().join("config.json")).unwrap_or_default()
}

/// 设置里定的：空的是和对话一样
pub fn mode(config: &Value) -> &str {
    config["subAgentEngineID"].as_str().unwrap_or("").trim()
}

/// 按活挑：派活的工具才有 engine 这一项、才列有哪些模型
pub fn chooses() -> bool {
    mode(&config()) == AUTO
}

fn tier(engine: &EngineConfig) -> String {
    engine.tier.clone().unwrap_or_else(|| model_traits::infer_tier(&engine.model).to_string())
}

/// 交给 chooser 挑的样子
pub fn candidate(engine: &EngineConfig, usable: bool) -> Candidate {
    Candidate {
        id: engine.id.clone(),
        title: engine.title.clone(),
        model: engine.model.clone(),
        tier: tier(engine),
        billing: engine
            .billing
            .clone()
            .unwrap_or_else(|| model_traits::infer_billing(&engine.base_url, &engine.title, &engine.model).to_string()),
        is_chat: model_traits::is_chat_model(&engine.model),
        vision: engine.supports_vision,
        usable,
        disabled: false,
        power: engine.base_url.starts_with("power://"),
    }
}

/// 能派给子智能体的：会用工具的，Claude Code 不算（它用自己的智能体干活）
fn able(config: &Value) -> Vec<EngineConfig> {
    let mut list = desk::listed(config);
    list.retain(|engine| engine.supports_tools && !brain::AGENT_POWERS.contains(&engine.base_url.as_str()));
    list
}

/// 不让自动换上、自动挑的（设置里关了的）不算；这段对话正用着的总是可以
fn allowed(config: &Value, current: Option<&str>) -> Vec<EngineConfig> {
    let off = desk::kept_out(config);
    able(config).into_iter().filter(|engine| current == Some(engine.id.as_str()) || !off.contains(&engine.id)).collect()
}

/// 派活工具说明里的「可用的大脑」：按档分组（同 Friday 的 ModelChooser.poolDescription）；不是按活挑时为空
pub fn pool() -> String {
    let config = config();
    if mode(&config) != AUTO {
        return String::new();
    }
    let all: Vec<Candidate> = allowed(&config, None).iter().map(|engine| candidate(engine, true)).filter(|one| one.is_chat).collect();
    let lines: Vec<String> = [("strong", "强"), ("balanced", "均衡"), ("fast", "快")]
        .iter()
        .filter_map(|(tier, title)| {
            let items: Vec<String> = all
                .iter()
                .filter(|one| one.tier == *tier)
                .map(|one| {
                    let billing = match one.billing.as_str() {
                        "plan" => "套餐内",
                        "free" => "免费",
                        _ => "按量",
                    };
                    let title = if one.title.is_empty() || one.title == one.model { String::new() } else { format!("{} · ", one.title) };
                    format!("{}（{title}{}，{billing}{}）", one.id, one.model, if one.vision { "，能看图" } else { "" })
                })
                .collect();
            (!items.is_empty()).then(|| format!("- {title}：{}", items.join("、")))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("\n\n{}", crate::team::text("tool-part.engine-pool", &[("lines", lines.join("\n"))]))
}

/// 现成的子智能体文件头里写的 model（haiku / sonnet / opus，或 look / change / hard）当成说了是什么活
fn work_for(model: &str) -> Option<&'static str> {
    let name = model.to_lowercase();
    agents::parse_work(&name).or_else(|| {
        [("haiku", "look"), ("sonnet", "change"), ("opus", "hard")].iter().find(|(part, _)| name.contains(part)).map(|(_, work)| *work)
    })
}

/// 照派活时写的（spec 的 engine / work / thinking、现成子智能体头里的 model）定这个子智能体用哪个模型、想多深。
/// chat 是这段对话选着的；点名的不能用时是给主智能体看的说明
pub fn assign(chat: &Prefs, spec: &Value, header: &str) -> Result<Prefs, String> {
    let config = config();
    let field = |key: &str| spec[key].as_str().map(str::trim).filter(|value| !value.is_empty());
    let work = field("work").and_then(agents::parse_work).or_else(|| work_for(header));
    let mut prefs = chat.clone();
    let mode = mode(&config);
    if !mode.is_empty() {
        let current = Model::load_engine(chat.engine.as_deref()).ok().map(|model| model.id);
        let now = Utc::now();
        let shape = |list: Vec<EngineConfig>| -> Vec<Candidate> {
            list.iter()
                .map(|engine| {
                    let resting = usage::resting(&engine.base_url, engine.api_key_secret.trim(), now).is_some();
                    candidate(engine, !resting && !standin::broken(&engine.id) && standin::ready(engine))
                })
                .collect()
        };
        let (engines, allowed) = (shape(able(&config)), shape(allowed(&config, current.as_deref())));
        // 对话用的是 Claude Code 这种不在里面的：没有「和对话一样」可退，照原来的
        if !allowed.is_empty() {
            let found = chooser::choose_engine(mode, &engines, &allowed, current.as_deref(), field("engine"), work, true);
            if let Some(failure) = found["failure"].as_str() {
                return Err(failure.to_string());
            }
            prefs.engine = found["engine"].as_str().map(str::to_string).or(prefs.engine);
        }
    }
    // 没选过档的照模型自己的，不替它定
    if let Some(most) = prefs.thinking.as_deref() {
        let engine = Model::load_engine(prefs.engine.as_deref()).ok().map(|model| model.id);
        let levels: Vec<String> = desk::listed(&config)
            .iter()
            .find(|one| Some(&one.id) == engine.as_ref())
            .map(|engine| desk::levels(engine).into_iter().map(str::to_string).collect())
            .unwrap_or_default();
        prefs.thinking = Some(chooser::thinking(field("thinking").and_then(agents::parse_thinking), work, most, &levels));
    }
    Ok(prefs)
}

/// 设置里改：空的是和对话一样；没有的模型不认
pub fn set(id: &str) -> Result<(), String> {
    let id = id.trim();
    desk::configure(|config| {
        if !id.is_empty() && id != AUTO && !able(config).iter().any(|engine| engine.id == id) {
            return Err("没有这个模型，或者它派不了活".into());
        }
        match id.is_empty() {
            true => drop(config.as_object_mut().map(|all| all.remove("subAgentEngineID"))),
            false => config["subAgentEngineID"] = serde_json::json!(id),
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn work_picks_the_model_and_how_hard_it_thinks() {
        let _home = home::own_home();
        brain::setup_prompts();
        let dir = std::env::temp_dir().join(format!("edith-staff-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("EDITH_HOME", &dir) };
        let engine = |id: &str, model: &str, more: Value| {
            let mut one = json!({ "id": id, "title": id, "baseURL": format!("https://{id}.example/v1"), "model": model, "apiKeySecret": "none", "thinking": "effort" });
            one.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap());
            one
        };
        let write = |mode: &str, off: &[&str]| {
            let engines = [
                engine("big", "glm-5.4", json!({ "tier": "strong" })),
                engine("mid", "qwen4-plus", json!({ "tier": "balanced" })),
                engine("small", "glm-4.7-flash", json!({ "tier": "fast", "thinking": "toggle" })),
                engine("code", "opus", json!({ "baseURL": "power://claudecode" })),
            ];
            let mut config = json!({ "defaultEngine": "big", "engines": engines, "disallowedSubAgentEngines": off });
            if !mode.is_empty() {
                config["subAgentEngineID"] = json!(mode);
            }
            home::write_json(&dir.join("config.json"), &config).unwrap();
        };
        let chat = Prefs { engine: Some("big".into()), thinking: Some("high".into()), ..Prefs::default() };
        let given = |spec: Value, header: &str| {
            assign(&chat, &spec, header).map(|prefs| (prefs.engine.unwrap_or_default(), prefs.thinking.unwrap_or_default()))
        };
        let is = |engine: &str, thinking: &str| Ok((engine.to_string(), thinking.to_string()));
        // 和对话一样：只定想多深，没说什么活的按中；不超过对话选的
        write("", &[]);
        assert_eq!(given(json!({ "work": "look" }), ""), is("big", "low"));
        assert_eq!(given(json!({}), ""), is("big", "medium"));
        assert_eq!(given(json!({}), "opus"), is("big", "high"));
        assert_eq!(given(json!({ "work": "look", "thinking": "high" }), ""), is("big", "high"));
        assert_eq!(given(json!({ "engine": "small" }), ""), is("big", "medium"), "不是按活挑的，点名不算");
        let less = Prefs { thinking: Some("low".into()), ..chat.clone() };
        assert_eq!(assign(&less, &json!({ "work": "hard" }), "").unwrap().thinking.as_deref(), Some("low"));
        let unset = Prefs::default();
        assert_eq!(assign(&unset, &json!({ "work": "hard" }), "").unwrap(), unset, "没选过档的照模型自己的");
        assert_eq!(pool(), "");
        // 固定的：只有开、关的模型，低的算关
        write("small", &[]);
        assert_eq!(given(json!({ "work": "look" }), ""), is("small", "off"));
        assert_eq!(given(json!({ "work": "hard" }), ""), is("small", "medium"));
        write("gone", &[]);
        assert_eq!(given(json!({ "work": "look" }), ""), is("big", "low"), "没有了的当成和对话一样");
        // 按活挑；主智能体点名的先算；关了自动换的不用，也点不了
        write(AUTO, &[]);
        assert_eq!(given(json!({ "work": "look" }), ""), is("small", "off"));
        assert_eq!(given(json!({ "work": "change" }), ""), is("mid", "medium"));
        assert_eq!(given(json!({}), "haiku"), is("small", "off"));
        assert_eq!(given(json!({}), ""), is("big", "medium"));
        assert_eq!(given(json!({ "work": "look", "engine": "mid" }), ""), is("mid", "low"));
        assert!(given(json!({ "engine": "code" }), "").unwrap_err().contains("没有 id 为 code"));
        let said = pool();
        assert!(
            ["强：big（big · glm-5.4", "快：small（small · glm-4.7-flash"].iter().all(|part| said.contains(part)) && !said.contains("code"),
            "{said}"
        );
        write(AUTO, &["small"]);
        assert_eq!(given(json!({ "work": "look" }), ""), is("big", "low"), "快的不让用：先用对话的，不找相邻的档");
        assert!(given(json!({ "engine": "small" }), "").unwrap_err().contains("不允许"));
        assert!(!pool().contains("small"));
        // 设置里改
        assert!(set("没有的").is_err() && set("code").is_err());
        set("mid").unwrap();
        assert_eq!(mode(&config()), "mid");
        set("").unwrap();
        assert!(config().get("subAgentEngineID").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
