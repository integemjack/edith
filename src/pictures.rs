//! 发给模型的图先整理好：接口对图挑得很（多大、多少像素、什么格式），有一张不合它意，整个请求都被打回来——图留在历史里，
//! 这段会话之后每句都失败。所以发之前：照片转正，长边缩到 2000，长截图从上到下切成几张，BMP、动图换成 PNG，坏的换成一句话。
//! 本来就合适的原样发。整理一次几百毫秒，结果记着（请求里反反复复带着它，字节还得一样，不然提示词缓存就没了）。

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::{Engine, prelude::BASE64_STANDARD};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, imageops::FilterType, metadata::Orientation};
use serde_json::{Value, json};

use regex::Regex;

use crate::home;

/// 长边最多多少像素（一次带很多张图时，管得最严的接口就是 2000）
const SIDE: u32 = 2000;
/// 一张编好的最多多大（base64 以后不到 5 MB）
const BYTES: usize = 3_500_000;
/// 原图最多多大
const MOST: u64 = 80 << 20;
/// 长截图最多切几张、相邻的重叠多少（正好切在字中间的，下一张里还有）
const PIECES: u32 = 10;
const OVERLAP: u32 = 60;
/// 记着最近几张整理好的、一共多大（一次最多带的都放得下，不然每发一句都要重做一遍）
const KEPT: u64 = 2 * MANY;
const KEPT_BYTES: u64 = 2 * ALL;
/// 一次请求最多带多少图、一共多大（base64 以后）：再多整个请求会被打回来
const MANY: u64 = 50;
const ALL: u64 = 20 << 20;

#[derive(Clone)]
enum Ready {
    /// 原样发，什么格式
    Same(&'static str),
    Made(Arc<Vec<Value>>),
    /// 发不了，为什么
    Bad(String),
}

/// 一张最多多少字节、长的切不切
type Shape = (usize, bool);
type Stamp = (String, Option<SystemTime>, u64, Shape);
static READY: LazyLock<Mutex<Vec<(Stamp, Ready)>>> = LazyLock::new(Default::default);
/// 整理过的各多大、几张：东西不留了这个也留着
static WEIGHTS: LazyLock<Mutex<HashMap<Stamp, (u64, u64)>>> = LazyLock::new(Default::default);

fn stamp(path: &str, shape: Shape) -> Result<Stamp, String> {
    let meta = std::fs::metadata(path).map_err(|_| "已经不在了".to_string())?;
    Ok((path.to_string(), meta.modified().ok(), meta.len(), shape))
}

/// 这张图在请求里的样子（一张或切开的几张）；发不了的说原因
pub fn parts(path: &str, room: Room) -> Result<Vec<Value>, String> {
    match ready(path, room.shape())? {
        Ready::Same(kind) => Ok(vec![part(kind, &std::fs::read(path).map_err(|error| error.to_string())?)]),
        Ready::Made(parts) => Ok(parts.to_vec()),
        Ready::Bad(why) => Err(why),
    }
}

/// 一次请求里图能占多少（都是 base64 以后的字节）：各家不一样，被打回来时照它说的收紧，记在那个模型上
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Room {
    all: u64,
    many: u64,
    each: u64,
}

const USUAL: Room = Room { all: ALL, many: MANY, each: BYTES as u64 * 4 / 3 };
/// 没说清是图的什么事的，可能只是那一张过不了：过一会儿放开，不连累别的会话
const VAGUE: Duration = Duration::from_secs(600);
static ROOMS: LazyLock<Mutex<HashMap<String, (Room, Option<Instant>)>>> = LazyLock::new(Default::default);

impl Room {
    pub fn of(engine: &str) -> Room {
        match ROOMS.lock().unwrap().get(engine) {
            Some((room, until)) if until.is_none_or(|until| Instant::now() < until) => *room,
            _ => USUAL,
        }
    }

    /// 一张图都收不下
    pub fn none(&self) -> bool {
        self.many == 0
    }

