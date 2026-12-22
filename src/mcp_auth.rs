//! 要登录的 MCP 服务（MCP 规范的 Authorization：OAuth 2.1 + PKCE）。
//! 大脑这边：问服务去哪登录（RFC 9728 / 8414）、登记自己（RFC 7591）、拿授权码换令牌、快到期或被拒时续；
//! 界面那边：打开网页、在自己那台的 127.0.0.1 上等跳回来，把授权码交回来——所以大脑在别的机器上也能登录。
//! 令牌记在 `~/.edith/mcp-auth.json`（只有自己能读），按服务的网址认；发请求时才带上，不进配置、不进日志。
//! 服务不让自己登记的：配置里写 `"oauth": {"clientId": "…", "clientSecret": "…"}`。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::Digest;

use crate::home;
use crate::web::encode;

/// 登录到一半的：state → 换令牌要用的
static PENDING: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Default::default);
/// 读改写令牌一个个来（续令牌也在里面：续过的旧令牌会作废，不能两边同时续）
static LOCK: Mutex<()> = Mutex::new(());
const PATIENCE: Duration = Duration::from_secs(30);

fn path() -> std::path::PathBuf {
    home::dir().join("mcp-auth.json")
}

fn read() -> Value {
    home::read_json(&path()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn store(url: &str, entry: Option<Value>) -> Result<(), String> {
    let mut all = read();
    match entry {
        Some(entry) => all[url] = entry,
        None => drop(all.as_object_mut().unwrap().remove(url)),
    }
    home::write_private(&path(), &all)
}

fn random() -> String {
    let bytes: Vec<u8> = (0..2).flat_map(|_| uuid::Uuid::new_v4().into_bytes()).collect();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 拆成 (协议://主机, 路径)
fn split(url: &str) -> Option<(&str, &str)> {
    let start = url.find("://")? + 3;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |at| start + at);
    let path = url[end..].split(['?', '#']).next().unwrap_or("");
    Some((&url[..end], path.trim_end_matches('/')))
}

/// 令牌、授权码只往 https 发（本机的测试服务除外）
fn safe(url: &str) -> Result<&str, String> {
    let host = split(url).map_or("", |(origin, _)| origin.split("://").nth(1).unwrap_or(""));
    let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|name| host == *name || host.starts_with(&format!("{name}:")));
    let ok = url.starts_with("https://") || (local && url.starts_with("http://"));
    if ok && !host.contains('@') {
        Ok(url)
    } else {
        Err(format!("登录地址不是 https，没有用：{}", url.chars().take(120).collect::<String>()))
    }
}

fn get(url: &str) -> Option<Value> {
    let request = crate::http::agent().get(safe(url).ok()?).header("Accept", "application/json");
    let mut response = request.config().timeout_global(Some(PATIENCE)).build().call().ok()?;
    response
        .status()
        .is_success()
        .then(|| response.body_mut().read_to_string().ok())
        .flatten()
        .and_then(|body| serde_json::from_str(&body).ok())
}

/// 发一个请求，回 JSON；出错的把服务说的原因带上（不带请求里的东西）
fn post(url: &str, kind: &str, body: String) -> Result<Value, String> {
    let request = crate::http::agent().post(safe(url)?).header("Content-Type", kind).header("Accept", "application/json");
    let mut response = request.config().timeout_global(Some(PATIENCE)).build().send(body).map_err(|error| format!("网络出错：{error}"))?;
    let status = response.status().as_u16();
    let reply: Value = serde_json::from_str(&response.body_mut().read_to_string().unwrap_or_default()).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return Ok(reply);
    }
    let why = reply["error_description"].as_str().or(reply["error"].as_str()).unwrap_or("");
    Err(format!("HTTP {status} {why}").trim().to_string())
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().filter(|(_, value)| !value.is_empty()).map(|(key, value)| format!("{key}={}", encode(value))).collect::<Vec<_>>().join("&")
}

/// WWW-Authenticate 里的一项
fn challenge(header: &str, key: &str) -> Option<String> {
    let at = header.find(&format!("{key}="))? + key.len() + 1;
    let rest = &header[at..];
    Some(match rest.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?.to_string(),
        None => rest.split([',', ' ']).next()?.to_string(),
    })
}

