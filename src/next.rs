//! 还能接着做的下一块（offer_next）：一轮做完、后面还有一块时，智能体说一声是哪一块，界面出一张卡片，用户点一下就开始；
//! 打开了「自动继续」（config.json 的 autoContinue）的不等点，交付完自己开下一轮。
//! 跟这段会话做的事无关的（apart）：卡片是「新建会话」，用户挑好模型才开，不自动。
//! 只有交话来的界面说自己会显示（initialize 回 offers: true）时才给这个工具。说了什么就记在这次调用的参数里，跟着会话存档。

use serde_json::{Map, Value, json};

use crate::brain::{Context, Prefs};
use crate::tools::Outcome;

pub const NAME: &str = "offer_next";
/// 自己开的那一轮，话的来源
pub const KIND: &str = "next";

/// 用户没再说话，最多自己接着做几轮；到了就停下，等用户点卡片
pub const ROUNDS: u32 = 5;

/// 给不给：主智能体、用户自己的界面会显示、不在计划模式（那时候交的就是计划，等用户点头）
pub fn available(context: &Context) -> bool {
    context.offers && context.me.is_none() && context.tools == crate::permissions::Tools::All && !context.prefs.plan()
}

fn text(key: &str) -> String {
    friday_core::prompts::text(key, &Default::default(), None)
}

pub fn spec() -> Value {
    json!({ "type": "function", "function": {
        "name": NAME,
        "description": text("edith.tool.offer_next"),
        "parameters": {
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": text("edith.tool.offer_next.text") },
                "apart": { "type": "boolean", "description": text("edith.tool.offer_next.apart") },
            },
            "required": ["text"],
        },
    }})
}

pub fn run(arguments: &Map<String, Value>, context: &Context) -> Outcome {
    let done = |ok: bool, text: &str| Outcome { ok, text: text.into() };
    let text = arguments.get("text").and_then(Value::as_str).unwrap_or("").trim();
    if !available(context) {
        return done(false, "这里用不了：没有界面能显示。还能接着做什么，写在交付里。");
    }
    if text.is_empty() {
        return done(false, "text 是空的：写清接着做哪一块。没有就不用这个工具。");
    }
    crate::mind::offer(&context.session, text, arguments.get("apart") == Some(&json!(true)));
    done(true, "记下了，交付之后给用户看。现在写这一轮的交付；要不要接着做不用再问一遍。")
}

/// 交给自己的那句
pub fn words(text: &str) -> String {
    friday_core::prompts::text("edith.next", &[("text".to_string(), text.to_string())].into_iter().collect(), None)
}

fn on(config: &Value) -> bool {
    config["autoContinue"] == true
}

/// 「自动继续」开着没有；给了就先改
pub fn auto(change: Option<bool>) -> Result<bool, String> {
    if let Some(change) = change {
        crate::desk::configure(|config| {
            config["autoContinue"] = json!(change);
            Ok(())
        })?;
    }
    Ok(on(&crate::home::read_json(&crate::home::dir().join("config.json")).unwrap_or_default()))
}

/// 这一轮做完了，要不要自己接着做：开着、没到几轮的上限、没改成计划模式
pub fn goes_on(rounds: u32, prefs: &Prefs) -> bool {
    rounds < ROUNDS && !prefs.plan() && auto(None).unwrap_or(false)
}
