use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[must_use]
pub fn millis_i64(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[must_use]
pub fn count_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

#[must_use]
pub fn count_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

#[must_use]
pub fn size_usize(size: u64) -> usize {
    usize::try_from(size).unwrap_or(usize::MAX)
}

#[must_use]
pub fn positive_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[must_use]
pub fn to_usize(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[must_use]
pub fn unique_id(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{prefix}_{:016x}", hasher.finish())
}

#[must_use]
pub fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => millis_i64(elapsed),
        Err(err) => -millis_i64(err.duration()),
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let doe = shifted.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1)
        .expect("the day of a month is between 1 and 31");
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 })
        .expect("the month of a year is between 1 and 12");
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[must_use]
pub fn format_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

#[must_use]
pub fn format_utc_day(ms: i64) -> String {
    let (year, month, day) = civil_from_days(ms.div_euclid(1000).div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

#[must_use]
pub fn utc_timestamp() -> String {
    format_utc_ms(now_ms())
}

#[must_use]
pub fn utc_day() -> String {
    format_utc_day(now_ms())
}

#[must_use]
pub fn first_non_empty(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .unwrap_or("")
        .to_string()
}

#[must_use]
pub fn env_var(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

#[must_use]
pub fn user_config_dir() -> Option<PathBuf> {
    user_config_dir_from(&env_var)
}

pub fn user_config_dir_from(env: &dyn Fn(&str) -> String) -> Option<PathBuf> {
    if cfg!(windows) {
        let dir = env("APPDATA");
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    let xdg = env("XDG_CONFIG_HOME");
    if !xdg.is_empty() {
        return Some(PathBuf::from(xdg));
    }
    let home = env("HOME");
    (!home.is_empty()).then(|| PathBuf::from(home).join(".config"))
}

#[must_use]
pub fn user_cache_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        let dir = env_var("LOCALAPPDATA");
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    let xdg = env_var("XDG_CACHE_HOME");
    if !xdg.is_empty() {
        return Some(PathBuf::from(xdg));
    }
    let home = env_var("HOME");
    (!home.is_empty()).then(|| PathBuf::from(home).join(".cache"))
}

pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

#[must_use]
pub fn look_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) && std::path::Path::new(name).extension().is_none() {
        let pathext = env_var("PATHEXT");
        let pathext = if pathext.is_empty() {
            ".COM;.EXE;.BAT;.CMD".to_string()
        } else {
            pathext
        };
        pathext
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(std::string::ToString::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for extension in &exts {
            let candidate = dir.join(format!("{name}{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
#[must_use]
pub fn hostname() -> String {
    use windows::Win32::System::WindowsProgramming::GetComputerNameW;
    use windows::core::PWSTR;

    let mut buf = [0u16; 64];
    let mut len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    // SAFETY: buf is a live array and len holds its length in UTF-16 units.
    let ok = unsafe { GetComputerNameW(Some(PWSTR(buf.as_mut_ptr())), &raw mut len) };
    match ok {
        Ok(()) => String::from_utf16_lossy(&buf[..to_usize(len)]),
        Err(_) => env_var("COMPUTERNAME"),
    }
}

#[cfg(not(windows))]
pub fn hostname() -> String {
    let name = env_var("HOSTNAME");
    if name.is_empty() {
        "localhost".to_string()
    } else {
        name
    }
}

#[must_use]
pub fn go_float_string(number: f64) -> String {
    if number == 0.0 {
        return "0".to_string();
    }
    if !number.is_finite() {
        return if number.is_nan() {
            "NaN".to_string()
        } else if number > 0.0 {
            "+Inf".to_string()
        } else {
            "-Inf".to_string()
        };
    }
    let sci = format!("{number:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..6).contains(&exp) {
        return format!("{number}");
    }
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exp.abs())
}

#[must_use]
pub fn go_value_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "<nil>".to_string(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Number(number) if number.is_f64() => {
            go_float_string(number.as_f64().unwrap_or(0.0))
        }
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[must_use]
pub fn go_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            character if u32::from(character) < 0x20 || u32::from(character) == 0x7f => {
                let _ = write!(out, "\\x{:02x}", u32::from(character));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

#[must_use]
pub fn go_json_escape_html(text: &str) -> String {
    text.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

#[must_use]
pub fn go_pretty_json(value: &serde_json::Value) -> String {
    go_json_escape_html(&serde_json::to_string_pretty(value).unwrap_or_default())
}

pub fn parse_go_duration(input: &str) -> Option<std::time::Duration> {
    let mut rest = input;
    let mut negative = false;
    if let Some(tail) = rest.strip_prefix('-') {
        negative = true;
        rest = tail;
    } else if let Some(tail) = rest.strip_prefix('+') {
        rest = tail;
    }
    if rest == "0" {
        return Some(std::time::Duration::ZERO);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: u128 = 0;
    while !rest.is_empty() {
        let int_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        let int_part: u128 = if int_len == 0 {
            0
        } else {
            rest[..int_len].parse().ok()?
        };
        rest = &rest[int_len..];
        let mut fraction_digits = "";
        let mut had_frac = false;
        if let Some(tail) = rest.strip_prefix('.') {
            let fraction_length = tail.bytes().take_while(u8::is_ascii_digit).count();
            fraction_digits = &tail[..fraction_length];
            rest = &tail[fraction_length..];
            had_frac = true;
        }
        if int_len == 0 && !had_frac {
            return None;
        }
        if int_len == 0 && fraction_digits.is_empty() {
            return None;
        }
        let unit_len = rest
            .char_indices()
            .find(|(_, character)| character.is_ascii_digit() || *character == '.')
            .map_or(rest.len(), |(index, _)| index);
        let unit: u128 = match &rest[..unit_len] {
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3600 * 1_000_000_000,
            _ => return None,
        };
        rest = &rest[unit_len..];
        let mut nanos = int_part.checked_mul(unit)?;
        if !fraction_digits.is_empty() {
            let digits = &fraction_digits[..fraction_digits.len().min(18)];
            let frac: u128 = digits.parse().ok()?;
            nanos += frac * unit / 10u128.pow(u32::try_from(digits.len()).ok()?);
        }
        total = total.checked_add(nanos)?;
    }
    if negative {
        return Some(std::time::Duration::ZERO);
    }
    Some(std::time::Duration::from_nanos(u64::try_from(total).ok()?))
}

fn format_fraction(value: u128, prec: u32) -> String {
    let div = 10u128.pow(prec);
    let int = value / div;
    let frac = value % div;
    if frac == 0 {
        return int.to_string();
    }
    let frac = format!("{frac:0width$}", width = to_usize(prec));
    format!("{int}.{}", frac.trim_end_matches('0'))
}

#[must_use]
pub fn go_duration_string(duration: std::time::Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < 1_000_000_000 {
        return if nanos < 1_000 {
            format!("{nanos}ns")
        } else if nanos < 1_000_000 {
            format!("{}\u{b5}s", format_fraction(nanos, 3))
        } else {
            format!("{}ms", format_fraction(nanos, 6))
        };
    }
    let secs = format_fraction(nanos % 60_000_000_000, 9);
    let total_minutes = nanos / 60_000_000_000;
    let mut out = format!("{secs}s");
    if total_minutes > 0 {
        out = format!("{}m{out}", total_minutes % 60);
        if total_minutes >= 60 {
            out = format!("{}h{out}", total_minutes / 60);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_like_the_audit_log_expects() {
        assert_eq!(format_utc_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_utc_ms(1_792_382_498_739), "2026-10-19T04:01:38.739Z");
        assert_eq!(format_utc_day(1_792_382_498_739), "2026-10-19");
        assert_eq!(format_utc_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn go_float_formatting_matches_fmt_v() {
        assert_eq!(go_float_string(3.0), "3");
        assert_eq!(go_float_string(100_000.0), "100000");
        assert_eq!(go_float_string(1_234_567.0), "1.234567e+06");
        assert_eq!(go_float_string(123_456_789.0), "1.23456789e+08");
        assert_eq!(go_float_string(0.0001), "0.0001");
        assert_eq!(go_float_string(0.00001), "1e-05");
        assert_eq!(go_float_string(12.5), "12.5");
        assert_eq!(go_float_string(-5.0), "-5");
        assert_eq!(go_float_string(1e20), "1e+20");
    }

    #[test]
    fn first_non_empty_trims_and_skips_blanks() {
        assert_eq!(first_non_empty(&["", "  ", " x "]), "x");
        assert_eq!(first_non_empty(&["", " "]), "");
    }

    #[test]
    fn go_durations_round_trip_like_the_flag_package() {
        use std::time::Duration;
        assert_eq!(parse_go_duration("60s"), Some(Duration::from_secs(60)));
        assert_eq!(parse_go_duration("1m30s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_go_duration("1.5s"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_go_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_go_duration("0"), Some(Duration::ZERO));
        assert_eq!(parse_go_duration("5"), None);
        assert_eq!(parse_go_duration("abc"), None);
        assert_eq!(parse_go_duration(""), None);
        assert_eq!(go_duration_string(Duration::from_secs(60)), "1m0s");
        assert_eq!(go_duration_string(Duration::from_secs(3600)), "1h0m0s");
        assert_eq!(go_duration_string(Duration::from_millis(1500)), "1.5s");
        assert_eq!(go_duration_string(Duration::from_millis(250)), "250ms");
        assert_eq!(go_duration_string(Duration::ZERO), "0s");
        assert_eq!(go_duration_string(Duration::from_secs(5)), "5s");
    }

    #[test]
    fn go_quote_matches_percent_q() {
        assert_eq!(go_quote("a b"), "\"a b\"");
        assert_eq!(go_quote("C:\\Temp"), "\"C:\\\\Temp\"");
        assert_eq!(go_quote("x\ny"), "\"x\\ny\"");
    }
}