/// 去哪登录：(登录服务器的说明, 要的权限)
fn discover(url: &str) -> Result<(Value, String), String> {
    let (origin, path) = split(url).ok_or("网址不对")?;
    let probe = crate::http::agent()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .config()
        .timeout_global(Some(PATIENCE))
        .build()
        .send(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string())
        .map_err(|error| format!("连不上：{error}"))?;
    let header = probe.headers().get("www-authenticate").and_then(|value| value.to_str().ok()).unwrap_or("").to_string();
    let resource = challenge(&header, "resource_metadata")
        .and_then(|url| get(&url))
        .or_else(|| (!path.is_empty()).then(|| get(&format!("{origin}/.well-known/oauth-protected-resource{path}"))).flatten())
        .or_else(|| get(&format!("{origin}/.well-known/oauth-protected-resource")))
        .unwrap_or(Value::Null);
    let scope = challenge(&header, "scope").unwrap_or_else(|| {
        resource["scopes_supported"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
    });
    let issuer = resource["authorization_servers"][0].as_str().unwrap_or(origin).trim_end_matches('/').to_string();
    let (base, path) = split(&issuer).ok_or("登录服务器的网址不对")?;
    let server = get(&format!("{base}/.well-known/oauth-authorization-server{path}"))
        .or_else(|| get(&format!("{base}/.well-known/openid-configuration{path}")))
        .or_else(|| get(&format!("{issuer}/.well-known/openid-configuration")))
        // 早先的规范：什么都没写的就用这三个固定的路径
        .unwrap_or_else(|| {
            json!({ "authorization_endpoint": format!("{base}/authorize"), "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register") })
        });
    Ok((server, scope))
}

/// 开始登录：回要在浏览器里打开的网址。redirect 是界面那台等着的地址（http://127.0.0.1:端口/…）
pub fn begin(url: &str, config: &Value, redirect: &str) -> Result<String, String> {
    if !redirect.starts_with("http://127.0.0.1:") {
        return Err("跳回来的地址要是 http://127.0.0.1:端口".into());
    }
    let (server, scope) = discover(url)?;
    let endpoint = |key: &str| server[key].as_str().ok_or(format!("登录服务器没说 {key}")).and_then(|url| safe(url).map(str::to_string));
    let (authorize, token) = (endpoint("authorization_endpoint")?, endpoint("token_endpoint")?);
    let given = |key: &str| config["oauth"][key].as_str().unwrap_or("").to_string();
    let (client, secret) = if !given("clientId").is_empty() {
        (given("clientId"), given("clientSecret"))
    } else {
        let register = endpoint("registration_endpoint")
            .map_err(|_| "这个服务不让自己登记：在它那里建一个应用，把 clientId 写进 mcp.json 这一项的 oauth 里".to_string())?;
        let about = json!({ "client_name": "EDITH", "redirect_uris": [redirect], "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"], "token_endpoint_auth_method": "none" });
        let reply = post(&register, "application/json", about.to_string()).map_err(|error| format!("登记没成：{error}"))?;
        let text = |key: &str| reply[key].as_str().unwrap_or("").to_string();
        (text("client_id"), text("client_secret"))
    };
    if client.is_empty() {
        return Err("登记没成：没给 client_id".into());
    }
    let (state, verifier) = (random(), random());
    let hash = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()));
    let query = form(&[
        ("response_type", "code"),
        ("client_id", &client),
        ("redirect_uri", redirect),
        ("state", &state),
        ("code_challenge", &hash),
        ("code_challenge_method", "S256"),
        ("scope", &scope),
        ("resource", url),
    ]);
    let entry = json!({ "url": url, "token": token, "client": client, "secret": secret, "verifier": verifier, "redirect": redirect });
    PENDING.lock().unwrap().insert(state, entry);
    Ok(format!("{authorize}{}{query}", if authorize.contains('?') { '&' } else { '?' }))
}

