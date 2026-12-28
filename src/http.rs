//! 发 HTTP（大脑自己发，不经过任何桌面端）：模型的流式请求按 SSE 一行行读；走环境变量里的代理（HTTPS_PROXY / ALL_PROXY / NO_PROXY）

use std::io::{BufRead, BufReader};
use std::sync::LazyLock;
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        // 思考很久的模型首个 token 可能要几分钟；之后每块之间不会这么久
        .timeout_recv_response(Some(Duration::from_secs(600)))
        .build();
    ureq::Agent::with_parts(config, crate::lively::connector(), ureq::unversioned::resolver::DefaultResolver::default())
});

pub fn agent() -> &'static ureq::Agent {
    &AGENT
}

#[derive(Debug)]
pub enum Failure {
    /// 服务端回了错误状态：状态码、响应正文、Retry-After（秒）
    Status { status: u16, body: String, retry_after: Option<f64> },
    /// 连不上、读到一半断了
    Network(String),
}

impl Failure {
    /// 给人看的：先说怎么回事，服务的原话放在括号里
    pub fn message(&self) -> String {
        match self {
            Failure::Status { status, body, .. } => format!("{}（{}）", reason(*status, &said(body)), self.detail()),
            Failure::Network(message) => message.clone(),
        }
    }

    /// 服务的原话（前面已经说了怎么回事的用）
    pub fn detail(&self) -> String {
        match self {
            Failure::Status { status, body, .. } => match said(body).as_str() {
                "" => format!("HTTP {status}"),
                said => format!("HTTP {status}：{said}"),
            },
            Failure::Network(message) => message.clone(),
        }
    }
}

/// 从错误的正文里拣出那句话：各家放的地方不一样；网页（多半是地址不对、网关报的）只取标题
fn said(body: &str) -> String {
    let text = match serde_json::from_str::<Value>(body) {
        Ok(value) => {
            let places = ["/error/message", "/0/error/message", "/message", "/msg", "/detail", "/error_msg", "/error"];
            places.iter().find_map(|place| value.pointer(place)?.as_str()).unwrap_or(body).to_string()
        }
        Err(_) if body.trim_start().starts_with('<') => {
            let title = body.split_once("<title>").and_then(|(_, rest)| rest.split_once("</title>"));
            title.map_or(String::new(), |(title, _)| title.to_string())
        }
        Err(_) => body.to_string(),
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect()
}

fn reason(status: u16, said: &str) -> &'static str {
    let said = said.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|word| said.contains(word));
    let unknown = (any(&["model"]) && any(&["not exist", "not found", "unknown", "invalid model", "not a valid", "no such"]))
        || (any(&["模型"]) && any(&["不存在", "未找到", "找不到"]))
        // Claude 的 404 只回一个名字
        || said.starts_with("model: ");
    match status {
        400 | 403 | 404 | 422 if unknown => "没有这个模型：名字写错了，或者这个密钥用不了它",
        401 => "密钥不对或失效了，换一个再试",
        402 => "余额不足或欠费",
        403 => "服务不让用：这个密钥没有权限，或者这个地区用不了",
        404 | 405 => "接口地址不对：那里没有对话接口，多半少了或多了 /v1",
        413 => "一次发过去的太大了：去掉些附件，或者开个新会话",
        429 => "发得太快，被限流了",
        500.. => "服务那边出错了，过一会儿再试",
        _ => "服务没接受这次请求",
    }
}

/// 连不上、断了：哪台、怎么回事 + 原话
pub fn network(url: &str, error: &str) -> String {
    format!("连不上 {}：{}", host(url), cut_off(error))
}

/// 网址里的那台（带着端口）
pub fn host(url: &str) -> &str {
    url.split("://").last().and_then(|rest| rest.split('/').next()).unwrap_or(url)
}

pub fn cut_off(error: &str) -> String {
    let lower = error.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let why = match () {
        _ if any(&["refused", "os error 10061"]) => "那边没在跑，或者端口不对",
        _ if any(&["host not found", "lookup", "resolve", "dns", "nodename", "name or service"]) => "找不到它，地址写错了，或者现在没有网",
        _ if any(&["timeout", "timed out"]) => "等太久没回应",
        _ if any(&["certificate", "tls", "ssl"]) => "加密连接没谈成，证书或代理有问题",
        _ if any(&["reset", "closed", "eof", "broken pipe", "disconnect"]) => "连上又断了",
        _ => return error.to_string(),
    };
    format!("{why}（{error}）")
}

