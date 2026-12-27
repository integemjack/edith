//! 问用户（ask_user，同 Friday 的 AskUser：qt/docs/ASK.md）：拿不准又查不清时给几个选项，用户点一下就答，答案就是工具结果。
//! 只有交话来的界面说自己能答题（initialize 回 asks: true）时才给这个工具——别的界面看不到题，给了会一直干等。
//! 子智能体没有：它在后台，要用户定的写进结果，由主智能体问。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::brain::Context;
use crate::tools::Outcome;

pub const NAME: &str = "ask_user";

/// 一次最多几题、每题几个选项
const MAX_QUESTIONS: usize = 3;
const OPTIONS: std::ops::RangeInclusive<usize> = 2..=4;

/// 正在问着的（会话、哪次调用）→ 别处替用户答的（questions.answer：在助手页、聊天工具里答的）
static ANSWERED: LazyLock<Mutex<HashMap<Key, Option<Value>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
type Key = (String, String);

fn key(request: &Value) -> Key {
    (word(&request["session"]), word(&request["call"]))
}

/// 别处替用户答一次正在问的：答上了回 true；没在问（答过了、停了）回 false
pub fn answer(request: &Value) -> bool {
    match ANSWERED.lock().unwrap().get_mut(&key(request)) {
        Some(slot @ None) => {
            *slot = Some(json!({ "answers": request["answers"], "reply": request["reply"] }));
            true
        }
        _ => false,
    }
}

/// 见 [`crate::approval::expect`]
pub fn expect(session: &str, call: &str, on: bool) {
    let mut answered = ANSWERED.lock().unwrap();
    let key = (session.to_string(), call.to_string());
    if on {
        answered.entry(key).or_insert(None);
    } else {
        answered.remove(&key);
    }
}

/// 别处答了没有（拿走）
pub fn take_answer(request: &Value) -> Option<Value> {
    ANSWERED.lock().unwrap().get_mut(&key(request)).and_then(Option::take)
}

/// 怎么答的，一句话（question 事件里给别处看的）
fn said(reply: &Value) -> String {
    let answers: Vec<String> = reply["answers"].as_array().into_iter().flatten().map(word).filter(|answer| !answer.is_empty()).collect();
    match word(&reply["reply"]) {
        reply if !reply.is_empty() => format!("回答：{reply}"),
        _ if answers.is_empty() => "跳过了".into(),
        _ => format!("已选：{}", answers.join("；")),
    }
}

pub fn spec() -> Value {
    let text = json!({ "type": "string", "description": "" });
    let option = json!({ "type": "object", "properties": { "label": text, "detail": text }, "required": ["label"] });
    let question = json!({
        "type": "object",
        "properties": {
            "question": text,
            "options": { "type": "array", "description": "", "items": option },
            "recommended": { "type": "integer", "description": "" },
            "multiple": { "type": "boolean", "description": "" },
        },
        "required": ["options", "question"],
    });
    let parameters = json!({
        "type": "object",
        "properties": { "questions": { "type": "array", "description": "", "items": question } },
        "required": ["questions"],
    });
    friday_core::tool_defs::make_spec(NAME, "", &parameters, &Default::default(), None)
}

#[derive(Debug, Clone, PartialEq)]
struct Question {
    text: String,
    /// （按钮上的字，一行说明）
    options: Vec<(String, String)>,
    multiple: bool,
    recommended: Option<usize>,
}

impl Question {
    fn to_json(&self) -> Value {
        json!({
            "question": self.text,
            "options": self.options.iter().map(|(label, detail)| json!({ "label": label, "detail": detail })).collect::<Vec<_>>(),
            "multiple": self.multiple,
            "recommended": self.recommended,
        })
    }

    /// 选的是不是选项（不是就是用户自己写的）
    fn offers(&self, answer: &str) -> bool {
        let known = |label: &str| self.options.iter().any(|option| option.0 == label);
        known(answer) || self.multiple && answer.split('、').all(known)
    }
}

