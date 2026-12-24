//! 用户那边的时区：桌面客户端握手时说（`utcOffset`），和这台机器不一样才记进 `~/.edith/utc-offset`（分钟）。
//! 大脑和 edith-friday（定时任务、助手的免打扰）写给人看、按钟点算的都照它；这台机器上跑的命令、日志还是机器自己的时区。

use friday_core::clock;

use crate::home;

fn path() -> std::path::PathBuf {
    home::dir().join("utc-offset")
}

/// 启动时读上次记的
pub fn load() {
    clock::set(std::fs::read_to_string(path()).ok().and_then(|text| text.trim().parse().ok()));
}

/// 客户端说它那边比 UTC 快几分钟。最后连上的说了算
pub fn told(minutes: i64) {
    let here = i64::from(chrono::Local::now().offset().local_minus_utc() / 60);
    let minutes = i32::try_from(minutes).ok().filter(|minutes| i64::from(*minutes) != here && minutes.abs() <= 14 * 60);
    let saved = match minutes {
        Some(minutes) => home::write_json(&path(), &serde_json::json!(minutes)),
        None => match std::fs::remove_file(path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        },
    };
    if let Err(error) = saved {
        eprintln!("记不下用户那边的时区：{error}");
    }
    clock::set(minutes);
}

/// 「2026年12月24日 星期四 20:27」；和这台机器不一样时带上机器的
pub fn said() -> String {
    let now = clock::now();
    let there = clock::elsewhere().map(|_| {
        let here = chrono::Local::now();
        format!("，用户那边的时间；这台机器是 {}，UTC{}", here.format("%-m月%-d日 %H:%M"), here.format("%:z"))
    });
    format!("{} {} {}{}", now.format("%Y年%-m月%-d日"), weekday(&now), now.format("%H:%M"), there.unwrap_or_default())
}

/// 星期几（中文）
pub fn weekday(time: &impl chrono::Datelike) -> &'static str {
    ["星期一", "星期二", "星期三", "星期四", "星期五", "星期六", "星期日"][time.weekday().num_days_from_monday() as usize]
}