/// 没成，而且一个字都没发过去：再发一次不会做成两遍。发之前先 `lively::unmet()` 清一下
pub fn unsent(error: &ureq::Error) -> bool {
    use ureq::{Error, Timeout};
    let never = matches!(
        error,
        Error::HostNotFound | Error::ConnectionFailed | Error::ConnectProxyFailed(_) | Error::Timeout(Timeout::Resolve | Timeout::Connect)
    );
    crate::lively::unmet() || never
}

/// 现在连得上那边吗：不管回的什么，回了就算。stop：不问了（算连不上）
pub fn reachable(url: &str, stop: impl Fn() -> bool) -> bool {
    let url = url.to_string();
    unless(stop, move || agent().get(&url).config().timeout_global(Some(Duration::from_secs(10))).build().call().is_ok())
}

/// 另开一个线程去问；stop 了就不等它（算没有）
pub fn unless(stop: impl Fn() -> bool, ask: impl FnOnce() -> bool + Send + 'static) -> bool {
    let (give, take) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = give.send(ask());
    });
    loop {
        match take.recv_timeout(Duration::from_millis(100)) {
            Ok(answer) => return answer,
            Err(RecvTimeoutError::Timeout) if !stop() => {}
            Err(_) => return false,
        }
    }
}

/// 本机上的：电脑睡过也不断
fn is_local(url: &str) -> bool {
    let host = url.split("://").last().unwrap_or(url).split('/').next().unwrap_or("");
    ["localhost", "127.", "[::1]"].iter().any(|name| host.starts_with(name))
}

/// 回答来得好好的、忽然没了动静：这条连接是不是已经没了。连接断了系统多半会说（lively.rs），隔着代理的说不了
struct Silence {
    last: Instant,
    /// 上回看的时候几点
    clock: SystemTime,
    /// 电脑睡过，什么时候醒的
    woke: Option<Instant>,
}

impl Silence {
    /// 睡过的，醒来这么久还没动静就是断了；没睡过的最多等这么久
    const AWAKE: Duration = Duration::from_secs(20);
    const MOST: Duration = Duration::from_secs(1800);

    fn new() -> Silence {
        Silence { last: Instant::now(), clock: SystemTime::now(), woke: None }
    }

    /// 隔一会儿（不到一秒）看一次；clock：现在几点
    fn dead(&mut self, clock: SystemTime) -> bool {
        // 两次之间过了一分多钟：睡着了
        if clock.duration_since(self.clock).is_ok_and(|gap| gap.as_secs() > 60) {
            self.woke = Some(Instant::now());
        }
        self.clock = clock;
        self.woke.is_some_and(|woke| woke.elapsed() > Self::AWAKE) || self.last.elapsed() > Self::MOST
    }
}

/// 读的那边一样样交过来的
enum Got {
    Headers(Vec<(String, String)>),
    Data(String),
    End(Result<bool, Failure>),
}