fn word(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

fn first_word(object: &Value, keys: &[&str]) -> String {
    keys.iter().map(|key| word(&object[*key])).find(|text| !text.is_empty()).unwrap_or_default()
}

/// 宽松地读参数（模型写法不一）：也认只有一题的简写、文字选项、选项上的 recommended: true、名字后面写「（推荐）」。不合格的说明白
fn parse(arguments: &Map<String, Value>) -> Result<Vec<Question>, String> {
    let raw: Vec<Value> = match arguments.get("questions") {
        Some(Value::Array(items)) => items.clone(),
        _ if arguments.contains_key("question") => vec![Value::Object(arguments.clone())],
        _ => Vec::new(),
    };
    if raw.is_empty() {
        return Err("ask_user 需要 questions：至少一个问题，每题带 question 和 2–4 个 options。".into());
    }
    if raw.len() > MAX_QUESTIONS {
        return Err(format!("一次最多问 {MAX_QUESTIONS} 个问题，只留最要紧的，其余的自己定。"));
    }
    let mut questions = Vec::new();
    for (index, item) in raw.iter().enumerate() {
        let text = first_word(item, &["question", "text"]);
        if text.is_empty() {
            return Err(format!("第 {} 题没写 question。", index + 1));
        }
        let mut options = Vec::new();
        let mut recommended = None;
        for option in item["options"].as_array().into_iter().flatten() {
            let (label, detail) = if option.is_object() {
                (first_word(option, &["label", "text"]), first_word(option, &["detail", "description"]))
            } else {
                (word(option), String::new())
            };
            if label.is_empty() {
                continue;
            }
            let marked = option["recommended"] == true || label.ends_with("(Recommended)") || label.ends_with("（推荐）");
            if marked && recommended.is_none() {
                recommended = Some(options.len());
            }
            options.push((label, detail));
        }
        if !OPTIONS.contains(&options.len()) {
            return Err(format!(
                "「{text}」要给 {}–{} 个选项（用户点一下就能答，总能自己写别的）；只有一种做法就不用问，直接做。",
                OPTIONS.start(),
                OPTIONS.end()
            ));
        }
        // 说好从 1 起；写成 0 的当第一个
        let said = item["recommended"].as_f64().or_else(|| word(&item["recommended"]).parse().ok()).map(|number| number as i64);
        if let Some(said) = said.filter(|said| (0..=options.len() as i64).contains(said)) {
            recommended = Some((said - 1).max(0) as usize);
        }
        let multiple = ["multiple", "multiSelect"].iter().any(|key| item[*key] == true || item[*key] == "true");
        questions.push(Question { text, options, multiple, recommended });
    }
    Ok(questions)
}

/// 界面回的：answers 每题一条（选项名，多选用「、」连起来；自己写的原样；空 = 没选），reply 是没点选项直接回的一句。交给模型的说法
fn result(questions: &[Question], reply: &Value) -> String {
    let said = word(&reply["reply"]);
    if !said.is_empty() {
        let asked = questions.iter().map(|question| format!("「{}」", question.text)).collect::<Vec<_>>().join("、");
        return format!("用户没点选项，直接回了一句：「{said}」\n按这句话理解你问的{asked}，接着做；没说到的自己定。");
    }
    let answers: Vec<String> = (0..questions.len()).map(|index| word(&reply["answers"][index])).collect();
    if answers.iter().all(String::is_empty) {
        return "用户跳过了，没有选。按你推荐的做（没有推荐的就选最稳妥的），在回复里说一句你是怎么定的。".into();
    }
    let mut lines = vec!["用户的回答：".to_string()];
    for (index, (question, answer)) in questions.iter().zip(&answers).enumerate() {
        let line = match (answer.as_str(), question.recommended) {
            ("", Some(at)) => format!("没选，按你推荐的「{}」", question.options[at].0),
            ("", None) => "没选，你自己定".into(),
            (answer, _) if question.offers(answer) => answer.into(),
            (answer, _) => format!("（用户自己写的）{answer}"),
        };
        lines.push(format!("{}. {} → {line}", index + 1, question.text));
    }
    lines.push("照这个接着做，不用再确认。".into());
    lines.join("\n")
}

pub fn run(call: &str, arguments: &Map<String, Value>, context: &Context, cancel: &AtomicBool) -> Outcome {
    let done = |ok: bool, text: String| Outcome { ok, text };
    if context.me.is_some() {
        return done(false, "子智能体不能问用户：要用户定的写进结果里，由派你的那个问。".into());
    }
    if !context.asks {
        return done(false, "用户现在用的界面答不了题。按最合理的理解接着做，把假设写进回复。".into());
    }
    let questions = match parse(arguments) {
        Ok(questions) => questions,
        Err(problem) => return done(false, problem),
    };
    let request = json!({
        "session": context.session,
        "turn": context.turn,
        "call": call,
        "questions": questions.iter().map(Question::to_json).collect::<Vec<_>>(),
    });
    // 在问用户、问完了：告诉看状态的能力（助手把题推到聊天工具里，在哪答都行）
    let tell = |data: Value| crate::mind::emit(&context.session, &context.turn, "question", data);
    ANSWERED.lock().unwrap().entry(key(&request)).or_insert(None);
    tell(json!({ "call": call, "waiting": true, "questions": request["questions"] }));
    let held = context.hold(Value::Null);
    let (answer, text) = wait(&request, &questions, context, cancel);
    drop(held);
    ANSWERED.lock().unwrap().remove(&key(&request));
    tell(json!({ "call": call, "waiting": false, "answer": answer }));
    done(true, text)
}

/// 等到有人答（不限时，人走开多久回来都还能答）：怎么答的（一句话）、交给模型的
fn wait(request: &Value, questions: &[Question], context: &Context, cancel: &AtomicBool) -> (String, String) {
    while !cancel.load(Ordering::Relaxed) {
        // 没点选项，在别的界面里另外说了话：先看那句（它马上塞进这一轮）
        if crate::mind::spoke(&context.session) {
            return ("另外说了话".into(), "用户没答题，另外说了话（就在后面）。按那句理解，没说到的自己定。".into());
        }
        if let Some(reply) = take_answer(request).or_else(|| crate::capabilities::ask_question(request, cancel)) {
            return (said(&reply), result(questions, &reply));
        }
        // 答题的界面关了：等它再连上来
        std::thread::sleep(Duration::from_millis(300));
    }
    ("没等到回答".into(), "没等到用户回答。按你推荐的做，在回复里说一句你是怎么定的。".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(value: Value) -> Result<Vec<Question>, String> {
        parse(value.as_object().unwrap())
    }

    #[test]
    fn questions_are_read_loosely_and_checked() {
        let one =
            parsed(json!({ "question": "哪种", "options": ["甲", { "label": "乙", "description": "慢", "recommended": true }] })).unwrap();
        assert_eq!((one[0].options[1].clone(), one[0].recommended), (("乙".into(), "慢".into()), Some(1)));
        let numbered = |at: Value| {
            parsed(json!({ "questions": [{ "question": "哪种", "options": ["甲", "乙"], "recommended": at }] })).unwrap()[0].recommended
        };
        assert_eq!([numbered(json!(2)), numbered(json!(0)), numbered(json!("1")), numbered(json!(9))], [Some(1), Some(0), Some(0), None]);
        for bad in [
            json!({}),
            json!({ "questions": [{ "question": "哪种", "options": ["甲"] }] }),
            json!({ "questions": [{ "question": "哪种", "options": ["1", "2", "3", "4", "5"] }] }),
            json!({ "questions": [{ "options": ["甲", "乙"] }] }),
            json!({ "questions": [1, 2, 3, 4] }),
        ] {
            assert!(parsed(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn answers_are_told_to_the_model() {
        let questions = parsed(json!({ "questions": [
            { "question": "样式", "options": ["卡片", "列表"], "recommended": 2 },
            { "question": "平台", "options": ["Mac", "Win", "Linux"], "multiple": true },
        ] }))
        .unwrap();
        let text = result(&questions, &json!({ "answers": ["", "Mac、Linux"] }));
        assert!(text.contains("1. 样式 → 没选，按你推荐的「列表」") && text.contains("2. 平台 → Mac、Linux\n"), "{text}");
        assert!(result(&questions, &json!({ "answers": ["瀑布流"] })).contains("（用户自己写的）瀑布流"));
        assert!(result(&questions, &json!({ "answers": ["", ""] })).contains("跳过了"));
        assert!(result(&questions, &json!({ "reply": "都要" })).contains("直接回了一句：「都要」"));
    }

    #[test]
    fn the_tool_is_described() {
        let spec = spec();
        assert!(spec["function"]["description"].as_str().unwrap().contains("拿不准"));
        let label =
            &spec["function"]["parameters"]["properties"]["questions"]["items"]["properties"]["options"]["items"]["properties"]["label"];
        assert!(!label["description"].as_str().unwrap().is_empty(), "{spec}");
    }
}
