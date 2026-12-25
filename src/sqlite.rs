//! 只读一张表的 SQLite（Friday 的记忆库；friday.rs）：为这一处带上整个 SQLite 不值得。格式见 sqlite.org/fileformat2.html。
//! 只认 UTF-8 的库；Friday 开着时新写的还在旁边的 -wal 里，一起读。坏了、不认识的读到哪算哪。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value, json};

struct Book {
    data: Vec<u8>,
    size: usize,
    /// 一页里能用的（末尾可能留了几个字节）
    room: usize,
    /// 改过、还在 -wal 里的页
    newer: HashMap<usize, Vec<u8>>,
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte))
}

/// 变长的数：一个字节 7 位，第九个字节 8 位；at 跟着往后走
fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..9 {
        let byte = u64::from(*bytes.get(*at)?);
        *at += 1;
        if i == 8 {
            return Some(value << 8 | byte);
        }
        value = value << 7 | (byte & 0x7f);
        if byte < 0x80 {
            break;
        }
    }
    Some(value)
}

/// -wal 里提交了的页：帧头 24 字节（第几页、提交时库有几页、两个和文件头一样的数），后面是整页
fn journal(path: &Path, size: usize) -> HashMap<usize, Vec<u8>> {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    let log = std::fs::read(name).unwrap_or_default();
    let (mut pages, mut coming) = (HashMap::new(), HashMap::new());
    if log.len() < 32 || log[8..12] != (size as u32).to_be_bytes() {
        return pages;
    }
    for frame in log[32..].chunks_exact(24 + size) {
        if frame[8..16] != log[16..24] {
            break;
        }
        coming.insert(number(&frame[..4]) as usize, frame[24..].to_vec());
        if number(&frame[4..8]) > 0 {
            pages.extend(coming.drain());
        }
    }
    pages
}

impl Book {
    fn open(path: &Path) -> Option<Book> {
        // 先读 -wal：中间被收进库里也不会少
        let head = |data: &[u8]| (data.len() >= 100 && data.starts_with(b"SQLite format 3\0")).then(|| number(&data[16..18]) as usize);
        let size = {
            use std::io::Read;
            let mut first = Vec::new();
            std::fs::File::open(path).ok()?.take(100).read_to_end(&mut first).ok()?;
            Some(head(&first)?).map(|size| if size == 1 { 65536 } else { size }).filter(|size| *size >= 512)?
        };
        let newer = journal(path, size);
        let data = std::fs::read(path).ok()?;
        let spare = usize::from(*data.get(20)?);
        Some(Book { data, size, room: size - spare, newer })
    }

    fn page(&self, number: usize) -> Option<&[u8]> {
        let own = || self.data.get(number.checked_sub(1)?.checked_mul(self.size)?..)?.get(..self.size);
        self.newer.get(&number).map(Vec::as_slice).or_else(own)
    }

    /// 从 root 往下，每一行的内容按先后给 each
    fn walk(&self, root: usize, seen: &mut HashSet<usize>, each: &mut dyn FnMut(Vec<u8>)) -> Option<()> {
        // 坏了的库会绕圈
        let page = self.page(root).filter(|_| seen.len() < 1 << 20 && seen.insert(root))?;
        let start = if root == 1 { 100 } else { 0 };
        let (leaf, count) = (page[start] == 0x0d, number(&page[start + 3..start + 5]) as usize);
        if !leaf && page[start] != 0x05 {
            return None;
        }
        let list = start + if leaf { 8 } else { 12 };
        for i in 0..count {
            let mut at = number(page.get(list + i * 2..list + i * 2 + 2)?) as usize;
            if leaf {
                let length = varint(page, &mut at)? as usize;
                varint(page, &mut at)?;
                each(self.payload(page, at, length)?);
            } else {
                self.walk(number(page.get(at..at + 4)?) as usize, seen, each);
            }
        }
        if !leaf {
            self.walk(number(&page[start + 8..start + 12]) as usize, seen, each);
        }
        Some(())
    }

    /// 放不下的那截在别的页上接着
    fn payload(&self, page: &[u8], at: usize, length: usize) -> Option<Vec<u8>> {
        let most = self.room - 35;
        if length > 64 << 20 {
            return None;
        }
        if length <= most {
            return Some(page.get(at..at + length)?.to_vec());
        }
        let least = (self.room - 12) * 32 / 255 - 23;
        let here = least + (length - least) % (self.room - 4);
        let here = if here <= most { here } else { least };
        let mut all = page.get(at..at + here)?.to_vec();
        let mut next = number(page.get(at + here..at + here + 4)?) as usize;
        while all.len() < length {
            let more = self.page(next)?;
            next = number(&more[..4]) as usize;
            all.extend_from_slice(&more[4..self.room.min(4 + length - all.len())]);
        }
        Some(all)
    }
}