    /// 一张最多多大（没编码前的字节）、长截图切不切（张数管得紧的不切）
    fn shape(&self) -> Shape {
        ((self.each * 3 / 4) as usize, self.many >= u64::from(PIECES))
    }
}

/// 请求带着图被打回来了：是图太多、太大的，收紧（记着）再发。sent：发了哪几张、各多大；body：整个请求多大。认不出是图的事：None
pub fn refused(engine: &str, status: u16, said: &str, sent: &[u64], body: u64) -> Option<String> {
    static ABOUT: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)image|picture|multimodal|data-uri|图").unwrap());
    static COUNT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)at most (\d+) image|up to (\d+) image|maximum allowed:? (\d+)|image number:? (\d+)|max(?:imum)?(?: is| of)? (\d+) image|最多\D{0,8}(\d+) ?张").unwrap()
    });
    static MANY_SAID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)too many images|images? numbers?|number of images|image_count|图片?(数量|张数|过多|太多)").unwrap()
    });
    static EACH: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)data-uri|per image|image (file )?size|image exceeds|单张").unwrap());
    static BIG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{5,}").unwrap());
    if sent.is_empty() || ![400, 413, 422].contains(&status) || !(oversized(status, said) || ABOUT.is_match(said)) {
        return None;
    }
    let (old, count, all, largest) = (Room::of(engine), sent.len() as u64, sent.iter().sum::<u64>(), *sent.iter().max().unwrap());
    // 报错里写的多少字节：比发过去的小的那个
    let limit = |sent: u64| BIG.find_iter(said).filter_map(|n| n.as_str().parse::<u64>().ok()).filter(|n| *n < sent).min();
    let named = COUNT.captures(said).and_then(|found| found.iter().skip(1).flatten().next()?.as_str().parse::<u64>().ok());
    let (mut room, mut until) = (old, None);
    if let Some(many) = named.filter(|many| *many < count) {
        room.many = many;
    } else if MANY_SAID.is_match(said) {
        room.many = count / 2;
    } else if EACH.is_match(said) && !oversized(status, said) && largest > 100_000 {
        room.each = limit(largest).map_or(largest / 2, |most| most / 20 * 19);
    } else if oversized(status, said) {
        room.all = limit(body).map_or(all / 2, |most| most.saturating_sub(body - all) / 20 * 19);
        room.each = old.each.min(room.all / 2);
        if room.each < 50_000 {
            room.many = 0;
        }
    } else {
        // 说是图的事、没说清：先只带最近一张，还不行就不带了
        room.many = u64::from(count > 1);
        until = Some(Instant::now() + VAGUE);
    }
    if room == old {
        return None;
    }
    ROOMS.lock().unwrap().insert(engine.to_string(), (room, until));
    let what = match () {
        _ if room.none() => "图都不带了",
        _ if room.each != old.each => "把图压小了",
        _ => "少带几张图",
    };
    Some(format!("服务收不下这些图，{what}重发"))
}

/// 说的是整个请求太大（字节）
pub fn oversized(status: u16, said: &str) -> bool {
    static SAID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)total message size|request body|request_too_large|request entity|payload too large|请求体").unwrap()
    });
    status == 413 || SAID.is_match(said)
}

/// 一段会话里的图从早到晚排着：从第几张起带上，再早的不带。超了就一次去掉一半，不是每来一张去一张：
/// 前面的变一回，提示词缓存就要重来一回
pub fn first(paths: &[&str], room: Room) -> usize {
    if room.none() {
        return paths.len();
    }
    // 最近几张先整理好、量准；早的用以前量过的，没量过的（刚重启）估一个
    let weights: Vec<(u64, u64)> = paths.iter().enumerate().map(|(at, path)| weight(path, room.shape(), at + 8 >= paths.len())).collect();
    // 本来就带不了几张的，少留一点余地
    let keep = if room.many < 10 { (room.many - 1).max(1) } else { room.many / 2 };
    let (mut from, mut size, mut count) = (0, 0, 0);
    for (at, one) in weights.iter().enumerate() {
        (size, count) = (size + one.0, count + one.1);
        if size > room.all || count > room.many {
            while from < at && (size > room.all / 2 || count > keep) {
                (size, count) = (size - weights[from].0, count - weights[from].1);
                from += 1;
            }
        }
    }
    from
}

/// 整理好以后多大（base64 以后）、几张
fn weight(path: &str, shape: Shape, sure: bool) -> (u64, u64) {
    let Ok(stamp) = stamp(path, shape) else { return (0, 0) };
    if sure {
        let _ = ready(path, shape);
    }
    if let Some(known) = WEIGHTS.lock().unwrap().get(&stamp) {
        return *known;
    }
    let (w, h) = image::image_dimensions(path).unwrap_or((SIDE, SIDE));
    let pieces = if shape.1 && long(w, h) { u64::from(h.div_ceil(SIDE).min(PIECES)) } else { 1 };
    // 压好的一般一个像素不到半个字节
    let shown = u64::from(w.min(SIDE)) * u64::from(h.min(SIDE)) * pieces;
    (stamp.2.min(shown / 2) * 4 / 3, pieces)
}

