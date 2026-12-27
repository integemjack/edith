//! 把这台的配置带到另一台：`edith --pack | ssh 主机 edith --unpack`。模型和密钥、在线服务（语音、生图这些）、通用的记忆、MCP 服务、插件、技能、「/」命令、子智能体，
//! 只带自己的（项目里的跟着仓库走），那台已经有的不盖（两边密钥不一样的：`--list` 列成 `key`，`--pick` 点了名才换）。桌面端先用 `--list` 看那台缺什么：
//! `edith --pack --list | ssh 主机 edith --unpack --list`，挑好了把 id 从标准输入给 `edith --pack --pick`。
//!
//! 包是一份 JSON：`{items: [{id, kind, name, text, data}], failed}`；`--list` 的没有 data——密钥只在真带的时候出来。
//! 写成以 -- 开头的选项：旧的 edith 会说不认识，不会当成一句话去干活。

use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Read};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sha2::Digest;

use crate::capabilities::Layer;
use crate::import::{command_line, file_name, memory_key, without_secrets};
use crate::skills::{field, split_header};
use crate::{desk, home, mcp, memory, plugins, skills, subagents};

/// 一个技能、一个插件最多这么多文件、这么多字节
const FILES: usize = 5000;
const BYTES: u64 = 20 << 20;

/// `edith --pack …` / `edith --unpack …`；不是这两个的回 None
pub fn command(arguments: &[String]) -> Option<Result<(), String>> {
    let (first, rest) = arguments.split_first()?;
    let has = |option: &str| rest.iter().any(|argument| argument == option);
    let list = has("--list");
    let done = match first.as_str() {
        "--pack" => {
            if !list && std::io::stdout().is_terminal() {
                return Some(Err("包里有密钥，不往屏幕上打：edith --pack | ssh 主机 edith --unpack".into()));
            }
            let picked = if has("--pick") { read_input().map(Some) } else { Ok(None) };
            picked.map(|picked| {
                let wanted: Option<HashSet<String>> =
                    picked.map(|ids| ids.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect());
                pack(list, wanted.as_ref())
            })
        }
        "--unpack" => read_input().and_then(|bundle| if list { missing(&bundle) } else { unpack(&bundle, "sync") }),
        _ => return None,
    };
    Some(done.map(|value| println!("{value}")))
}

fn read_input() -> Result<Value, String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).map_err(|error| format!("读不了标准输入：{error}"))?;
    serde_json::from_str(&text).map_err(|_| "标准输入里没有收到东西（要接在 edith --pack 后面）".into())
}