/// 一行：先是各列是什么，再是各列的值
fn columns(row: &[u8]) -> Option<Vec<Value>> {
    let mut at = 0;
    let head = varint(row, &mut at)? as usize;
    let (mut kinds, mut from) = (Vec::new(), head);
    while at < head {
        kinds.push(varint(row, &mut at)?);
    }
    let one = |kind| {
        let size = match kind {
            0 | 8 | 9 => 0,
            1..=4 => kind as usize,
            5 => 6,
            6 | 7 => 8,
            _ => (kind as usize).checked_sub(12)? / 2,
        };
        let bytes = row.get(from..from.checked_add(size)?)?;
        from += size;
        Some(match kind {
            8 | 9 => json!(kind - 8),
            1..=6 => {
                let spare = 64 - size * 8;
                json!((number(bytes) << spare) as i64 >> spare)
            }
            7 => json!(f64::from_bits(number(bytes))),
            _ if kind >= 13 && kind % 2 == 1 => json!(String::from_utf8_lossy(bytes)),
            _ => Value::Null,
        })
    };
    kinds.into_iter().map(one).collect()
}

/// 建表的那句里各列的名字（主键另写的那种不要）
fn names(sql: &str) -> Vec<String> {
    let inside = sql.split_once('(').map_or("", |(_, rest)| rest);
    let (mut all, mut depth, mut start) = (Vec::new(), 0, 0);
    for (i, c) in inside.char_indices() {
        match c {
            '(' => depth += 1,
            ')' | ',' if depth == 0 => {
                let word = inside[start..i].split_whitespace().next().unwrap_or("").trim_matches(['"', '`', '[', ']']);
                all.push(word.to_string());
                start = i + 1;
                if c == ')' {
                    break;
                }
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    all
}

/// 一张表的每一行：列名 → 值
pub fn rows(path: &Path, table: &str) -> Vec<Map<String, Value>> {
    let Some(book) = Book::open(path) else { return Vec::new() };
    let mut about = None;
    book.walk(1, &mut HashSet::new(), &mut |row| {
        // sqlite_schema：type、name、tbl_name、rootpage、sql
        if let Some([kind, name, _, root, sql]) = columns(&row).as_deref()
            && kind == "table"
            && name == table
        {
            about = root.as_u64().zip(sql.as_str().map(names));
        }
    });
    let Some((root, names)) = about else { return Vec::new() };
    let mut all = Vec::new();
    book.walk(root as usize, &mut HashSet::new(), &mut |row| {
        // 后来加的列，老的行里没有
        all.extend(columns(&row).map(|values| names.iter().cloned().zip(values).collect::<Map<_, _>>()));
    });
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tests/friday 里那份（一页 512 字节，80 行分好几页，有一行要接到别的页上，最后几行只在 -wal 里）
    #[test]
    fn reads_a_table() {
        let all = rows(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/friday/memory.db"), "memories");
        assert_eq!(all.len(), 83);
        let of = |id: &str| all.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!((&of("m7")["text"], &of("m7")["pinned"], &of("m7")["project"]), (&json!("第 7 条"), &json!(0), &json!("")));
        assert_eq!((of("m40")["text"].as_str().unwrap().chars().count(), &of("m40")["uses"]), (2000, &json!(-70000)));
        // 改过的按新的，删掉的没有
        assert_eq!((&of("m1")["text"], &of("late")["pinned"]), (&json!("改过的"), &json!(1)));
        assert!(all.iter().all(|row| row["id"] != "m2") && rows(Path::new("没有"), "memories").is_empty());
    }

    #[test]
    fn survives_a_broken_file() {
        let path = std::env::temp_dir().join(format!("edith-sqlite-{}", std::process::id()));
        let whole = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/friday/memory.db")).unwrap();
        for step in 0..200 {
            let mut bytes = whole[..whole.len() - step * 97 % whole.len()].to_vec();
            for at in (100 + step..bytes.len()).step_by(61) {
                bytes[at] = bytes[at].wrapping_mul(31).wrapping_add(step as u8);
            }
            std::fs::write(&path, bytes).unwrap();
            rows(&path, "memories");
        }
        let _ = std::fs::remove_file(&path);
    }
}