/// 长截图：整张缩小就看不清字了，要切开
fn long(w: u32, h: u32) -> bool {
    h > SIDE && h >= w * 5 / 2
}

/// 发得了吗（read_file 读图时先问一声）
pub fn check(path: &str) -> Result<(), String> {
    match ready(path, USUAL.shape())? {
        Ready::Bad(why) => Err(why),
        _ => Ok(()),
    }
}

fn part(kind: &str, bytes: &[u8]) -> Value {
    json!({ "type": "image_url", "image_url": { "url": format!("data:{kind};base64,{}", BASE64_STANDARD.encode(bytes)) } })
}

fn weigh(part: &Value) -> u64 {
    part["image_url"]["url"].as_str().map_or(0, |url| url.len() as u64)
}

fn ready(path: &str, shape: Shape) -> Result<Ready, String> {
    let stamp = stamp(path, shape)?;
    if let Some((_, ready)) = READY.lock().unwrap().iter().find(|(known, _)| *known == stamp) {
        return Ok(ready.clone());
    }
    // 坏图让解码的库崩了也只是这张发不了
    let ready =
        home::guarded(|| prepare(path, stamp.2, shape)).unwrap_or_else(|_| Err("图是坏的，打不开".into())).unwrap_or_else(Ready::Bad);
    let made = |ready: &Ready| if let Ready::Made(parts) = ready { parts.iter().map(weigh).sum() } else { 0 };
    let known = match &ready {
        Ready::Same(_) => (stamp.2 * 4 / 3, 1),
        Ready::Made(parts) => (made(&ready), parts.iter().filter(|part| weigh(part) > 0).count() as u64),
        Ready::Bad(_) => (0, 0),
    };
    let mut weights = WEIGHTS.lock().unwrap();
    if weights.len() > 5000 {
        weights.clear();
    }
    weights.insert(stamp.clone(), known);
    drop(weights);
    let mut all = READY.lock().unwrap();
    all.push((stamp, ready.clone()));
    let mut bytes: u64 = all.iter().map(|one| made(&one.1)).sum();
    while all.len() as u64 > KEPT || bytes > KEPT_BYTES && all.len() > 1 {
        bytes -= made(&all.remove(0).1);
    }
    Ok(ready)
}

fn prepare(path: &str, size: u64, (most_bytes, split): Shape) -> Result<Ready, String> {
    if size > MOST {
        return Err("超过 80 MB，太大".into());
    }
    let mut bytes = std::fs::read(path).map_err(|error| format!("读不了：{error}"))?;
    let converted = foreign(&bytes);
    if converted {
        bytes = convert(path)?;
    }
    let reader = ImageReader::new(Cursor::new(&bytes)).with_guessed_format().map_err(|error| error.to_string())?;
    let format = reader.format().ok_or("不是图片，或者这种格式认不了")?;
    let broken = |_| "图是坏的，打不开".to_string();
    let mut decoder = reader.into_decoder().map_err(broken)?;
    let turn = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(broken)?;
    let kind = match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        _ => None,
    };
    let fits = image.width().max(image.height()) <= SIDE && bytes.len() <= most_bytes && turn == Orientation::NoTransforms;
    if let Some(kind) = kind.filter(|_| fits && !converted) {
        return Ok(Ready::Same(kind));
    }
    // 先缩后转：几千万像素的照片转一遍又是一百多兆
    if format == ImageFormat::Jpeg && image.width().max(image.height()) >= SIDE * 2 && image.width().min(image.height()) >= SIDE {
        image = image.thumbnail(SIDE, SIDE);
    }
    image.apply_orientation(turn);
    let (w, h) = (image.width(), image.height());
    if !split || !long(w, h) {
        if w.max(h) > SIDE {
            image = image.resize(SIDE, SIDE, FilterType::Triangle);
        }
        let (kind, bytes) = encode(&image, format, most_bytes)?;
        return Ok(Ready::Made(Arc::new(vec![part(kind, &bytes)])));
    }
    let step = SIDE - OVERLAP;
    let most = step * PIECES + OVERLAP;
    if w > SIDE || h > most {
        image = image.resize(SIDE, most, FilterType::Triangle);
    }
    let (w, h) = (image.width(), image.height());
    let mut parts = Vec::new();
    for top in (0..h.saturating_sub(OVERLAP)).step_by(step as usize) {
        let (kind, bytes) = encode(&image.crop_imm(0, top, w, SIDE.min(h - top)), format, most_bytes)?;
        parts.push(part(kind, &bytes));
    }
    let note = format!("（这张图很长：从上到下切成了 {} 张，相邻的重叠一点）", parts.len());
    parts.push(json!({ "type": "text", "text": note }));
    Ok(Ready::Made(Arc::new(parts)))
}