pub fn hash(key: &str) -> String {
    sha2::Sha256::digest(key).iter().take(10).map(|byte| format!("{byte:02x}")).collect()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

/// 同一样东西的认法
fn key(item: &Value) -> String {
    let name = text(item, "name");
    match text(item, "kind") {
        "memory" => memory_key(text(item, "text"), text(item, "project")),
        "model" => model_key(text(item, "url"), text(item, "model")),
        "service" => format!("service|{}|{}", text(item, "type"), text(item, "url").trim().trim_end_matches('/').to_lowercase()),
        "mcp" => format!("mcp|{}", crate::capabilities::clean_name(name).to_lowercase()),
        kind => format!("{kind}|{}", name.to_lowercase()),
    }
}

pub fn model_key(url: &str, model: &str) -> String {
    format!("model|{}|{}", url.trim().trim_end_matches('/').to_lowercase(), model.trim().to_lowercase())
}

/// 密钥的指纹：两边比是不是同一把，看不出密钥是什么
fn mark(item: &Value, secret: &str) -> String {
    hash(&format!("{}|{secret}", key(item)))
}

// MARK: 在线服务

/// 语音、生图这些的连接记在 edith-friday 那边（~/.edith/friday/capabilities.json），密钥和模型的放在一起。
/// 类型、名字、没写用哪把密钥时用的（同 edith-friday 的 secret_names）
const SERVICES: [(&str, &str, &str); 4] = [
    ("dashscope", "阿里云百炼", "DASHSCOPE_API_KEY"),
    ("volcengineArk", "火山方舟", "ARK_API_KEY"),
    ("volcengineSpeech", "豆包语音", "VOLC_SPEECH_KEY"),
    ("openAICompatible", "", "OPENAI_API_KEY"),
];

fn services_path() -> PathBuf {
    home::dir().join("friday").join("capabilities.json")
}

/// 记着的连接（Friday 的也是这个样子）
pub fn services(path: &Path) -> Vec<Value> {
    let file = friday_core::capability_store::load_config(path);
    file["entries"].as_array().cloned().unwrap_or_default()
}

/// 用的哪把密钥；不要密钥的回空的。不是在线服务的回 None
pub fn service_secret(entry: &Value) -> Option<String> {
    let default = SERVICES.iter().find(|service| service.0 == text(entry, "type"))?.2;
    let name = Some(text(&entry["options"], "apiKeySecret").trim()).filter(|name| !name.is_empty()).unwrap_or(default);
    Some(if name.eq_ignore_ascii_case("none") { String::new() } else { name.to_uppercase().replace(['-', ' '], "_") })
}

fn service_item(entry: &Value) -> Value {
    json!({ "kind": "service", "name": entry["title"], "type": entry["type"], "url": text(&entry["options"], "baseURL") })
}

/// 新加一个；有同样的、只是没密钥的补上密钥
fn adopt_service(item: &Value) -> Result<(), String> {
    let _hold = home::hold();
    let (mut entry, secret) = (item["data"]["entry"].clone(), text(&item["data"], "key"));
    let mut name = service_secret(&entry).ok_or("不认识这种在线服务")?;
    if services_path().exists() && home::read_json(&services_path()).is_none() {
        return Err(format!("{} 读不懂，没有改", services_path().display()));
    }
    if !name.is_empty() {
        name = desk::free_name(name, secret);
        desk::store_secret(&name, secret)?;
    }
    if !entry["options"].is_object() {
        entry["options"] = json!({});
    }
    entry["options"]["apiKeySecret"] = json!(if name.is_empty() { "none" } else { &name });
    let mut all = services(&services_path());
    match all.iter_mut().find(|other| service_secret(other).is_some() && key(&service_item(other)) == key(item)) {
        Some(other) if other["options"].is_object() => other["options"]["apiKeySecret"] = entry["options"]["apiKeySecret"].clone(),
        _ => {
            if all.iter().any(|other| other["id"] == entry["id"]) {
                entry["id"] = json!(format!("{}-{}", text(&entry, "type").to_lowercase(), &uuid::Uuid::new_v4().simple().to_string()[..6]));
            }
            all.push(entry);
        }
    }
    std::fs::create_dir_all(services_path().parent().unwrap()).map_err(|error| error.to_string())?;
    friday_core::capability_store::save_config(&services_path(), &all)
}

// MARK: 打包

/// 只在这台上有用的地址：本地能力带来的、开在本机的服务
fn elsewhere(url: &str) -> bool {
    let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).map(|rest| rest.split('/').next().unwrap_or(""));
    host.is_some_and(|host| {
        let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
        !name.is_empty() && name != "localhost" && !name.starts_with("127.") && name != "[::1]" && name != "0.0.0.0"
    })
}

/// 打着的包。从这台的 Friday 搬也用它（friday.rs）：东西放得不一样，包是一样的
pub struct Packing<'a> {
    list: bool,
    wanted: Option<&'a HashSet<String>>,
    near: bool,
    items: Vec<Value>,
    seen: HashSet<String>,
    failed: Vec<String>,
}

