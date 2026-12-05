//! Formatting helpers for sizes, dates and durations.

use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};

/// `1234567` -> `1 234 567`
pub fn bytes_exact(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{2009}');
        }
        out.push(ch);
    }
    out
}

/// Human readable size: `12.3 МБ`.
pub fn bytes_human(n: u64) -> String {
    const UNITS_UK: [&str; 6] = ["Б", "КБ", "МБ", "ГБ", "ТБ", "ПБ"];
    const UNITS_EN: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let units = tr!(&UNITS_UK, &UNITS_EN);
    if n < 1024 {
        return format!("{n} {}", units[0]);
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", units[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", units[u])
    } else {
        format!("{v:.2} {}", units[u])
    }
}

pub fn time(t: Option<SystemTime>) -> String {
    match t {
        Some(t) => {
            let dt: DateTime<Local> = t.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => String::new(),
    }
}

pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

pub fn speed(bytes_per_sec: f64) -> String {
    trf!("{:.1} МБ/с", "{:.1} MB/s", bytes_per_sec / (1024.0 * 1024.0))
}

pub fn ratio(packed: u64, unpacked: u64) -> String {
    if unpacked == 0 {
        return "—".into();
    }
    format!("{:.0}%", packed as f64 * 100.0 / unpacked as f64)
}

pub fn crc(c: Option<u32>) -> String {
    c.map(|c| format!("{c:08X}")).unwrap_or_default()
}

/// "N об'єктів" with the Ukrainian plural, or "N items" in English.
pub fn objects(n: usize) -> String {
    if crate::i18n::is_en() {
        return format!("{n} {}", if n == 1 { "item" } else { "items" });
    }
    let word = match (n % 10, n % 100) {
        (1, r) if r != 11 => "об'єкт",
        (2..=4, r) if !(12..=14).contains(&r) => "об'єкти",
        _ => "об'єктів",
    };
    format!("{n} {word}")
}