/// 照片存 JPEG；截图、画的存 PNG（字才清楚），太大才换成 JPEG（透明的地方垫白）
fn encode(image: &DynamicImage, from: ImageFormat, most: usize) -> Result<(&'static str, Vec<u8>), String> {
    let failed = |error: image::ImageError| format!("转不了：{error}");
    if from != ImageFormat::Jpeg {
        let mut png = Cursor::new(Vec::new());
        // 16 位的、别的色彩也换成最普通的
        let plain = if image.color().has_alpha() { DynamicImage::from(image.to_rgba8()) } else { DynamicImage::from(image.to_rgb8()) };
        plain.write_to(&mut png, ImageFormat::Png).map_err(failed)?;
        if png.get_ref().len() <= most / 2 {
            return Ok(("image/png", png.into_inner()));
        }
    }
    let mut rgba = image.to_rgba8();
    for pixel in rgba.pixels_mut() {
        let a = u32::from(pixel[3]);
        for at in 0..3 {
            pixel[at] = ((u32::from(pixel[at]) * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    let mut rgb = DynamicImage::from(DynamicImage::from(rgba).to_rgb8());
    // 压得狠一点还放不下就缩小（一次请求只收两兆的服务）
    let mut quality = 85;
    loop {
        let mut jpeg = Vec::new();
        rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)).map_err(failed)?;
        if jpeg.len() <= most || rgb.width().max(rgb.height()) < 300 {
            return Ok(("image/jpeg", jpeg));
        }
        if quality == 60 {
            rgb = rgb.resize(rgb.width() * 7 / 10, rgb.height() * 7 / 10, FilterType::Triangle);
        }
        quality = 60;
    }
}

/// iPhone 拍的 HEIC、AVIF、TIFF：这里解不了，Mac 上请系统转
fn foreign(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp") || bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")
}

fn convert(path: &str) -> Result<Vec<u8>, String> {
    if !cfg!(target_os = "macos") {
        return Err("HEIC / AVIF / TIFF 格式，这台机器认不了：先转成 JPG 或 PNG".into());
    }
    let made = std::env::temp_dir().join(format!("edith-{}.jpg", uuid::Uuid::new_v4()));
    let run =
        friday_core::launch::output(std::process::Command::new("/usr/bin/sips").args(["-s", "format", "jpeg", path, "--out"]).arg(&made));
    let bytes = std::fs::read(&made).ok().filter(|_| run.is_ok_and(|output| output.status.success()));
    let _ = std::fs::remove_file(&made);
    bytes.ok_or_else(|| "图是坏的，打不开".into())
}

/// 看后缀像不像图
pub fn named(path: &str) -> bool {
    let kinds = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "heic", "heif", "avif", "tif", "tiff"];
    Path::new(path).extension().and_then(|kind| kind.to_str()).is_some_and(|kind| kinds.contains(&kind.to_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_every_service_takes_goes_out() {
        let dir = std::env::temp_dir().join(format!("edith-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let look = |name: &str| -> Vec<(String, u32, u32)> {
            let parts = parts(&at(name), USUAL).unwrap();
            let urls = parts.iter().filter_map(|part| part["image_url"]["url"].as_str());
            urls.map(|url| {
                let (head, data) = url.split_once(";base64,").unwrap();
                let image = image::load_from_memory(&BASE64_STANDARD.decode(data).unwrap()).unwrap();
                (head.replace("data:image/", ""), image.width(), image.height())
            })
            .collect()
        };
        let blank = |w, h| DynamicImage::new_rgb8(w, h);
        blank(300, 200).save(at("a.png")).unwrap();
        assert_eq!(look("a.png"), [("png".into(), 300, 200)]);
        // 后缀写错的照实际的说
        blank(300, 200).save_with_format(at("b.png"), ImageFormat::Jpeg).unwrap();
        assert_eq!(look("b.png"), [("jpeg".into(), 300, 200)]);
        blank(300, 200).save(at("c.bmp")).unwrap();
        blank(4000, 3000).save(at("d.jpg")).unwrap();
        assert_eq!((look("c.bmp"), look("d.jpg")), (vec![("png".into(), 300, 200)], vec![("jpeg".into(), 2000, 1500)]));
        // 横着存、记着要转的照片
        let mut turned = Cursor::new(Vec::new());
        blank(40, 30).write_to(&mut turned, ImageFormat::Jpeg).unwrap();
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        std::fs::write(at("e.jpg"), [&turned.get_ref()[..2], exif, &turned.get_ref()[2..]].concat()).unwrap();
        assert_eq!(look("e.jpg"), [("jpeg".into(), 30, 40)]);
        // 长截图切开，一点不漏
        blank(1000, 5000).save(at("f.png")).unwrap();
        assert_eq!(look("f.png").iter().map(|one| one.2).collect::<Vec<_>>(), [2000, 2000, 1120]);
        blank(100, 60_000).save(at("g.png")).unwrap();
        assert_eq!(look("g.png").len(), 10);
        // 带多少：一张张多起来，超了一次去掉一半，中间不变
        let (small, tall, none) = (at("a.png"), at("g.png"), at("没有的"));
        let from = |path: &str, n: usize| first(&vec![path; n], USUAL);
        assert_eq!([50, 51, 76, 77].map(|n| from(&small, n)), [0, 26, 26, 52]);
        // 长截图切成 10 张
        assert_eq!((0..=8).map(|n| from(&tall, n)).collect::<Vec<_>>(), [0, 0, 0, 0, 0, 0, 4, 4, 4]);
        assert_eq!(from(&none, 100), 0);
        // 被打回来：照它说的收紧，记在那个模型上
        let few = |n: usize, engine: &str| first(&vec![small.as_str(); n], Room::of(engine));
        assert!(refused("a", 400, "At most 1 image(s) may be provided in one request.", &[9; 3], 99).is_some());
        assert_eq!((few(1, "a"), few(3, "a"), few(3, "别的")), (0, 2, 0));
        assert!(refused("a", 400, "bad image", &[9], 99).unwrap().contains("都不带") && few(3, "a") == 3);
        assert!(refused("b", 400, "Too many images in request: 5, maximum allowed: 3.", &[9; 5], 99).is_some());
        assert_eq!((few(3, "b"), few(4, "b")), (0, 2));
        assert!(refused("c", 400, "total message size 5943865 exceeds limit 2097152", &[5_900_000], 5_943_865).is_some());
        let room = Room::of("c");
        assert!(room.all < 2_050_000 - 40_000 && room.each == room.all / 2, "{room:?}");
        assert!(refused("d", 413, "<html>413 Request Entity Too Large</html>", &[900_000; 4], 4_000_000).is_some());
        assert_eq!(Room::of("d").all, 1_800_000);
        assert!(refused("e", 400, "Exceeded limit on max bytes per data-uri item : 1048576'.", &[3_000_000], 3_100_000).is_some());
        assert_eq!(Room::of("e").each, 1_048_576 / 20 * 19);
        // 没说清的过一会儿放开，说清了的一直记着
        for (_, until) in ROOMS.lock().unwrap().values_mut() {
            *until = until.map(|_| Instant::now());
        }
        assert_eq!((Room::of("a"), Room::of("b").many), (USUAL, 3));
        // 不是图的事、没带图
        assert!(refused("f", 400, "Unknown parameter", &[9], 99).is_none() && refused("f", 413, "too large", &[], 99).is_none());
        // 管得紧的压到那么小；只收几张的长截图不切
        let tight = Room { all: 2_000_000, many: 1, each: 200_000 };
        let noise = image::RgbImage::from_fn(2000, 1500, |x, y| image::Rgb([(x * 7919 ^ y * 104_729) as u8, (x ^ y) as u8, (x * y) as u8]));
        noise.save(at("花.png")).unwrap();
        let made = parts(&at("花.png"), tight).unwrap();
        assert!(made.len() == 1 && weigh(&made[0]) <= 200_000, "{}", weigh(&made[0]));
        assert_eq!(parts(&at("f.png"), tight).unwrap().len(), 1);
        // 照大小：3 MB 一张的
        let mut heavy = std::fs::read(at("a.png")).unwrap();
        heavy.resize(3 << 20, 0);
        std::fs::write(at("大的.png"), heavy).unwrap();
        assert_eq!((0..=10).map(|n| from(&at("大的.png"), n)).collect::<Vec<_>>(), [0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 8]);
        std::fs::write(at("h.png"), "<html>404</html>").unwrap();
        std::fs::write(at("i.jpg"), &turned.get_ref()[..turned.get_ref().len() / 2]).unwrap();
        std::fs::write(at("j.png"), "").unwrap();
        for bad in ["h.png", "i.jpg", "j.png", "没有.png"] {
            assert!(parts(&at(bad), USUAL).is_err() && check(&at(bad)).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
