use super::fs::err;
use crate::dispatch::HandlerError;

fn is_slash(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

pub(crate) fn volume_len(path: &str) -> usize {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len < 2 {
        return 0;
    }
    if bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return 2;
    }
    if len >= 5
        && is_slash(bytes[0])
        && is_slash(bytes[1])
        && !is_slash(bytes[2])
        && bytes[2] != b'.'
    {
        let mut index = 3;
        while index < len - 1 {
            if is_slash(bytes[index]) {
                index += 1;
                if !is_slash(bytes[index]) {
                    if bytes[index] == b'.' {
                        break;
                    }
                    while index < len {
                        if is_slash(bytes[index]) {
                            break;
                        }
                        index += 1;
                    }
                    return index;
                }
                break;
            }
            index += 1;
        }
    }
    0
}

pub(crate) fn go_clean(original: &str) -> String {
    if original.is_empty() {
        return ".".to_string();
    }
    let vol_len = volume_len(original);
    let vol = &original[..vol_len];
    let path = &original[vol_len..];
    if path.is_empty() {
        let bytes = original.as_bytes();
        if vol_len > 1 && is_slash(bytes[0]) && is_slash(bytes[1]) {
            return original.replace('/', "\\");
        }
        return format!("{original}.");
    }
    let rooted = is_slash(path.as_bytes()[0]);
    let mut parts: Vec<&str> = Vec::new();
    for el in path.split(['/', '\\']) {
        match el {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = vol.replace('/', "\\");
    if rooted {
        out.push('\\');
    }
    if parts.is_empty() && !rooted {
        out.push('.');
    }
    out.push_str(&parts.join("\\"));
    out
}

const DEVICE_NAMES: [&str; 8] = [
    "con", "prn", "aux", "nul", "conin$", "conout$", "clock$", "config$",
];

fn is_device_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ')
        .to_lowercase();
    if DEVICE_NAMES.contains(&stem.as_str()) {
        return true;
    }
    let mut chars = stem.chars();
    let head: String = chars.by_ref().take(3).collect();
    let tail: Vec<char> = chars.collect();
    (head == "com" || head == "lpt")
        && tail.len() == 1
        && (tail[0].is_ascii_digit() || matches!(tail[0], '\u{b9}' | '\u{b2}' | '\u{b3}'))
}

pub(crate) fn local_path(kind: &str, raw: &str) -> Result<String, HandlerError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(err(format!("{kind}: 'path' is required")));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && is_slash(bytes[0]) && is_slash(bytes[1]) {
        return Err(err(format!(
            "{kind}: network and device paths are not allowed"
        )));
    }
    if !(bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && is_slash(bytes[2]))
    {
        return Err(err(format!(
            "{kind}: path must be absolute, like C:\\folder"
        )));
    }
    let path = go_clean(raw);
    let rest = &path[2..];
    if rest.contains(':') {
        return Err(err(format!(
            "{kind}: ':' is only allowed after the drive letter"
        )));
    }
    if let Some(dev) = rest.split('\\').find(|segment| is_device_name(segment)) {
        return Err(err(format!("{kind}: {dev} is a reserved device name")));
    }
    Ok(path)
}

pub(crate) fn go_base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let mut trimmed = path;
    while trimmed
        .as_bytes()
        .last()
        .is_some_and(|byte| is_slash(*byte))
    {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    trimmed = &trimmed[volume_len(trimmed)..];
    if let Some(index) = trimmed.rfind(['/', '\\']) {
        trimmed = &trimmed[index + 1..];
    }
    if trimmed.is_empty() {
        return "\\".to_string();
    }
    trimmed.to_string()
}

pub(super) fn os_basename(name: &str) -> String {
    let mut trimmed = name;
    while trimmed.len() > 1
        && trimmed
            .as_bytes()
            .last()
            .is_some_and(|byte| is_slash(*byte))
    {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' {
        return ".".to_string();
    }
    if bytes.len() > 2 && bytes[1] == b':' {
        trimmed = &trimmed[2..];
    }
    match trimmed.rfind(['/', '\\']) {
        Some(index) => trimmed[index + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

pub(crate) fn go_join(parent: &str, name: &str) -> String {
    go_clean(&format!("{parent}\\{name}"))
}