impl<'a> Packing<'a> {
    /// near：就在这台上用，开在本机的服务也要
    pub fn new(list: bool, wanted: Option<&'a HashSet<String>>, near: bool) -> Packing<'a> {
        Packing { list, wanted, near, items: Vec::new(), seen: HashSet::new(), failed: Vec::new() }
    }

    pub fn done(self) -> Value {
        json!({ "items": self.items, "failed": self.failed })
    }

    fn reaches(&self, url: &str) -> bool {
        elsewhere(url) || (self.near && url.starts_with("http"))
    }

    /// 要的才去取 data
    fn add(&mut self, mut item: Value, data: impl FnOnce() -> Result<Value, String>) {
        let id = hash(&key(&item));
        if !self.seen.insert(id.clone()) || self.wanted.is_some_and(|wanted| !wanted.contains(&id)) {
            return;
        }
        item["id"] = json!(id);
        if self.wanted.is_some() {
            item["picked"] = json!(true);
        }
        if !self.list {
            match data() {
                Ok(data) => item["data"] = data,
                Err(error) => return self.failed.push(format!("{}：{error}", text(&item, "name"))),
            }
        }
        self.items.push(item);
    }

    fn models(&mut self) {
        let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
        let default = text(&config, "defaultEngine");
        let mut top = json!({ "baseURL": config["baseURL"], "model": config["model"], "supportsTools": true });
        for part in ["supportsVision", "visionChecked", "thinking", "extraBody", "contextTokens", "tier"] {
            if !config[part].is_null() {
                top[part] = config[part].clone();
            }
        }
        let top = (top, text(&config, "apiKey").to_string(), default.is_empty());
        let engines = config["engines"].as_array().into_iter().flatten().filter(|engine| engine["disabled"] != true);
        let engines = engines.map(|engine| {
            let key = home::secret(text(engine, "apiKeySecret")).unwrap_or_default();
            (engine.clone(), key, engine["id"] == default)
        });
        for (engine, key, default) in std::iter::once(top).chain(engines) {
            self.model(engine, &key, default);
        }
    }

    pub fn model(&mut self, engine: Value, key: &str, default: bool) {
        let (url, model) = (text(&engine, "baseURL").to_string(), text(&engine, "model").to_string());
        if model.is_empty() || !self.reaches(&url) {
            return;
        }
        let title = Some(text(&engine, "title")).filter(|title| !title.is_empty()).unwrap_or(&model);
        let host = url.split('/').nth(2).unwrap_or("");
        let mut item = json!({ "kind": "model", "name": title, "text": format!("{model} · {host}"), "url": url, "model": model, "locked": !key.is_empty() });
        if !key.is_empty() {
            item["mark"] = json!(mark(&item, key));
        }
        self.add(item, || Ok(json!({ "engine": engine, "key": key, "default": default })));
    }

    /// secret：按名字找密钥
    pub fn services(&mut self, all: &[Value], secret: impl Fn(&str) -> Option<String>) {
        for entry in all.iter().filter(|entry| entry["enabled"] != false) {
            let (url, Some(name)) = (text(&entry["options"], "baseURL"), service_secret(entry)) else { continue };
            let key = secret(&name).unwrap_or_default();
            if (!url.is_empty() && !self.reaches(url)) || (key.is_empty() && !name.is_empty()) {
                continue;
            }
            let about = SERVICES.iter().find(|service| service.0 == text(entry, "type")).map_or("", |service| service.1);
            let mut item = service_item(entry);
            item["text"] = json!(if about == text(entry, "title") {
                ""
            } else if about.is_empty() {
                url.split('/').nth(2).unwrap_or("api.openai.com")
            } else {
                about
            });
            item["locked"] = json!(!key.is_empty());
            if !key.is_empty() {
                item["mark"] = json!(mark(&item, &key));
            }
            self.add(item, || Ok(json!({ "entry": entry, "key": key })));
        }
    }

    fn memories(&mut self) {
        for item in memory::book().load() {
            if text(&item, "state") == "active" && text(&item, "project").is_empty() {
                self.memory(&item);
            }
        }
    }

    pub fn memory(&mut self, item: &Value) {
        let one = json!({ "kind": "memory", "name": "", "text": item["text"], "project": item["project"] });
        self.add(one, || Ok(json!({ "kind": item["kind"], "pinned": item["pinned"] == true, "said": memory::said_by_user(item) })));
    }

    /// 单独的一个密钥：MCP 服务、脚本、对话里按名字用的
    pub fn secret(&mut self, name: &str, value: &str) {
        self.add(json!({ "kind": "secret", "name": name, "text": "" }), || Ok(json!(value)));
    }

    /// 记着的（mcpServers 那一层）
    pub fn servers(&mut self, config: &Value) {
        // 插件带的跟着插件走：里面写的是它在这台上的文件夹
        let own = config["mcpServers"].as_object().into_iter().flatten().filter(|(_, server)| server["fridayPlugin"].is_null());
        for (name, server) in own {
            let line = match server["url"].as_str() {
                Some(url) => url.split('?').next().unwrap_or("").to_string(),
                None => without_secrets(&command_line(server)),
            };
            if !line.is_empty() {
                self.add(json!({ "kind": "mcp", "name": name, "text": line }), || Ok(server.clone()));
            }
        }
    }

    /// 关着的不带。装着的 node_modules 是它要用的，一起带
    pub fn plugins(&mut self, root: &Path) {
        let known = plugins::registry(root);
        for plugin in plugins::enabled_in(root) {
            let about = known.iter().find(|one| one["name"] == plugin.name.as_str()).cloned().unwrap_or_default();
            self.add(json!({ "kind": "plugin", "name": plugin.name, "text": plugin.about() }), || {
                Ok(json!({ "about": about, "files": folder(&plugin.dir, "")? }))
            });
        }
    }

    pub fn skills(&mut self, roots: Vec<(PathBuf, &'static str)>) {
        for (root, source) in roots {
            if source == "项目" {
                continue;
            }
            // 插件带的不单带：离了插件的文件夹，里面写的脚本找不着
            for dir in skills::folders(&root) {
                let Ok(about) = std::fs::read_to_string(dir.join("SKILL.md")) else { continue };
                let about = field(&split_header(&about).0, "description").unwrap_or_default();
                self.add(json!({ "kind": "skill", "name": file_name(&dir), "text": about }), || folder(&dir, "node_modules"));
            }
        }
    }

    /// 命令、子智能体：一个 .md 一个
    pub fn defs(&mut self, kind: &str, roots: Vec<(PathBuf, &'static str)>) {
        for (root, source) in roots {
            if ["项目", "project"].contains(&source) {
                continue;
            }
            for (name, file) in subagents::markdown_files(&root) {
                let Ok(body) = std::fs::read_to_string(&file) else { continue };
                let about = field(&split_header(&body).0, "description").unwrap_or_default();
                let first = name.split('/').next().unwrap_or("");
                if name.contains('/') && root.join(first).join(".friday-plugin").is_file() {
                    continue;
                }
                self.add(json!({ "kind": kind, "name": name, "text": about }), || Ok(json!(body)));
            }
        }
    }
}

/// 文件夹里的每个文件：`[{path, data, run（能不能跑）}]`；without 是另外不带的
fn folder(dir: &Path, without: &str) -> Result<Value, String> {
    let (mut files, mut left) = (Vec::new(), BYTES);
    read_folder(dir, "", 0, without, &mut left, &mut files)?;
    Ok(json!(files))
}

fn read_folder(dir: &Path, prefix: &str, depth: usize, without: &str, left: &mut u64, files: &mut Vec<Value>) -> Result<(), String> {
    if depth > 12 {
        return Err("文件夹套得太深，没带".into());
    }
    for entry in std::fs::read_dir(dir).map_err(|error| format!("读不了 {}：{error}", dir.display()))?.flatten() {
        let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
        if [".git", ".DS_Store", "__pycache__", ".venv", without].contains(&name.as_str()) {
            continue;
        }
        let Ok(about) = std::fs::metadata(&path) else { continue };
        let relative = format!("{prefix}{name}");
        if about.is_dir() {
            read_folder(&path, &format!("{relative}/"), depth + 1, without, left, files)?;
        } else if about.is_file() {
            if files.len() >= FILES || *left < about.len() {
                return Err("太大了，没带".into());
            }
            *left -= about.len();
            let data = std::fs::read(&path).map_err(|error| format!("读不了 {}：{error}", path.display()))?;
            #[cfg(unix)]
            let run = std::os::unix::fs::PermissionsExt::mode(&about.permissions()) & 0o111 != 0;
            #[cfg(not(unix))]
            let run = false;
            files.push(json!({ "path": relative, "data": STANDARD.encode(data), "run": run }));
        }
    }
    Ok(())
}

fn pack(list: bool, wanted: Option<&HashSet<String>>) -> Value {
    let mut packing = Packing::new(list, wanted, false);
    packing.models();
    packing.services(&services(&services_path()), home::secret);
    packing.memories();
    packing.servers(&home::read_json(&home::dir().join("mcp.json")).unwrap_or_default());
    packing.plugins(&plugins::root());
    packing.skills(skills::roots());
    packing.defs("command", crate::commands::roots());
    packing.defs("agent", subagents::roots());
    packing.done()
}

// MARK: 放好

/// 这台已经有的
fn have() -> HashSet<String> {
    // 归档了的也算有：忘掉的不再带回来
    let mut have: HashSet<String> =
        memory::book().load().iter().map(|item| memory_key(text(item, "text"), text(item, "project"))).collect();
    let known = home::read_json(&home::dir().join("mcp.json")).unwrap_or_default();
    have.extend(known["mcpServers"].as_object().into_iter().flatten().map(|(name, _)| key(&json!({ "kind": "mcp", "name": name }))));
    let secrets = home::read_json(&home::secrets_path()).unwrap_or_default();
    have.extend(secrets.as_object().into_iter().flatten().map(|(name, _)| format!("secret|{}", name.to_lowercase())));
    // 关着的也算有
    have.extend(plugins::registry(&plugins::root()).iter().map(|plugin| format!("plugin|{}", text(plugin, "name").to_lowercase())));
    for (root, source) in skills::roots() {
        if source != "项目" {
            let folders = crate::import::children(&root).into_iter().filter(|folder| folder.join("SKILL.md").is_file());
            have.extend(folders.map(|folder| format!("skill|{}", file_name(&folder).to_lowercase())));
        }
    }
    for (kind, roots) in [("command", crate::commands::roots()), ("agent", subagents::roots())] {
        for (root, source) in roots {
            if !["项目", "project"].contains(&source) {
                have.extend(subagents::markdown_files(&root).into_iter().map(|(name, _)| format!("{kind}|{}", name.to_lowercase())));
            }
        }
    }
    have
}

/// 这台的这个模型、这个在线服务
#[derive(PartialEq)]
enum Here {
    /// 没有；或者有、但没有能用的密钥（带过来补上）
    Missing,
    Same,
    /// 密钥不一样：这台的 id
    Changed(String),
}

fn here(item: &Value) -> Here {
    if item["kind"] == "service" {
        let same = |entry: &&Value| key(&service_item(entry)) == key(item);
        let secret =
            |entry: &Value| service_secret(entry).map(|name| (text(entry, "id").to_string(), home::secret(&name).unwrap_or_default()));
        return compare(item, services(&services_path()).iter().filter(same).filter_map(secret).collect());
    }
    let config = home::read_json(&home::dir().join("config.json")).unwrap_or_default();
    let same = |engine: &&Value| model_key(text(engine, "baseURL"), text(engine, "model")) == key(item);
    let engines = config["engines"].as_array().into_iter().flatten().filter(same);
    let mut all: Vec<(String, String)> = engines
        .map(|engine| (text(engine, "id").to_string(), home::secret(text(engine, "apiKeySecret").trim()).unwrap_or_default()))
        .collect();
    if same(&&config) {
        all.push((desk::TOP.into(), text(&config, "apiKey").to_string()));
    }
    compare(item, all)
}

/// all 是这台一样的那几个：id、密钥
fn compare(item: &Value, all: Vec<(String, String)>) -> Here {
    // 旧的那头没给指纹：有就行
    let fits = |(id, secret): &(String, String)| {
        item["locked"] != true
            || if secret.is_empty() { *id == desk::TOP } else { item["mark"].is_null() || item["mark"] == mark(item, secret).as_str() }
    };
    if all.iter().any(fits) {
        return Here::Same;
    }
    all.iter().find(|(_, secret)| !secret.is_empty()).map_or(Here::Missing, |(id, _)| Here::Changed(id.clone()))
}

/// 包里有、这台没有的；密钥不一样的另算一类 `key`
pub fn items(bundle: &Value) -> Result<Vec<Value>, String> {
    let all = bundle["items"].as_array().ok_or("这不是 edith --pack 打的包")?;
    let have = have();
    let pick = |item: &Value| {
        let mut item = item.clone();
        if item["kind"] != "model" && item["kind"] != "service" {
            return (!have.contains(&key(&item))).then_some(item);
        }
        let state = here(&item);
        if let Here::Changed(id) = &state {
            item["kind"] = json!("key");
            item["here"] = json!(id);
        }
        (state != Here::Same).then_some(item)
    };
    Ok(all.iter().filter_map(pick).collect())
}

/// 包里有、这台没有的
fn missing(bundle: &Value) -> Result<Value, String> {
    Ok(json!({ "items": items(bundle)?, "failed": bundle["failed"] }))
}

/// 名字、文件里的路径都拼进 ~/.edith 下面：不能跑到外面去
fn inside(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    let plain = path.components().all(|part| matches!(part, Component::Normal(_)));
    if relative.is_empty() || !plain || relative.contains(['\\', ':', '\0']) {
        return Err(format!("名字不对：{relative}"));
    }
    Ok(root.join(path))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let bad = |error: std::io::Error| format!("写不了 {}：{error}", path.display());
    std::fs::create_dir_all(path.parent().unwrap()).map_err(bad)?;
    std::fs::write(path, bytes).map_err(bad)
}

/// 先放到旁边再换名，放到一半不会被当成技能、插件
fn put_folder(root: &Path, name: &str, files: &Value) -> Result<(), String> {
    let to = inside(root, name)?;
    let half = to.with_file_name(format!(".{}-{}", file_name(&to), std::process::id()));
    let all = || {
        for file in files.as_array().ok_or("包里没有它的文件")? {
            let path = inside(&half, text(file, "path"))?;
            write(&path, &STANDARD.decode(text(file, "data")).map_err(|_| "文件坏了")?)?;
            #[cfg(unix)]
            if file["run"] == true {
                let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755));
            }
        }
        std::fs::rename(&half, &to).map_err(|error| format!("放不进 {}：{error}", to.display()))
    };
    let done = all();
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&half);
    }
    done
}

