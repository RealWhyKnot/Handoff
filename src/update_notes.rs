pub const MAX_NOTES_LINES: usize = 10;
pub const MAX_NOTES_CHARS: usize = 600;
pub const ELLIPSIS: char = '\u{2026}';

const MIN_PARTIAL_CHARS: usize = 20;
const MAX_RAW_NOTES_BYTES: usize = 32 * 1024;

#[must_use]
pub fn without_link_markup(text: &str) -> String {
    let (mut output, mut cursor) = (String::with_capacity(text.len()), 0);
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        output.push_str(&text[cursor..start]);
        let trimmed = text[start + 1..].trim_start_matches(char::is_whitespace);
        let after = trimmed
            .strip_prefix('/')
            .map_or(trimmed, |rest| rest.trim_start_matches(char::is_whitespace));
        output.push(if after.starts_with(['a', 'A']) {
            '\u{2039}'
        } else {
            '<'
        });
        cursor = start + 1;
    }
    output.push_str(&text[cursor..]);
    output
}

fn strip_html_comments(text: &str) -> String {
    let (mut output, mut cursor) = (String::with_capacity(text.len()), 0);
    while let Some(offset) = text[cursor..].find("<!--") {
        let start = cursor + offset;
        output.push_str(&text[cursor..start]);
        let Some(end_offset) = text[start + 4..].find("-->") else {
            return output;
        };
        cursor = start + 7 + end_offset;
    }
    output.push_str(&text[cursor..]);
    output
}

fn next_byte_positions(bytes: &[u8], needle: u8) -> Vec<usize> {
    let mut next = vec![usize::MAX; bytes.len() + 1];
    let mut last = usize::MAX;
    for index in (0..bytes.len()).rev() {
        if bytes[index] == needle {
            last = index;
        }
        next[index] = last;
    }
    next
}

fn parse_bracket_paren<'text>(
    text: &'text str,
    start_bracket: usize,
    next_bracket: &[usize],
    next_paren: &[usize],
) -> Option<(usize, &'text str)> {
    let inner = start_bracket + 1;
    let close_bracket = *next_bracket.get(inner)?;
    if close_bracket == usize::MAX {
        return None;
    }
    let paren_inner = text
        .get(close_bracket + 1..)?
        .starts_with('(')
        .then_some(close_bracket + 2)?;
    let close_paren = *next_paren.get(paren_inner)?;
    if close_paren == usize::MAX {
        return None;
    }
    Some((close_paren + 1, &text[inner..close_bracket]))
}

pub(crate) fn strip_markdown_media_and_links(text: &str) -> String {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'[') || !bytes.contains(&b']') || !bytes.contains(&b')') {
        return text.to_owned();
    }
    let next_bracket = next_byte_positions(bytes, b']');
    let next_paren = next_byte_positions(bytes, b')');
    let (mut output, mut cursor) = (String::with_capacity(text.len()), 0);
    while cursor < text.len() {
        let rest = &text[cursor..];
        if rest.starts_with("[![") {
            if let Some((after, _)) =
                parse_bracket_paren(text, cursor + 2, &next_bracket, &next_paren)
                && text[after..].starts_with("](")
            {
                let close = next_paren[after + 2];
                if close != usize::MAX {
                    cursor = close + 1;
                    continue;
                }
            }
        } else if rest.starts_with("![") {
            if let Some((after, _)) =
                parse_bracket_paren(text, cursor + 1, &next_bracket, &next_paren)
            {
                cursor = after;
                continue;
            }
        } else if rest.starts_with('[')
            && let Some((after, label)) =
                parse_bracket_paren(text, cursor, &next_bracket, &next_paren)
            && !label.is_empty()
        {
            output.push_str(label);
            cursor = after;
            continue;
        }
        let next_char = rest.chars().next().unwrap_or_default();
        output.push(next_char);
        cursor += next_char.len_utf8();
    }
    output
}

fn is_known_html_tag(name: &str) -> bool {
    const TAGS: &str = concat!(
        ",a,abbr,b,blockquote,br,code,dd,del,details,div,dl,dt,em,",
        "h1,h2,h3,h4,h5,h6,hr,i,img,ins,kbd,li,ol,p,picture,pre,s,",
        "source,span,strong,sub,summary,sup,table,tbody,td,th,thead,tr,u,ul,video,"
    );
    !name.contains(',') && TAGS.contains(&format!(",{},", name.to_ascii_lowercase()))
}

fn is_known_tag_slice(slice: &str) -> bool {
    let inner = slice.strip_prefix('<').unwrap_or("");
    let after_slash = inner.strip_prefix('/').unwrap_or(inner);
    let name_len = after_slash
        .bytes()
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    let after_name = &after_slash[name_len..];
    name_len > 0
        && is_known_html_tag(&after_slash[..name_len])
        && !after_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
}

