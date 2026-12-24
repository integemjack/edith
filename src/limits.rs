//! 模型一次装得下多长（上下文上限）。来路按可信程度：超长时报错里写的（内核记着）、用户在模型那张表里填的（config.json 的
//! `contextTokens`）、服务商在模型列表（GET /models）里报的——这里每个接口后台问一次。都没有时按 100 万显示，不提前压。
//! 问到的列表顺便看套餐里有没有出新模型（desk::adopt_new）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use friday_core::context;
use serde_json::Value;

use crate::home::Model;

/// 各家写上下文长度的键（同 Friday 的 ModelListFetcher）
const KEYS: [&str; 9] = [
    "context_length",
    "context_window",
    "max_context_length",
    "max_model_len",
    "max_input_tokens",
    "input_token_limit",
    "inputTokenLimit",
    "contextLength",
    "max_context_tokens",
];
/// 填得再小也得放得下系统提示和工具
const LEAST: i64 = 8_000;
const MOST: i64 = 100_000_000;

/// 接口地址 → 上回什么时候问的、问到了没有
static ASKED: Mutex<Option<HashMap<String, (Instant, bool)>>> = Mutex::new(None);
/// 隔多久再问（分钟）：在用的、打开了模型菜单时、上回没问到
const USED: u64 = 6 * 60;
const LOOKED: u64 = 30;
const FAILED: u64 = 10;

/// 模型列表里的一项写的长度：先看它自己的键，再看下一层（OpenRouter 的 top_provider 等）
fn length(item: &Value) -> Option<i64> {
    let number =
        |value: &Value| value.as_i64().or_else(|| value.as_f64().map(|n| n as i64)).or_else(|| value.as_str()?.trim().parse().ok());
    let direct = |item: &Value| KEYS.iter().filter_map(|key| number(&item[key])).find(|n| *n > 0);
    direct(item).or_else(|| item.as_object()?.values().filter(|value| value.is_object()).find_map(direct))
}

/// 模型列表里报的都记下
pub fn remember(url: &str, items: &[Value]) {
    let listed = items.iter().filter_map(|item| Some((item["id"].as_str()?.to_string(), length(item)?)));
    context::remember_provider(url, &listed.collect::<Vec<_>>());
}

/// 要用这个模型了：没问过它家就在后台问一次，不等它
pub fn ask(model: &Model) {
    ask_if_older(model, USED);
}

/// 打开了模型菜单：套餐类的各家看看有没有出新的
pub fn look() {
    let config = crate::home::read_json(&crate::home::dir().join("config.json")).unwrap_or_default();
    for engine in crate::desk::listed(&config).iter().filter(|engine| crate::desk::is_plan(engine)) {
        if let Ok(model) = Model::load_engine(Some(&engine.id)) {
            ask_if_older(&model, LOOKED);
        }
    }
}

fn ask_if_older(model: &Model, minutes: u64) {
    let url = model.base_url.trim_end_matches('/').to_string();
    if !url.starts_with("http") || crate::brain::is_agent_power(model) {
        return;
    }
    let mut asked = ASKED.lock().unwrap();
    let asked = asked.get_or_insert_default();
    if asked.get(&url).is_some_and(|(at, ok)| at.elapsed() < Duration::from_secs(60 * if *ok { minutes } else { FAILED })) {
        return;
    }
    asked.insert(url.clone(), (Instant::now(), false));
    let key = model.api_key.clone();
    std::thread::spawn(move || {
        if let Ok(items) = crate::desk::list_models(&url, &key) {
            remember(&url, &items);
            ASKED.lock().unwrap().get_or_insert_default().insert(url.clone(), (Instant::now(), true));
            let names: Vec<String> = items.iter().filter_map(|item| item["id"].as_str().map(str::to_string)).collect();
            if crate::desk::adopt_new(&url, &names).is_ok_and(|added| added > 0) {
                crate::mind::emit("", "", crate::capabilities::CHANGED, serde_json::json!({ "what": "models", "by": "" }));
            }
        }
    });
}

/// 没填时按多少算：学来的、服务商报的；不知道是 None
pub fn known(url: &str, model: &str) -> Option<i64> {
    let url = url.trim_end_matches('/');
    context::known_limit(&format!("{}|{model}", crate::home::engine_id(url, model))).or_else(|| context::provider_limit(url, model))
}

/// 填的「256K」「1M」「20 万」「131072」→ 多少；空着是 0（不填）
pub fn typed(value: &Value) -> Result<i64, String> {
    let text = value.as_str().map_or_else(|| value.to_string(), str::to_string).to_lowercase().replace([',', '，', ' ', '_'], "");
    let text = text.trim_end_matches("tokens").trim_end_matches("token");
    if text.is_empty() || text == "0" {
        return Ok(0);
    }
    let (number, times) = [("k", 1e3), ("m", 1e6), ("万", 1e4)]
        .iter()
        .find_map(|(unit, times)| Some((text.strip_suffix(unit)?, *times)))
        .unwrap_or((text, 1.0));
    let tokens = number.parse::<f64>().map_err(|_| "上下文写成 256K、1M 这样，或者直接写数字")? * times;
    match tokens.round() as i64 {
        n if n < LEAST => Err("上下文太小了：系统提示和工具就要好几千，至少写 8K".into()),
        n if n > MOST => Err("上下文太大了，多写了几个零？".into()),
        n => Ok(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_what_services_report() {
        let of = |item: Value| length(&item);
        assert_eq!(of(json!({ "id": "a", "context_length": 131_072 })), Some(131_072));
        assert_eq!(of(json!({ "id": "a", "context_length": null, "max_model_len": "32768" })), Some(32_768));
        assert_eq!(of(json!({ "id": "a", "top_provider": { "context_length": 200_000.0 } })), Some(200_000));
        assert_eq!((of(json!({ "id": "a", "context_window": 0 })), of(json!({ "id": "a", "max_model_len": true }))), (None, None));
    }

    #[test]
    fn reads_what_people_type() {
        let of = |text: &str| typed(&json!(text));
        assert_eq!(
            [of("256K"), of(" 1m "), of("20 万"), of("131,072"), of("1.5M"), of("")].map(Result::unwrap),
            [256_000, 1_000_000, 200_000, 131_072, 1_500_000, 0]
        );
        assert_eq!(typed(&json!(64_000)), Ok(64_000));
        assert!(["很长", "4K", "-1", "NaN", "9999999M"].iter().all(|text| of(text).is_err()));
    }
}
