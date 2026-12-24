//! 老编码的文字文件：GBK / GB18030、Big5、Shift_JIS、UTF-16、带 BOM 的 UTF-8、西欧的 Windows-1252。
//! 读出来都是正常的字，改完照原来的编码存回去（friday-core 的读、改、搜、数行经 charset::install 用这里的）。
//! 只认存回去一个字节都不差的；认不准的当成不是文字。

use encoding_rs::{BIG5, Encoding, GB18030, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1252};

const BOM: &str = "\u{feff}";
const UTF8_BOM: &str = "UTF-8 BOM";
/// 是 UTF-8，里面坏了几个字节：能看，不能改（一存坏的就变样了）
const BROKEN: &str = "UTF-8（有坏掉的字节）";

pub fn install() {
    friday_core::charset::install(friday_core::charset::Charset { decode, encode });
}

/// 文字和编码名（UTF-8 是 ""）；不是文字、认不准：None
pub fn decode(data: &[u8]) -> Option<(String, &'static str)> {
    for (mark, encoding) in [(&[0xff, 0xfe], UTF_16LE), (&[0xfe, 0xff], UTF_16BE)] {
        if data.starts_with(mark) {
            let text = encoding.decode_without_bom_handling_and_without_replacement(&data[2..])?;
            return Some((text.into_owned(), encoding.name()));
        }
    }
    if let Ok(text) = std::str::from_utf8(data) {
        return Some(text.strip_prefix(BOM).map_or_else(|| (text.into(), ""), |text| (text.into(), UTF8_BOM)));
    }
    if data.contains(&0) {
        return None;
    }
    let (mut good, mut bad) = (0, 0);
    for chunk in data.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    if good > bad * 10 {
        return Some((String::from_utf8_lossy(data).into_owned(), BROKEN));
    }
    let encoding = guess(data)?;
    let text = encoding.decode_without_bom_handling_and_without_replacement(data)?;
    (encoding.encode(&text).0 == data).then(|| (text.into_owned(), encoding.name()))
}

/// 照原来的编码存；里面有它存不下的字就说是哪个
pub fn encode(text: &str, name: &'static str) -> Result<Vec<u8>, String> {
    if name == UTF8_BOM {
        return Ok([BOM.as_bytes(), text.as_bytes()].concat());
    }
    if name == BROKEN {
        return Err("这个文件是 UTF-8，里面有几个坏掉的字节，改了存回去那几个字节就变样了：先用命令把它们处理掉再改".into());
    }
    if let Some(wide) = [UTF_16LE, UTF_16BE].into_iter().find(|encoding| encoding.name() == name) {
        let bytes = |unit: u16| if wide == UTF_16LE { unit.to_le_bytes() } else { unit.to_be_bytes() };
        return Ok(BOM.encode_utf16().chain(text.encode_utf16()).flat_map(bytes).collect());
    }
    let encoding = Encoding::for_label(name.as_bytes()).ok_or_else(|| format!("不认识编码 {name}"))?;
    let (bytes, _, lost) = encoding.encode(text);
    if !lost {
        return Ok(bytes.into_owned());
    }
    let odd = text.chars().find(|c| encoding.encode(c.encode_utf8(&mut [0; 4])).2).unwrap_or('?');
    Err(format!("这个文件是 {name} 编码，存不下「{odd}」：换个写法，或者先用命令把整个文件转成 UTF-8 再改"))
}

/// 命令的输出：不是 UTF-8 的几行按老编码认（正常的行、认不出的照旧）
pub fn output(data: &[u8]) -> String {
    let bad: Vec<u8> =
        data.split_inclusive(|byte| *byte == b'\n').filter(|line| std::str::from_utf8(line).is_err()).collect::<Vec<_>>().concat();
    let Some(encoding) = (!bad.is_empty()).then(|| guess(&bad)).flatten() else { return String::from_utf8_lossy(data).into_owned() };
    let line = |line: &[u8]| match std::str::from_utf8(line) {
        Ok(text) => text.to_string(),
        Err(_) => encoding.decode_without_bom_handling(line).0.into_owned(),
    };
    data.split_inclusive(|byte| *byte == b'\n').map(line).collect()
}