fn put(item: &Value) -> Result<(), String> {
    let (name, data) = (text(item, "name"), &item["data"]);
    match text(item, "kind") {
        "model" => desk::adopt_model(data),
        "service" => adopt_service(item),
        "key" if item["type"].is_string() => {
            let entry = services(&services_path()).into_iter().find(|entry| entry["id"] == item["here"]).ok_or("这个服务已经不在了")?;
            desk::store_secret(&service_secret(&entry).unwrap_or_default(), text(data, "key"))
        }
        "key" => desk::change_key(text(item, "here"), text(data, "key")),
        "secret" => desk::store_secret(name, data.as_str().ok_or("包里没有它的内容")?),
        "mcp" => mcp::save(name, data.clone(), Layer::Global),
        "skill" => put_folder(&home::dir().join("skills"), name, data),
        "plugin" if name.starts_with('.') || name.contains('/') => Err("名字不对".into()),
        "plugin" => {
            put_folder(&plugins::root(), name, &data["files"])?;
            plugins::register(name, &data["about"])
        }
        kind @ ("command" | "agent") => {
            let path = inside(&home::dir().join(format!("{kind}s")), &format!("{name}.md"))?;
            write(&path, data.as_str().ok_or("包里没有它的内容")?.as_bytes())
        }
        other => Err(format!("不认识这一类：{other}")),
    }
}

