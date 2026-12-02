use crate::console::{char_width, display_width, plural};
use crate::dispatch::hidden_char;

const TAB_STOP: usize = 4;
const BREAK_AFTER: [char; 8] = [' ', '\\', '/', '|', ',', ';', '&', '?'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum More {
    Lines(usize),
    Chars(usize),
}

impl More {
    #[must_use]
    pub fn note(&self) -> String {
        match self {
            More::Lines(count) => format!("... {}", plural(*count, "more line", "more lines")),
            More::Chars(count) => {
                format!(
                    "... {}",
                    plural(*count, "more character", "more characters")
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folded {
    pub rows: Vec<String>,
    pub more: Option<More>,
}

#[must_use]
pub fn clean_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut col = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
                col = 0;
            }
            '\n' | '\u{2028}' | '\u{2029}' | '\u{85}' => {
                lines.push(std::mem::take(&mut current));
                col = 0;
            }
            '\t' => {
                let spaces = TAB_STOP - col % TAB_STOP;
                current.push_str(&" ".repeat(spaces));
                col += spaces;
            }
            '\x1b' => {
                skip_escape(&mut chars);
            }
            character if hidden_char(character) => {}
            character => {
                current.push(character);
                col += char_width(character);
            }
        }
    }
    lines.push(current);

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        let line = line.trim_end().to_string();
        if line.is_empty()
            && out
                .last()
                .is_none_or(|previous: &String| previous.is_empty())
        {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(std::string::String::is_empty) {
        out.pop();
    }
    out
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            for character in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&character) {
                    break;
                }
            }
        }
        Some(']' | 'P' | '_' | '^') => {
            chars.next();
            while let Some(character) = chars.next() {
                if character == '\x07' || character == '\n' {
                    break;
                }
                if character == '\x1b' {
                    if chars.peek() == Some(&'\\') {
                        chars.next();
                    }
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

#[must_use]
pub fn clean_inline(text: &str) -> String {
    clean_lines(text).join(" ")
}

#[must_use]
pub fn wrap(line: &str, first: usize, rest: usize) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut rows = Vec::new();
    let mut start = 0usize;
    let mut limit = first.max(2);
    while start < chars.len() {
        let mut used = 0usize;
        let mut end = start;
        let mut brk = None;
        while end < chars.len() {
            let width = char_width(chars[end]);
            if used + width > limit {
                break;
            }
            used += width;
            end += 1;
            if used * 2 >= limit && BREAK_AFTER.contains(&chars[end - 1]) {
                brk = Some(end);
            }
        }
        if end == start {
            end = start + 1;
        }
        let cut = if end < chars.len() {
            brk.unwrap_or(end)
        } else {
            end
        };
        let row: String = chars[start..cut].iter().collect();
        rows.push(row.trim_end().to_string());
        start = cut;
        while start < chars.len() && chars[start] == ' ' {
            start += 1;
        }
        limit = rest.max(2);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

#[must_use]
pub fn fold(lines: &[String], width: usize, max_rows: usize, hang: usize) -> Folded {
    let width = width.max(4);
    let budget = max_rows.max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut shown_chars = 0usize;
    for (line_index, line) in lines.iter().enumerate() {
        let lead = line.len() - line.trim_start_matches(' ').len();
        let indent = (lead + hang).min(width / 2);
        let pieces = wrap(line, width, width - indent);
        for (piece_index, piece) in pieces.iter().enumerate() {
            if rows.len() == budget {
                let last_row = line_index + 1 == lines.len() && piece_index + 1 == pieces.len();
                if last_row {
                    rows.push(row_text(piece_index, indent, piece));
                    return Folded { rows, more: None };
                }
                let more = if piece_index == 0 || line_index + 1 < lines.len() {
                    More::Lines(lines.len() - line_index)
                } else {
                    More::Chars(line.chars().count().saturating_sub(shown_chars))
                };
                return Folded {
                    rows,
                    more: Some(more),
                };
            }
            if piece_index == 0 {
                shown_chars = 0;
            }
            shown_chars += piece.chars().count();
            rows.push(row_text(piece_index, indent, piece));
        }
    }
    Folded { rows, more: None }
}

fn row_text(index: usize, indent: usize, piece: &str) -> String {
    if index == 0 {
        piece.to_string()
    } else {
        format!("{}{piece}", " ".repeat(indent))
    }
}

#[must_use]
pub fn fits(rows: &[String], width: usize) -> bool {
    rows.iter().all(|row| display_width(row) <= width)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(lines: &[&str]) -> Vec<String> {
        lines.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn line_endings_and_separators_all_split_lines() {
        assert_eq!(
            clean_lines("a\r\nb\rc\u{2028}d\ne"),
            owned(&["a", "b", "c", "d", "e"])
        );
    }

    #[test]
    fn tabs_expand_to_the_next_stop() {
        assert_eq!(clean_lines("\tx"), owned(&["    x"]));
        assert_eq!(clean_lines("ab\tx"), owned(&["ab  x"]));
        assert_eq!(clean_lines("\t\ty"), owned(&["        y"]));
    }

    #[test]
    fn escape_sequences_and_hidden_characters_are_dropped() {
        assert_eq!(clean_lines("\x1b[31mred\x1b[0m"), owned(&["red"]));
        assert_eq!(clean_lines("\x1b]0;title\x07after"), owned(&["after"]));
        assert_eq!(clean_lines("\x1b]8;;http://x\x1b\\link"), owned(&["link"]));
        assert_eq!(
            clean_lines("a\u{7}b\u{8}c\u{202E}d\u{200B}e\u{FEFF}f\u{0}"),
            owned(&["abcdef"])
        );
    }

    #[test]
    fn blank_lines_are_trimmed_and_collapsed() {
        assert_eq!(
            clean_lines("\n\n  \nfirst   \n\n\n\nsecond\n\n"),
            owned(&["first", "", "second"])
        );
        assert_eq!(clean_lines(" \r\n\t\n"), Vec::<String>::new());
    }

    #[test]
    fn inline_text_joins_lines_with_spaces() {
        assert_eq!(clean_inline("one\r\ntwo\tthree"), "one two three");
    }

    #[test]
    fn long_lines_wrap_with_a_hanging_indent() {
        let line = "    foreach ($n in $list) { Write-Output $n.Name; Write-Output $n.Status }";
        let folded = fold(&owned(&[line]), 30, 12, 2);
        assert!(folded.more.is_none());
        assert!(folded.rows.len() > 1);
        assert!(folded.rows[0].starts_with("    foreach"));
        for row in &folded.rows[1..] {
            assert!(row.starts_with("      "));
            assert!(!row.starts_with("       "));
        }
        assert!(fits(&folded.rows, 30));
        let joined: String = folded
            .rows
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, line.trim());
    }

    #[test]
    fn wrapping_prefers_spaces_and_separators() {
        assert_eq!(
            wrap("alpha beta gamma delta", 12, 12),
            owned(&["alpha beta", "gamma delta"])
        );
        assert_eq!(
            wrap(r"C:\Users\ADMIN\Documents\x", 16, 16),
            owned(&[r"C:\Users\ADMIN\", r"Documents\x"])
        );
        assert_eq!(wrap("abcdefghij", 4, 4), owned(&["abcd", "efgh", "ij"]));
        assert_eq!(wrap("", 10, 10), owned(&[""]));
    }

    #[test]
    fn rows_are_capped_with_a_count_of_what_is_left() {
        let lines: Vec<String> = (1..=30).map(|index| format!("line {index}")).collect();
        let folded = fold(&lines, 80, 12, 2);
        assert_eq!(folded.rows.len(), 12);
        assert_eq!(folded.rows[11], "line 12");
        assert_eq!(folded.more, Some(More::Lines(18)));
        assert_eq!(folded.more.unwrap().note(), "... 18 more lines");
        assert_eq!(More::Lines(1).note(), "... 1 more line");
        assert_eq!(More::Chars(1).note(), "... 1 more character");
    }

    #[test]
    fn one_extra_line_is_shown_instead_of_a_note() {
        let lines: Vec<String> = (1..=13).map(|index| format!("line {index}")).collect();
        let folded = fold(&lines, 80, 12, 2);
        assert_eq!(folded.rows.len(), 13);
        assert!(folded.more.is_none());
    }

    #[test]
    fn a_huge_single_line_counts_the_hidden_characters() {
        let line = "a".repeat(10_000);
        let folded = fold(&[line], 50, 12, 2);
        assert_eq!(folded.rows.len(), 12);
        assert!(fits(&folded.rows, 50));
        let shown: usize = folded.rows.iter().map(|row| row.trim().len()).sum();
        assert_eq!(folded.more, Some(More::Chars(10_000 - shown)));
    }

    #[test]
    fn a_cut_line_in_the_middle_counts_as_a_hidden_line() {
        let lines = owned(&["short", &"b".repeat(400), "after"]);
        let folded = fold(&lines, 40, 3, 0);
        assert_eq!(folded.rows.len(), 3);
        assert_eq!(folded.more, Some(More::Lines(2)));
    }

    #[test]
    fn wide_characters_never_overflow_the_row() {
        let text = "网络诊断🚀✅".repeat(20);
        for width in [5, 21, 40, 41] {
            let folded = fold(std::slice::from_ref(&text), width, 100, 0);
            assert!(fits(&folded.rows, width), "width {width}");
            assert!(folded.rows.iter().all(|row| !row.is_empty()));
            let rebuilt: String = folded.rows.concat();
            assert_eq!(rebuilt, text);
        }
    }

    #[test]
    fn a_tiny_width_still_makes_progress() {
        let folded = fold(&["网络".to_string()], 1, 10, 0);
        assert_eq!(folded.rows.concat(), "网络");
    }
}