/// 看双字节里有多少落在那种编码的常用字上，最多的那种（一样多的 GBK 在前）；都不像、高位字节又少的是西欧的
fn guess(data: &[u8]) -> Option<&'static Encoding> {
    if data.iter().any(|byte| *byte < 0x20 && !b"\t\n\r\x0c\x1b\x08".contains(byte)) {
        return None;
    }
    let (mut pairs, mut gbk, mut big5, mut sjis, mut kana) = (0, 0, 0, 0, 0);
    let mut at = 0;
    while at < data.len() {
        let (lead, trail) = (data[at], data.get(at + 1).copied().unwrap_or(0));
        if lead < 0x80 {
            at += 1;
            continue;
        }
        at += 2;
        pairs += 1;
        let low = (0x40..=0x7e).contains(&trail);
        gbk += usize::from(matches!(lead, 0xa1..=0xa3 | 0xb0..=0xd7) && trail >= 0xa1);
        big5 += usize::from(matches!(lead, 0xa1..=0xc6) && (low || trail >= 0xa1));
        let is_kana = lead == 0x82 && trail >= 0x9f || lead == 0x83 && matches!(trail, 0x40..=0x96);
        kana += usize::from(is_kana);
        sjis += usize::from(is_kana || matches!(lead, 0x81 | 0x88..=0x97) && trail >= 0x40);
    }
    let most = gbk.max(big5).max(sjis);
    // 常用字占到七成才算
    if most * 10 >= pairs * 7 {
        if gbk == most {
            // 有四字节的是 GB18030；没有的按 GBK 存，免得写进老程序认不得的字
            return Some(if GBK.decode_without_bom_handling_and_without_replacement(data).is_some_and(|text| !GBK.encode(&text).2) {
                GBK
            } else {
                GB18030
            });
        }
        if big5 == most {
            return Some(BIG5);
        }
        if kana > 0 {
            return Some(SHIFT_JIS);
        }
    }
    let high = data.iter().filter(|byte| **byte >= 0x80).count();
    (high * 4 < data.len()).then_some(WINDOWS_1252)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_files_read_right_and_go_back_the_same() {
        let chinese = "// 初始化串口，波特率 9600\nint main() { printf(\"温度过高，请检查传感器\\n\"); }\n";
        let mut cases: Vec<(Vec<u8>, &str, &str)> = [
            (GBK, chinese),
            (GBK, "姓名,部门\r\n张三,研发部\r\n"),
            (GBK, "确定"),
            (GB18030, "生僻的字：𠀀𠀁，其余都是常见的汉字，读出来应该没有问题。"),
            (BIG5, "繁體中文的說明檔案，請先閱讀再安裝。\n設定、檢視、編輯"),
            (SHIFT_JIS, "日本語のテキストファイルです。設定を確認してください。\n"),
            (WINDOWS_1252, "Café déjà vu, naïve résumé — fin\n"),
        ]
        .into_iter()
        .map(|(encoding, text)| (encoding.encode(text).0.into_owned(), text, encoding.name()))
        .collect();
        cases.push((encode(chinese, "UTF-16LE").unwrap(), chinese, "UTF-16LE"));
        cases.push((encode(chinese, "UTF-16BE").unwrap(), chinese, "UTF-16BE"));
        cases.push((encode(chinese, UTF8_BOM).unwrap(), chinese, UTF8_BOM));
        cases.push((chinese.into(), chinese, ""));
        for (bytes, text, name) in cases {
            let (got, encoding) = decode(&bytes).unwrap_or_else(|| panic!("认不出 {name}：{text}"));
            assert_eq!((got.as_str(), encoding), (text, name));
            if !name.is_empty() {
                assert_eq!(encode(&got, encoding).unwrap(), bytes);
            }
        }
        assert!(encode("好 👍", "GBK").unwrap_err().contains("「👍」"));
        // 坏了一个字节的 UTF-8：看得到，不给改
        let broken = [chinese.as_bytes(), b"\xff\n"].concat();
        let (text, name) = decode(&broken).unwrap();
        assert!(text.contains("温度过高") && encode(&text, name).is_err());
        for binary in [&[0xff, 0xfe, 0x00][..], &(0..=255).collect::<Vec<u8>>(), b"\x89PNG\r\n\x1a\n\x00"] {
            assert!(decode(binary).is_none(), "{binary:?}");
        }
        // 命令里混着两种
        let mixed = [&GBK.encode("温度过高\n").0[..], "没问题\n".as_bytes()].concat();
        assert_eq!(output(&mixed), "温度过高\n没问题\n");
    }
}