/// 放进来：各几个，没成的为什么
pub fn unpack(bundle: &Value, source: &str) -> Result<Value, String> {
    let mut counts =
        HashMap::from(["model", "service", "key", "secret", "memory", "mcp", "plugin", "skill", "command", "agent"].map(|kind| (kind, 0)));
    let mut failed: Vec<String> = bundle["failed"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let mut memories = Vec::new();
    // 换密钥要点了名：整包带过来的不动这台的
    let items = items(bundle)?;
    for item in items.iter().filter(|item| item["kind"] != "key" || item["picked"] == true) {
        if item["kind"] == "memory" {
            let kind = text(&item["data"], "kind");
            let project = text(item, "project").to_string();
            // 用户说过的搬过来还是他说的：定过的规矩照样管用
            let source = if item["data"]["said"] == true { "said" } else { source };
            memories.push((text(item, "text").to_string(), kind, project, source.to_string(), item["data"]["pinned"] == true));
            continue;
        }
        match put(item) {
            Ok(()) => *counts.get_mut(text(item, "kind")).unwrap() += 1,
            Err(error) => failed.push(format!("{}：{error}", text(item, "name"))),
        }
    }
    if !memories.is_empty() {
        let count = memories.len();
        match memory::book().add_all(memories) {
            Ok(()) => *counts.get_mut("memory").unwrap() = count,
            Err(error) => failed.push(format!("记忆：{error}")),
        }
    }
    let mut out = json!(counts);
    out["failed"] = json!(failed);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_what_only_works_here() {
        for url in ["https://api.x.com/v1", "http://192.168.1.2:8080/v1", "https://localhost.example.com/v1"] {
            assert!(elsewhere(url), "{url}");
        }
        for url in ["http://127.0.0.1:18555/v1", "http://localhost/v1", "http://[::1]:80/v1", "power://llm", ""] {
            assert!(!elsewhere(url), "{url}");
        }
    }

    #[test]
    fn stays_inside() {
        let root = Path::new("/r");
        assert_eq!(inside(root, "a/b.md").unwrap(), Path::new("/r/a/b.md"));
        for bad in ["", "../a", "a/../../b", "/etc/x", "C:\\x", "a\\b", "."] {
            assert!(inside(root, bad).is_err(), "{bad}");
        }
    }
}
