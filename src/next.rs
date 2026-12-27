//! 还能接着做的下一块（offer_next）：一轮做完、后面还有一块时，智能体说一声是哪一块，界面出一张卡片，用户点一下就开始；
//! 打开了「自动继续」（config.json 的 autoContinue）的不等点，交付完自己开下一轮。
//! 跟这段会话做的事无关的（apart）：卡片是「新建会话」，用户挑好模型才开，不自动。
//! 只有交话来的界面说自己会显示（initialize 回 offers: true）时才给这个工具。说了什么就记在这次调用的参数里，跟着会话存档。

use std::path::Path;
use std::sync::atomic::AtomicBool;

use serde_json::{Map, Value, json};

use crate::brain::{Context, Event, Prefs, Turn};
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
    if finished(text) {
        return done(false, "没有出卡片：text 写的是已经做完的。要写接下来要做的那一块；没有就不用这个工具，直接写交付。");
    }
    crate::mind::offer(&context.session, text, arguments.get("apart") == Some(&json!(true)));
    done(true, "记下了，交付之后给用户看。现在写这一轮的交付；要不要接着做不用再问一遍。")
}

/// 写的是这一轮做完了什么，不是接下来做什么
fn finished(text: &str) -> bool {
    const DONE: [&str; 8] = ["已完成", "已经完成", "已实现", "已修复", "已添加", "已更新", "全部通过", "都通过了"];
    const TODO: [&str; 8] = ["接下来", "接着", "下一步", "再", "还", "继续", "补", "然后"];
    // 「已完成的订单」说的是别的东西
    let text = text.replace("完成的", "");
    DONE.iter().any(|word| text.contains(word)) && !TODO.iter().any(|word| text.contains(word))
}

/// 交付末尾像是还有能接着做的（「后续可以…」「要的话说一声」），却没有出卡片。只看最后几句，宁可多问一次；
/// 「还有什么需要请告诉我」这种客套话不算（用真模型的回答试出来的）
pub fn hinted(answer: &str) -> bool {
    const LATER: [&str; 26] = [
        "后续",
        "下一步",
        "下一块",
        "下一个",
        "接下来",
        "接着做",
        "继续做",
        "可以继续",
        "剩下",
        "剩余",
        "尚未",
        "暂未",
        "暂时未",
        "未动",
        "没动",
        "还没做",
        "说一声",
        "要不要",
        "要是想",
        "我可以",
        "next step",
        "next i",
        "remaining",
        "let me know",
        "want me to",
        "would you like",
    ];
    let tail: String = answer.chars().skip(answer.chars().count().saturating_sub(240)).collect::<String>().to_lowercase();
    LATER.iter().any(|word| tail.contains(word))
}

/// 做完的这一轮话里说了还能接着做、却没出卡片的：单独问一句是哪一块，不用重写交付。返回该记下的（参数同 offer_next）
pub fn ask(turn: &Turn, cwd: &Path, cancel: &AtomicBool, context: &Context, on: &mut dyn FnMut(Event)) -> Option<Value> {
    if !available(context) || !hinted(&turn.answer) {
        return None;
    }
    let given = crate::brain::aside(turn, &text("edith.next.ask"), NAME, cwd, cancel, context, on)?;
    run(&given, context).ok.then_some(Value::Object(given))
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_card_is_not_a_report() {
        assert!(super::finished("已实现注册功能，测试全部通过"));
        for todo in ["做登录：邮箱加密码，登录后回到首页", "注册已完成，接着做登录", "给已完成的订单加导出按钮"]
        {
            assert!(!super::finished(todo), "{todo}");
        }
    }

    #[test]
    fn sees_what_is_left_for_later() {
        for yes in [
            "第二步做完了。\n\n下一步按计划是运费（不满 59 收 8 块），需要的时候说一声。",
            "注册做好了。接下来需要实现登录还是忘记密码？",
            "全改完了。顺带说两个这次没动的：库名拼错了，要不要一起改你定。",
            "Sign-up is done. Next I can build the login page, let me know.",
            "测试全部通过。\n\n后续可继续实现登录和忘记密码。",
            "另外备份脚本里的库名是 shopp。你要是想改成 shop，我可以顺手改一下。",
        ] {
            assert!(super::hinted(yes), "{yes}");
        }
        let long = format!("接下来要不要做登录？{}都做完了，测试全过。", "这一段很长。".repeat(60));
        for no in [
            "改好了，测试都过。",
            "好。",
            "改好了，可以直接跑 npm start 看看。",
            "都换成 pnpm 了。如果还有其它文件需要更新，请告诉我。",
            "还有什么需要调整吗？",
            long.as_str(),
        ] {
            assert!(!super::hinted(no), "{no}");
        }
    }
}