pub(crate) fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut open_stack: Vec<usize> = Vec::new();
    for ch in text.chars() {
        match ch {
            '<' => {
                open_stack.push(out.len());
                out.push('<');
            }
            '>' => {
                out.push('>');
                if let Some(lt_pos) = open_stack.pop()
                    && is_known_tag_slice(&out[lt_pos..])
                {
                    out.truncate(lt_pos);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn strip_up_to_three_spaces(raw: &str) -> &str {
    &raw[raw.bytes().take(3).take_while(|byte| *byte == b' ').count()..]
}

fn strip_quotes_and_heading(line: &str) -> &str {
    let mut quoted = strip_up_to_three_spaces(line);
    let mut saw_quote = false;
    while let Some(after_gt) = quoted.strip_prefix('>') {
        saw_quote = true;
        quoted = after_gt.strip_prefix(' ').unwrap_or(after_gt);
    }
    let after_quote = if saw_quote { quoted } else { line };
    let rest = strip_up_to_three_spaces(after_quote);
    let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
    if (1..=6).contains(&hashes) && rest[hashes..].starts_with([' ', '\t']) {
        let trimmed = rest[hashes..].trim_start_matches([' ', '\t']);
        let end_trimmed = trimmed.trim_end();
        let no_closing = end_trimmed.trim_end_matches('#');
        return if no_closing.len() < end_trimmed.len() && no_closing.ends_with([' ', '\t']) {
            no_closing.trim_end()
        } else {
            trimmed
        };
    }
    after_quote
}

fn clean_line(raw: &str) -> String {
    const ESCAPABLE: &str = r"\`*_{}[]()#+.!<>|~-";
    let no_ctrl: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let debolded = strip_quotes_and_heading(&no_ctrl)
        .trim_end()
        .replace("**", "")
        .replace('`', "");
    let mut cleaned = String::with_capacity(debolded.len());
    let mut chars = debolded.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().is_some_and(|next| ESCAPABLE.contains(*next)) {
            cleaned.extend(chars.next());
        } else {
            cleaned.push(ch);
        }
    }
    let leading = cleaned.bytes().take_while(|byte| *byte == b' ').count();
    let rest = &cleaned[leading..];
    if let Some(after_marker) = rest.strip_prefix(['-', '*', '+']) {
        let after_ws = after_marker.trim_start_matches([' ', '\t']);
        if after_marker.is_empty() || after_ws.len() < after_marker.len() {
            let item = after_ws.trim_end();
            return if item.is_empty() {
                String::new()
            } else {
                format!("{}\u{2022} {item}", if leading >= 2 { "  " } else { "" })
            };
        }
    }
    cleaned.trim().to_owned()
}

fn cap_notes(lines: &[String]) -> String {
    let (mut kept, mut used, mut partial, mut cut_short) = (Vec::new(), 0, None, false);
    for line in lines {
        if kept.len() >= MAX_NOTES_LINES {
            cut_short = true;
            break;
        }
        let sep = usize::from(!kept.is_empty());
        let cost = sep + line.chars().count();
        if used + cost + 2 > MAX_NOTES_CHARS {
            let room = MAX_NOTES_CHARS.saturating_sub(used + sep + 1);
            if room >= MIN_PARTIAL_CHARS {
                let cut: String = line.chars().take(room).collect();
                let word = match cut.rsplit_once(' ') {
                    Some((head, _)) if head.chars().count() * 2 >= room => head,
                    _ => cut.as_str(),
                };
                partial = Some(word.trim_end().to_owned());
            }
            cut_short = true;
            break;
        }
        used += cost;
        kept.push(line.clone());
    }
    if let Some(mut line) = partial {
        line.push(ELLIPSIS);
        kept.push(line);
    } else if cut_short {
        kept.truncate(MAX_NOTES_LINES - 1);
        while kept.last().is_some_and(String::is_empty) {
            kept.pop();
        }
        kept.push(ELLIPSIS.to_string());
    }
    kept.join("\n")
}

#[must_use]
pub fn format_release_notes(body: &str) -> Option<String> {
    let trimmed = body.trim();
    let is_placeholder = trimmed
        .strip_prefix("Release ")
        .is_some_and(|rest| !rest.trim().is_empty() && !rest.trim().contains(char::is_whitespace));
    if trimmed.is_empty() || is_placeholder {
        return None;
    }
    let bounded = if body.len() > MAX_RAW_NOTES_BYTES {
        &body[..body.floor_char_boundary(MAX_RAW_NOTES_BYTES)]
    } else {
        body
    };
    let normalized = bounded.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = strip_tags(&strip_markdown_media_and_links(&strip_html_comments(
        &normalized,
    )));
    let mut lines: Vec<String> = Vec::new();
    for raw in stripped.lines() {
        if lines.len() > MAX_NOTES_LINES && lines.last().is_some_and(|line| !line.is_empty()) {
            break;
        }
        let trimmed_raw = raw.trim();
        let unindented = strip_up_to_three_spaces(raw);
        let is_rule = trimmed_raw.len() >= 3
            && trimmed_raw.bytes().next().is_some_and(|byte| {
                matches!(byte, b'-' | b'*' | b'_') && trimmed_raw.bytes().all(|item| item == byte)
            });
        if is_rule || unindented.starts_with("```") || unindented.starts_with("~~~") {
            continue;
        }
        let line = clean_line(raw);
        if !line.is_empty() || lines.last().is_some_and(|prev| !prev.is_empty()) {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    (!lines.is_empty()).then(|| without_link_markup(&cap_notes(&lines)))
}
