//! 发给模型的图先整理好：接口对图挑得很（多大、多少像素、什么格式），有一张不合它意，整个请求都被打回来——图留在历史里，
//! 这段会话之后每句都失败。所以发之前：照片转正，长边缩到 2000，长截图从上到下切成几张，BMP、动图换成 PNG，坏的换成一句话。
//! 本来就合适的原样发。整理一次几百毫秒，结果记着（请求里反反复复带着它，字节还得一样，不然提示词缓存就没了）。

use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use base64::{Engine, prelude::BASE64_STANDARD};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, imageops::FilterType, metadata::Orientation};
use serde_json::{Value, json};

/// 长边最多多少像素（一次带很多张图时，管得最严的接口就是 2000）
const SIDE: u32 = 2000;
/// 一张编好的最多多大（base64 以后不到 5 MB）
const BYTES: usize = 3_500_000;
/// 原图最多多大
const MOST: u64 = 80 << 20;
/// 长截图最多切几张、相邻的重叠多少（正好切在字中间的，下一张里还有）
const PIECES: u32 = 10;
const OVERLAP: u32 = 60;
/// 记着最近几张整理好的
const KEPT: usize = 24;

#[derive(Clone)]
enum Ready {
    /// 原样发，什么格式
    Same(&'static str),
    Made(Arc<Vec<Value>>),
    /// 发不了，为什么
    Bad(String),
}

type Stamp = (String, Option<SystemTime>, u64);
static READY: LazyLock<Mutex<Vec<(Stamp, Ready)>>> = LazyLock::new(Default::default);

/// 这张图在请求里的样子（一张或切开的几张）；发不了的说原因
pub fn parts(path: &str) -> Result<Vec<Value>, String> {
    match ready(path)? {
        Ready::Same(kind) => Ok(vec![part(kind, &std::fs::read(path).map_err(|error| error.to_string())?)]),
        Ready::Made(parts) => Ok(parts.to_vec()),
        Ready::Bad(why) => Err(why),
    }
}

/// 发得了吗（read_file 读图时先问一声）
pub fn check(path: &str) -> Result<(), String> {
    match ready(path)? {
        Ready::Bad(why) => Err(why),
        _ => Ok(()),
    }
}

fn part(kind: &str, bytes: &[u8]) -> Value {
    json!({ "type": "image_url", "image_url": { "url": format!("data:{kind};base64,{}", BASE64_STANDARD.encode(bytes)) } })
}

fn ready(path: &str) -> Result<Ready, String> {
    let meta = std::fs::metadata(path).map_err(|_| "已经不在了".to_string())?;
    let stamp = (path.to_string(), meta.modified().ok(), meta.len());
    if let Some((_, ready)) = READY.lock().unwrap().iter().find(|(known, _)| *known == stamp) {
        return Ok(ready.clone());
    }
    // 坏图让解码的库崩了也只是这张发不了
    let here = || std::panic::catch_unwind(|| prepare(path, meta.len())).unwrap_or_else(|_| Err("图是坏的，打不开".into()));
    let ready = elsewhere(path).unwrap_or_else(|| here().unwrap_or_else(Ready::Bad));
    let mut all = READY.lock().unwrap();
    if all.len() >= KEPT {
        all.remove(0);
    }
    all.push((stamp, ready.clone()));
    Ok(ready)
}

/// 多少像素起交给子进程：解一张几千万像素的照片要几百兆，分配器用完自己留着，而大脑一开就是好几天
const HEAVY: u64 = 4_000_000;

/// `edith --picture <文件>`：整理一张，结果写到标准输出
pub fn main(path: &str) {
    let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
    println!(
        "{}",
        match prepare(path, size).unwrap_or_else(Ready::Bad) {
            Ready::Same(kind) => json!({ "same": kind }),
            Ready::Made(parts) => json!({ "parts": *parts }),
            Ready::Bad(why) => json!({ "bad": why }),
        }
    );
}

/// 大图、要请系统转的：另起一个自己来做。小的、起不来的（测试里）：None，就在这里做
fn elsewhere(path: &str) -> Option<Ready> {
    let small = image::image_dimensions(path).is_ok_and(|(w, h)| u64::from(w) * u64::from(h) < HEAVY);
    if small || cfg!(test) {
        return None;
    }
    let output = std::process::Command::new(std::env::current_exe().ok()?)
        .args(["--picture", path])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return Some(Ready::Bad("图是坏的，打不开".into()));
    }
    let mut made: Value = serde_json::from_slice(&output.stdout).ok()?;
    Some(match made["parts"].take() {
        Value::Array(parts) => Ready::Made(Arc::new(parts)),
        _ if made["same"] == "image/png" => Ready::Same("image/png"),
        _ if made["same"] == "image/jpeg" => Ready::Same("image/jpeg"),
        _ => Ready::Bad(made["bad"].as_str()?.into()),
    })
}