/// POST 一个 JSON、按 SSE 读回来：每个 `data:` 负载交给 on_data（返回 false 就不读了）；读到 [DONE] 返回 Ok(true)，流自己结束 Ok(false)
/// auth：认证的头（wire::Wire::headers）；headers：收到的响应头（名字小写；成功、出错都填，记限流余量、算额度几时恢复用）。
/// stop：不要了（用户点了停止），当流自己结束——服务一个字都没回的时候也马上停，不干等它回话；连接留给读的那个线程，来了下一块就断开
pub fn post_sse(
    url: &str,
    auth: Vec<(&'static str, String)>,
    body: &Value,
    headers: &mut Vec<(String, String)>,
    timeout: Option<Duration>,
    stop: impl Fn() -> bool,
    mut on_data: impl FnMut(&str) -> bool,
) -> Result<bool, Failure> {
    // 头里只能是英文字母这些：发不出去的，重试也没用
    if auth.iter().any(|(_, value)| !value.chars().all(|c| c == ' ' || c.is_ascii_graphic())) {
        let body = "密钥里混进了中文、换行这些发不出去的字，多半是多粘了什么".to_string();
        return Err(Failure::Status { status: 401, body, retry_after: None });
    }
    let (give, take) = std::sync::mpsc::sync_channel::<Got>(64);
    let (url, body) = (url.to_string(), body.to_string());
    let mut silence = (!is_local(&url)).then(Silence::new);
    std::thread::spawn(move || {
        let end = read_sse(&url, auth, body, timeout, &give);
        let _ = give.send(Got::End(end));
    });
    loop {
        let got = take.recv_timeout(Duration::from_millis(200));
        match &mut silence {
            Some(silence) if got.is_err() => {
                if silence.dead(SystemTime::now()) {
                    return Err(Failure::Network("连接没了动静，多半已经断了".into()));
                }
            }
            Some(silence) => *silence = Silence::new(),
            None => {}
        }
        match got {
            Ok(Got::Headers(all)) => *headers = all,
            Ok(Got::Data(data)) => {
                if !on_data(&data) {
                    return Ok(false);
                }
            }
            Ok(Got::End(end)) => return end,
            Err(RecvTimeoutError::Timeout) if stop() => return Ok(false),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Failure::Network("读回答的线程没了".into())),
        }
    }
}