/// 换来的令牌记成一条；没给新的续期令牌就留着旧的
fn keep(url: &str, from: &Value, reply: &Value) -> Result<String, String> {
    let access = reply["access_token"].as_str().filter(|token| !token.is_empty()).ok_or("没给令牌")?;
    let expires = reply["expires_in"].as_i64().map(|seconds| crate::mind::now_ms() + seconds * 1000);
    let refresh = reply["refresh_token"].as_str().or(from["refresh"].as_str()).unwrap_or("");
    let entry = json!({ "token": from["token"], "client": from["client"], "secret": from["secret"], "access": access, "refresh": refresh, "expires": expires });
    store(url, Some(entry))?;
    Ok(access.to_string())
}

/// 浏览器跳回来了：拿授权码换令牌，回是哪个服务的网址
pub fn finish(state: &str, code: &str) -> Result<String, String> {
    let entry = PENDING.lock().unwrap().remove(state).ok_or("这次登录过期了，再点一次「登录」")?;
    let text = |key: &str| entry[key].as_str().unwrap_or("");
    let body = form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", text("redirect")),
        ("client_id", text("client")),
        ("client_secret", text("secret")),
        ("code_verifier", text("verifier")),
        ("resource", text("url")),
    ]);
    let reply = post(text("token"), "application/x-www-form-urlencoded", body).map_err(|error| format!("换令牌没成：{error}"))?;
    let _one = LOCK.lock().unwrap();
    keep(text("url"), &entry, &reply)?;
    Ok(text("url").to_string())
}

/// 这个网址的令牌：快到期先续；used 是刚被拒的那个（别人已经续过就用新的）。没登录过、续不了回 None
pub fn token(url: &str, used: Option<&str>) -> Option<String> {
    let known = |all: &Value| all[url]["access"].as_str().map(str::to_string);
    known(&read())?;
    let _one = LOCK.lock().unwrap();
    let all = read();
    let (entry, access) = (&all[url], known(&all)?);
    let fresh = entry["expires"].as_i64().is_none_or(|at| at > crate::mind::now_ms() + 60_000);
    if fresh && used.is_none_or(|used| used != access) {
        return Some(access);
    }
    let text = |key: &str| entry[key].as_str().unwrap_or("");
    if text("refresh").is_empty() {
        return used.is_none().then_some(access);
    }
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", text("refresh")),
        ("client_id", text("client")),
        ("client_secret", text("secret")),
        ("resource", url),
    ]);
    match post(text("token"), "application/x-www-form-urlencoded", body) {
        Ok(reply) => keep(url, entry, &reply).ok(),
        Err(_) => None,
    }
}

pub fn signed_in(url: &str) -> bool {
    read()[url].is_object()
}

/// 服务删掉了：令牌也不留
pub fn forget(url: &str) {
    let _one = LOCK.lock().unwrap();
    if signed_in(url) {
        let _ = store(url, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_challenges() {
        assert_eq!(split("https://a.b/mcp/?x#y"), Some(("https://a.b", "/mcp")));
        assert!(safe("https://a.b/x").is_ok() && safe("http://127.0.0.1:9/x").is_ok());
        for bad in [
            "http://a.b/x",
            "http://127.0.0.1.evil.com/",
            "https://127.0.0.1@evil.com/",
            "file:///etc/passwd",
            "http://localhost@evil.com/",
        ] {
            assert!(safe(bad).is_err(), "{bad}");
        }
        let header = r#"Bearer error="invalid_token", resource_metadata="https://a.b/meta", scope=read"#;
        assert_eq!(challenge(header, "resource_metadata").as_deref(), Some("https://a.b/meta"));
        assert_eq!((challenge(header, "scope").as_deref(), challenge(header, "none")), (Some("read"), None));
        assert_eq!(form(&[("a", "x y&z"), ("b", "")]), "a=x%20y%26z");
    }
}