fn prepare(path: &str, size: u64) -> Result<Ready, String> {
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
    let fits = image.width().max(image.height()) <= SIDE && bytes.len() <= BYTES && turn == Orientation::NoTransforms;
    if let Some(kind) = kind.filter(|_| fits && !converted) {
        return Ok(Ready::Same(kind));
    }
    // 先缩后转：几千万像素的照片转一遍又是一百多兆
    if format == ImageFormat::Jpeg && image.width().max(image.height()) >= SIDE * 2 && image.width().min(image.height()) >= SIDE {
        image = image.thumbnail(SIDE, SIDE);
    }
    image.apply_orientation(turn);
    let (w, h) = (image.width(), image.height());
    if h <= SIDE || h < w * 5 / 2 {
        if w.max(h) > SIDE {
            image = image.resize(SIDE, SIDE, FilterType::Triangle);
        }
        let (kind, bytes) = encode(&image, format)?;
        return Ok(Ready::Made(Arc::new(vec![part(kind, &bytes)])));
    }
    // 长截图：整张缩小就看不清字了
    let step = SIDE - OVERLAP;
    let most = step * PIECES + OVERLAP;
    if w > SIDE || h > most {
        image = image.resize(SIDE, most, FilterType::Triangle);
    }
    let (w, h) = (image.width(), image.height());
    let mut parts = Vec::new();
    for top in (0..h.saturating_sub(OVERLAP)).step_by(step as usize) {
        let (kind, bytes) = encode(&image.crop_imm(0, top, w, SIDE.min(h - top)), format)?;
        parts.push(part(kind, &bytes));
    }
    let note = format!("（这张图很长：从上到下切成了 {} 张，相邻的重叠一点）", parts.len());
    parts.push(json!({ "type": "text", "text": note }));
    Ok(Ready::Made(Arc::new(parts)))
}

/// 照片存 JPEG；截图、画的存 PNG（字才清楚），太大才换成 JPEG（透明的地方垫白）
fn encode(image: &DynamicImage, from: ImageFormat) -> Result<(&'static str, Vec<u8>), String> {
    let failed = |error: image::ImageError| format!("转不了：{error}");
    if from != ImageFormat::Jpeg {
        let mut png = Cursor::new(Vec::new());
        // 16 位的、别的色彩也换成最普通的
        let plain = if image.color().has_alpha() { DynamicImage::from(image.to_rgba8()) } else { DynamicImage::from(image.to_rgb8()) };
        plain.write_to(&mut png, ImageFormat::Png).map_err(failed)?;
        if png.get_ref().len() <= BYTES / 2 {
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
    let rgb = DynamicImage::from(rgba).to_rgb8();
    for quality in [85, 60] {
        let mut jpeg = Vec::new();
        rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)).map_err(failed)?;
        if jpeg.len() <= BYTES || quality == 60 {
            return Ok(("image/jpeg", jpeg));
        }
    }
    unreachable!()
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
    let run = std::process::Command::new("/usr/bin/sips").args(["-s", "format", "jpeg", path, "--out"]).arg(&made).output();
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
            let parts = parts(&at(name)).unwrap();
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
        std::fs::write(at("h.png"), "<html>404</html>").unwrap();
        std::fs::write(at("i.jpg"), &turned.get_ref()[..turned.get_ref().len() / 2]).unwrap();
        std::fs::write(at("j.png"), "").unwrap();
        for bad in ["h.png", "i.jpg", "j.png", "没有.png"] {
            assert!(parts(&at(bad)).is_err() && check(&at(bad)).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
