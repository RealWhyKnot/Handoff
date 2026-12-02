use super::fs::int_arg;
use super::fs_lines::LINE_SHOW;
use super::fs_lines::MAX_LINES;
use crate::dispatch::Args;

pub(super) fn show(text: &str, at: usize, cut: bool) -> (String, bool) {
    if text.len() <= LINE_SHOW && !cut {
        return (text.to_string(), false);
    }
    let mut start = 0;
    if text.len() > LINE_SHOW && at + 64 > LINE_SHOW {
        start = at.min(text.len()) - (LINE_SHOW / 4).min(at.min(text.len()));
    }
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + LINE_SHOW).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end - start + 6);
    if start > 0 {
        out.push_str("...");
    }
    out.push_str(&text[start..end]);
    if end < text.len() || cut {
        out.push_str("...");
    }
    (out, true)
}

pub(super) fn json_len(text: &str) -> usize {
    let extra: usize = text
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 1,
            0..=0x1f => 5,
            _ => 0,
        })
        .sum();
    text.len() + extra + 3
}

pub(super) fn plural(count: u64, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

pub(super) fn cut_note(count: u64) -> String {
    let kib = LINE_SHOW / 1024;
    if count == 1 {
        format!("1 long line was cut to {kib} KiB")
    } else {
        format!("{count} long lines were cut to {kib} KiB")
    }
}

pub(super) fn line_count_arg(args: &Args) -> u64 {
    let count = int_arg(args, "lines").unwrap_or(80);
    if count <= 0 {
        80
    } else {
        crate::util::positive_u64(count).min(MAX_LINES)
    }
}