fn read_sse(
    url: &str,
    auth: Vec<(&'static str, String)>,
    body: String,
    timeout: Option<Duration>,
    give: &SyncSender<Got>,
) -> Result<bool, Failure> {
    let mut request = agent().post(url).header("Content-Type", "application/json").header("Accept", "text/event-stream");
    if timeout.is_some() {
        request = request.config().timeout_global(timeout).build();
    }
    for (name, value) in auth {
        request = request.header(name, value);
    }
    let mut response = request.send(body).map_err(|error| Failure::Network(network(url, &error.to_string())))?;
    let status = response.status().as_u16();
    let headers = response.headers().iter();
    let headers = headers.filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str().to_lowercase(), value.to_string())));
    // 那边不收了（停下了）：不用再读
    let on_data = {
        let _ = give.send(Got::Headers(headers.collect()));
        |data: &str| give.send(Got::Data(data.to_string())).is_ok()
    };
    if !(200..300).contains(&status) {
        let retry_after =
            response.headers().get("retry-after").and_then(|value| value.to_str().ok()).and_then(friday_core::chat_request::header_seconds);
        let body = response.body_mut().read_to_string().unwrap_or_default();
        return Err(Failure::Status { status, body, retry_after });
    }
    let mut reader = BufReader::new(response.body_mut().as_reader());
    let mut bytes = Vec::new();
    // 有的服务不管要没要流，一次回整段 JSON：攒着，读完当成一块
    let mut whole = String::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => return Ok(serde_json::from_str::<Value>(&whole).is_ok() && on_data(&whole)),
            Ok(_) => {}
            Err(error) => return Err(Failure::Network(format!("回答到一半断了（{error}）"))),
        }
        // 夹了坏字节的只坏那几个字，不算断了
        let line = String::from_utf8_lossy(&bytes);
        let Some(data) = line.trim_end_matches(['\r', '\n']).strip_prefix("data:") else {
            if !whole.is_empty() || line.trim_start().starts_with('{') {
                whole += &line;
            }
            continue;
        };
        let data = data.trim_start();
        if data == "[DONE]" {
            return Ok(true);
        }
        if !on_data(data) {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_after_sleep_means_the_line_is_gone() {
        let ago = |seconds| Instant::now().checked_sub(Duration::from_secs(seconds));
        let mut silence = Silence::new();
        // 想得久的（没睡过）不算
        silence.last = ago(600).unwrap();
        assert!(!silence.dead(SystemTime::now()));
        // 合上盖子一小时：醒来先等一会儿
        let later = SystemTime::now() + Duration::from_secs(3600);
        assert!(!silence.dead(later) && silence.woke.is_some());
        silence.woke = ago(21);
        assert!(silence.dead(later));
        assert!(is_local("http://127.0.0.1:8080/v1") && is_local("http://localhost/v1") && !is_local("https://api.example/localhost"));
    }

    #[test]
    fn reachable_is_any_answer() {
        let there = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", there.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut one, _) = there.accept().unwrap();
            let _ = std::io::Read::read(&mut one, &mut [0; 1000]);
            let _ = std::io::Write::write_all(&mut one, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        assert!(reachable(&url, || false));
        assert!(!reachable(&url, || false));
    }

    #[test]
    fn a_key_that_cannot_be_sent() {
        let auth = vec![("Authorization", "Bearer sk-好 1".to_string())];
        let failed = post_sse("http://127.0.0.1:9", auth, &Value::Null, &mut Vec::new(), None, || false, |_| true).unwrap_err();
        assert!(matches!(&failed, Failure::Status { status: 401, .. }) && failed.message().contains("混进了中文"), "{}", failed.message());
    }

    #[test]
    fn errors_say_what_happened_first() {
        let status = |status, body: &str| Failure::Status { status, body: body.into(), retry_after: None }.message();
        let key = status(401, r#"{"error":{"message":"Incorrect API key provided","code":"invalid_api_key"}}"#);
        assert_eq!(key, "密钥不对或失效了，换一个再试（HTTP 401：Incorrect API key provided）");
        // 同样是 404：模型没有、地址不对说得不一样；网页只取标题
        assert!(status(404, r#"{"error":{"message":"The model `x` does not exist"}}"#).starts_with("没有这个模型"));
        assert!(status(400, r#"{"error":{"code":"1211","message":"模型不存在，请检查模型代码。"}}"#).starts_with("没有这个模型"));
        assert!(status(404, r#"{"error":{"type":"not_found_error","message":"model: claude-x"}}"#).starts_with("没有这个模型"));
        let page = status(404, "<html>\r\n<head><title>404 Not Found</title></head><body>…</body></html>");
        assert!(page.starts_with("接口地址不对") && page.ends_with("（HTTP 404：404 Not Found）"), "{page}");
        assert_eq!(status(500, ""), "服务那边出错了，过一会儿再试（HTTP 500）");
        assert!(status(400, r#"{"detail":"bad  input"}"#).ends_with("（HTTP 400：bad input）"));
        // 真的连一下没人听的端口、没有的名字
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gone = post_sse(&format!("http://127.0.0.1:{port}/v1"), Vec::new(), &Value::Null, &mut Vec::new(), None, || false, |_| true)
            .unwrap_err()
            .message();
        assert!(gone.contains("那边没在跑"), "{gone}");
        assert!(network("https://no.example/v1", "io: failed to lookup address").starts_with("连不上 no.example：找不到它"));
    }

    /// 服务收下了、一个字都没回：点了停止马上停
    #[test]
    fn stops_before_the_first_word() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", server.local_addr().unwrap());
        let begun = std::time::Instant::now();
        let done = post_sse(&url, Vec::new(), &Value::Null, &mut Vec::new(), None, || begun.elapsed().as_millis() > 300, |_| true);
        assert!(!done.unwrap() && begun.elapsed().as_secs() < 3);
    }

    /// 不按流回的、夹了坏字节的
    #[test]
    fn replies_that_are_not_quite_streams() {
        let ask = |reply: &'static [u8]| {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = server.local_addr().unwrap().port();
            let served = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                // 请求收完了再回：没收完就关，Windows 上那边收到的是「连接被重置」
                let (mut buffer, mut got) = ([0; 4096], Vec::new());
                while !got.ends_with(b"\r\n\r\nnull") {
                    let n = std::io::Read::read(&mut stream, &mut buffer).unwrap();
                    assert!(n > 0, "请求没发完");
                    got.extend(&buffer[..n]);
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                std::io::Write::write_all(&mut stream, &[head.as_bytes(), reply].concat()).unwrap();
            });
            let mut got = Vec::new();
            let done = post_sse(
                &format!("http://127.0.0.1:{port}/v1"),
                Vec::new(),
                &Value::Null,
                &mut Vec::new(),
                None,
                || false,
                |data| {
                    got.push(data.to_string());
                    true
                },
            );
            served.join().unwrap();
            (done.unwrap(), got)
        };
        assert_eq!(ask(b"{\n \"a\":\n 1}\n"), (true, vec!["{\n \"a\":\n 1}\n".into()]));
        assert_eq!(ask(b"data: x\xff\n\n: ping\n\ndata: [DONE]\n"), (true, vec!["x\u{fffd}".into()]));
        assert_eq!(ask(b"data: x\n"), (false, vec!["x".into()]));
    }
}
