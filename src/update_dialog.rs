use std::ptr;

use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use windows::Win32::Foundation::{HWND, LPARAM, S_OK, WPARAM};
#[cfg(windows)]
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0,
    TD_INFORMATION_ICON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER, TDF_ENABLE_HYPERLINKS,
    TDF_EXPANDED_BY_DEFAULT, TDF_USE_COMMAND_LINKS, TDM_CLICK_BUTTON, TDN_BUTTON_CLICKED,
    TDN_CREATED, TDN_HYPERLINK_CLICKED, TDN_TIMER, TaskDialogIndirect,
};
#[cfg(windows)]
use windows::core::{HRESULT, PCWSTR, w};

use crate::cmd::update::VersionManifest;
use crate::update_state::normalize_version;

pub const TITLE: &str = "Handoff Update";
pub const UPDATE_NOW_BUTTON: i32 = 1001;
pub const LATER_BUTTON: i32 = 1002;
pub const SKIP_VERSION_BUTTON: i32 = 1003;
pub const NOTES_LINK_TEXT: &str = "View full release notes on GitHub";
pub const MAX_NOTES_LINES: usize = 10;
pub const MAX_NOTES_CHARS: usize = 600;
pub const ELLIPSIS: char = '\u{2026}';

const MIN_PARTIAL_CHARS: usize = 20;
#[cfg(windows)]
const MAX_LINK_CHARS: usize = 2048;
#[cfg(windows)]
const SHELL_ERROR_LIMIT: usize = 32;
const RELEASES_PAGE_URL: &str = "https://github.com/RealWhyKnot/Handoff/releases";
const RELEASES_DOWNLOAD_PREFIX: &str = "https://github.com/RealWhyKnot/Handoff/releases/download/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateDecision {
    UpdateNow,
    Later,
    SkipVersion,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestartImpact {
    #[default]
    Idle,
    ActiveSession,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogButton {
    pub id: i32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogCopy {
    pub title: String,
    pub instruction: String,
    pub content: String,
    pub buttons: Vec<DialogButton>,
    pub default_button: i32,
    pub notes: Option<String>,
    pub footer: Option<String>,
}

fn is_tag_segment(segment: &str) -> bool {
    segment.chars().any(|ch| ch.is_ascii_alphanumeric())
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._+-".contains(ch))
}

#[must_use]
pub fn release_tag_url(tag: &str) -> Option<String> {
    is_tag_segment(tag).then(|| format!("{RELEASES_PAGE_URL}/tag/{tag}"))
}

#[must_use]
pub fn is_allowed_release_url(url: &str) -> bool {
    url.strip_prefix(RELEASES_PAGE_URL).is_some_and(|rest| {
        rest.is_empty() || rest.strip_prefix("/tag/").is_some_and(is_tag_segment)
    })
}

#[must_use]
pub fn release_notes_url(manifest: &VersionManifest) -> String {
    let raw = manifest.url.trim();
    if is_allowed_release_url(raw) {
        return raw.to_owned();
    }
    if let Some(after) = raw.strip_prefix(RELEASES_DOWNLOAD_PREFIX)
        && let Some(url) = release_tag_url(after.split_once('/').map_or(after, |(tag, _)| tag))
    {
        return url;
    }
    let version = normalize_version(&manifest.version);
    if !version.is_empty()
        && let Some(url) = release_tag_url(&format!("v{version}"))
    {
        return url;
    }
    RELEASES_PAGE_URL.to_owned()
}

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

fn parse_bracket_paren(text: &str, start_bracket: usize) -> Option<(usize, &str)> {
    let inner = start_bracket + 1;
    let close_bracket = text[inner..].find(']')? + inner;
    let paren_inner = text[close_bracket + 1..]
        .starts_with('(')
        .then_some(close_bracket + 2)?;
    let close_paren = text[paren_inner..].find(')')? + paren_inner;
    Some((close_paren + 1, &text[inner..close_bracket]))
}

fn strip_markdown_media_and_links(text: &str) -> String {
    let (mut output, mut cursor) = (String::with_capacity(text.len()), 0);
    while cursor < text.len() {
        let rest = &text[cursor..];
        if rest.starts_with("[![")
            && let Some((after, _)) = parse_bracket_paren(text, cursor + 2)
            && text[after..].starts_with("](")
            && let Some(close) = text[after + 2..].find(')')
        {
            cursor = after + 3 + close;
        } else if rest.starts_with("![")
            && let Some((after, _)) = parse_bracket_paren(text, cursor + 1)
        {
            cursor = after;
        } else if rest.starts_with('[')
            && let Some((after, label)) = parse_bracket_paren(text, cursor)
            && !label.is_empty()
        {
            output.push_str(label);
            cursor = after;
        } else {
            let next_char = rest.chars().next().unwrap_or_default();
            output.push(next_char);
            cursor += next_char.len_utf8();
        }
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

fn match_html_tag_end(text: &str, lt_pos: usize) -> Option<usize> {
    let after_slash = text[lt_pos + 1..]
        .strip_prefix('/')
        .unwrap_or(&text[lt_pos + 1..]);
    let name_len = after_slash
        .bytes()
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    let after_name = &after_slash[name_len..];
    if name_len == 0
        || !is_known_html_tag(&after_slash[..name_len])
        || after_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    Some((text.len() - after_name.len()) + after_name.find('>')? + 1)
}

fn strip_tags(text: &str) -> String {
    let mut current = text.to_owned();
    loop {
        let (mut next, mut cursor) = (String::with_capacity(current.len()), 0);
        while let Some(offset) = current[cursor..].find('<') {
            let lt_pos = cursor + offset;
            next.push_str(&current[cursor..lt_pos]);
            if let Some(tag_end) = match_html_tag_end(&current, lt_pos) {
                cursor = tag_end;
            } else {
                next.push('<');
                cursor = lt_pos + 1;
            }
        }
        next.push_str(&current[cursor..]);
        if next == current {
            return current;
        }
        current = next;
    }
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
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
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

#[must_use]
pub fn dialog_copy(manifest: &VersionManifest, current: &str, impact: RestartImpact) -> DialogCopy {
    let version = normalize_version(&manifest.version);
    let current = normalize_version(current);
    let restart_note = match impact {
        RestartImpact::Idle => "Installing will restart Handoff.",
        RestartImpact::ActiveSession => {
            "Installing ends this session and restarts Handoff. \
             You'll get a new link when you host again."
        }
    };
    let content = if current.is_empty() {
        restart_note.to_owned()
    } else {
        without_link_markup(&format!("You're running {current}. {restart_note}"))
    };
    let notes_url = release_notes_url(manifest);
    let footer = is_allowed_release_url(&notes_url)
        .then(|| format!("<a href=\"{notes_url}\">{NOTES_LINK_TEXT}</a>"));
    DialogCopy {
        title: TITLE.to_owned(),
        instruction: format!("Handoff {version} is available"),
        content,
        buttons: vec![
            DialogButton {
                id: UPDATE_NOW_BUTTON,
                text: format!("Update now\nDownload and install {version}"),
            },
            DialogButton {
                id: LATER_BUTTON,
                text: "Not now\nAsk again next time Handoff starts".into(),
            },
            DialogButton {
                id: SKIP_VERSION_BUTTON,
                text: "Don't ask again for this version\n\
                       Ask again when a newer release comes out"
                    .into(),
            },
        ],
        default_button: UPDATE_NOW_BUTTON,
        notes: format_release_notes(&manifest.notes),
        footer,
    }
}

#[must_use]
pub fn decision_for(button: i32) -> UpdateDecision {
    match button {
        UPDATE_NOW_BUTTON => UpdateDecision::UpdateNow,
        SKIP_VERSION_BUTTON => UpdateDecision::SkipVersion,
        _ => UpdateDecision::Later,
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
struct CallbackContext<'token> {
    closing: &'token CancellationToken,
}

#[cfg(windows)]
#[must_use]
pub fn ask(
    manifest: &VersionManifest,
    current: &str,
    impact: RestartImpact,
    closing: &CancellationToken,
) -> UpdateDecision {
    if closing.is_cancelled() {
        return UpdateDecision::Later;
    }
    let copy = dialog_copy(manifest, current, impact);
    let notes = copy.notes.as_deref().map(wide);
    let footer = copy.footer.as_deref().map(wide);
    let wptr = |units: &[u16]| PCWSTR::from_raw(units.as_ptr());
    let callback_ctx = CallbackContext { closing };
    let title = wide(&copy.title);
    let instruction = wide(&copy.instruction);
    let content = wide(&copy.content);
    let labels: Vec<Vec<u16>> = copy
        .buttons
        .iter()
        .map(|button| wide(&button.text))
        .collect();
    let buttons: Vec<TASKDIALOG_BUTTON> = copy
        .buttons
        .iter()
        .zip(&labels)
        .map(|(button, label)| TASKDIALOG_BUTTON {
            nButtonID: button.id,
            pszButtonText: wptr(label),
        })
        .collect();
    let base = TDF_USE_COMMAND_LINKS
        | TDF_ALLOW_DIALOG_CANCELLATION
        | TDF_ENABLE_HYPERLINKS
        | TDF_CALLBACK_TIMER;
    let has_notes = notes.is_some();
    let (collapse, expand) = if has_notes {
        (w!("Show what's new"), w!("Hide what's new"))
    } else {
        (PCWSTR::null(), PCWSTR::null())
    };
    let config = TASKDIALOGCONFIG {
        cbSize: u32::try_from(std::mem::size_of::<TASKDIALOGCONFIG>())
            .expect("dialog config struct size fits in u32"),
        dwFlags: if has_notes {
            base | TDF_EXPANDED_BY_DEFAULT
        } else {
            base
        },
        pszWindowTitle: wptr(&title),
        pszMainInstruction: wptr(&instruction),
        pszContent: wptr(&content),
        pszExpandedInformation: notes.as_deref().map_or(PCWSTR::null(), wptr),
        pszCollapsedControlText: collapse,
        pszExpandedControlText: expand,
        pszFooter: footer.as_deref().map_or(PCWSTR::null(), wptr),
        cButtons: u32::try_from(buttons.len()).expect("three command link buttons fit in u32"),
        pButtons: buttons.as_ptr(),
        nDefaultButton: copy.default_button,
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_INFORMATION_ICON,
        },
        pfCallback: Some(dialog_callback),
        lpCallbackData: ptr::from_ref(&callback_ctx)
            .expose_provenance()
            .cast_signed(),
        ..TASKDIALOGCONFIG::default()
    };
    let mut button = 0;
    // SAFETY: config, strings, buttons, context, and button out-pointer outlive the modal call.
    let result =
        unsafe { TaskDialogIndirect(&raw const config, Some(&raw mut button), None, None) };
    if let Err(error) = &result {
        tracing::debug!("could not open the update dialog: {error}");
    }
    if result.is_ok() && !closing.is_cancelled() {
        decision_for(button)
    } else {
        UpdateDecision::Later
    }
}

#[cfg(not(windows))]
#[must_use]
pub fn ask(
    _: &VersionManifest,
    _: &str,
    _: RestartImpact,
    _: &CancellationToken,
) -> UpdateDecision {
    UpdateDecision::Later
}

#[cfg(windows)]
fn open_link(window: HWND, link: *const u16) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    if link.is_null() {
        return;
    }
    let mut units = Vec::new();
    for offset in 0..MAX_LINK_CHARS {
        // SAFETY: TaskDialog passes a NUL-terminated UTF-16 string and reads stop at NUL or cap.
        let unit = unsafe { *link.add(offset) };
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    let Some(url) = (units.len() < MAX_LINK_CHARS)
        .then(|| String::from_utf16(&units).ok())
        .flatten()
        .filter(|candidate| is_allowed_release_url(candidate))
    else {
        return;
    };
    let target = wide(&url);
    let (null, ptr) = (PCWSTR::null(), PCWSTR::from_raw(target.as_ptr()));
    // SAFETY: verb and target are NUL-terminated and live across the synchronous call.
    let res = unsafe { ShellExecuteW(Some(window), w!("open"), ptr, null, null, SW_SHOWNORMAL) };
    if res.0.addr() <= SHELL_ERROR_LIMIT {
        tracing::debug!("could not open release notes URL: code {}", res.0.addr());
    }
}

#[cfg(windows)]
unsafe extern "system" fn dialog_callback(
    window: HWND,
    notification: u32,
    _wparam: WPARAM,
    lparam: LPARAM,
    callback_data: isize,
) -> HRESULT {
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    // SAFETY: TaskDialogIndirect passes back the live context pointer from ask().
    let callback_ctx = unsafe {
        &*ptr::with_exposed_provenance::<CallbackContext<'_>>(callback_data.cast_unsigned())
    };
    match TASKDIALOG_NOTIFICATIONS(notification.cast_signed()) {
        TDN_CREATED => {
            let owner = crate::dialog_owner::attach_to_console(window);
            tracing::debug!("update dialog owner: {owner:?}");
        }
        TDN_TIMER if callback_ctx.closing.is_cancelled() => {
            let later = usize::try_from(LATER_BUTTON).expect("later button ID fits in usize");
            let msg = u32::try_from(TDM_CLICK_BUTTON.0).expect("task dialog message fits in u32");
            // SAFETY: window is the active task dialog and TDM_CLICK_BUTTON takes a scalar ID.
            unsafe { SendMessageW(window, msg, Some(WPARAM(later)), Some(LPARAM(0))) };
        }
        TDN_BUTTON_CLICKED => crate::dialog_owner::detach(window),
        TDN_HYPERLINK_CLICKED => {
            open_link(
                window,
                ptr::with_exposed_provenance(lparam.0.cast_unsigned()),
            );
        }
        _ => {}
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_url_allowlist_accepts_only_handoff_releases() {
        assert!(is_allowed_release_url(
            "https://github.com/RealWhyKnot/Handoff/releases"
        ));
        assert!(is_allowed_release_url(
            "https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.8.19.0"
        ));
        assert!(is_allowed_release_url(
            "https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.12.2.0-ABCD"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/RealWhyKnot/Handoff/releases/download/v2026.8.19.0/handoff.exe"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/RealWhyKnot/Handoff/releases/tag/v1/extra"
        ));
        assert!(!is_allowed_release_url("https://evil.example/phish"));
    }

    #[test]
    fn release_notes_url_derives_tag_page_from_download_url_or_version() {
        let from_download = VersionManifest {
            version: "2026.8.19.0".to_owned(),
            sha256: "abc".to_owned(),
            notes: String::new(),
            url:
                "https://github.com/RealWhyKnot/Handoff/releases/download/v2026.8.19.0/handoff.exe"
                    .to_owned(),
        };
        assert_eq!(
            release_notes_url(&from_download),
            "https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.8.19.0"
        );

        let from_version = VersionManifest {
            version: "2026.8.20.0".to_owned(),
            sha256: "abc".to_owned(),
            notes: String::new(),
            url: "https://custom.example/handoff.exe".to_owned(),
        };
        assert_eq!(
            release_notes_url(&from_version),
            "https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.8.20.0"
        );
    }

    #[test]
    fn format_release_notes_ignores_empty_and_bare_placeholder() {
        assert_eq!(format_release_notes(""), None);
        assert_eq!(format_release_notes("   \n  "), None);
        assert_eq!(format_release_notes("Release v2026.8.19.0"), None);
        assert_eq!(format_release_notes("Release 2026.8.19.0"), None);
    }

    #[test]
    fn format_release_notes_sanitizes_markdown_html_and_anchors() {
        let raw = concat!(
            "<!-- hidden -->\n",
            "## Highlights ##\n\n",
            "- **Fixed** [link](https://bad.test) & <a href=\"https://x\">click</a>\n",
            "  - nested `code` \\*escaped\\*\n",
            "[![badge](https://img)](https://target)\n",
            "![pic](https://img)\n",
            "---\n",
            "```\ncode fence\n```\n",
            "> quoted line\n",
            "<script>kept_text</script><b>bold</b><<a>x> < a> <a unclosed",
        );
        let formatted = format_release_notes(raw).unwrap();
        assert!(formatted.contains("Highlights"), "{formatted}");
        assert!(
            formatted.contains("\u{2022} Fixed link & click"),
            "{formatted}"
        );
        assert!(
            formatted.contains("  \u{2022} nested code *escaped*"),
            "{formatted}"
        );
        assert!(formatted.contains("quoted line"), "{formatted}");
        assert!(formatted.contains("\u{2039} a>"), "{formatted}");
        assert!(formatted.contains("\u{2039}a unclosed"), "{formatted}");
        assert!(!formatted.contains("hidden"), "{formatted}");
        assert!(!formatted.contains("badge"), "{formatted}");
        assert!(!formatted.contains("pic"), "{formatted}");
        assert!(!formatted.contains("<b>"), "{formatted}");
        assert!(!formatted.contains("<a"), "{formatted}");
        assert!(!formatted.contains("---"), "{formatted}");
        assert!(!formatted.contains("```"), "{formatted}");
    }

    #[test]
    fn format_release_notes_caps_lines_and_chars() {
        let many_lines = (1..=15)
            .map(|index| format!("- Item {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped_lines = format_release_notes(&many_lines).unwrap();
        assert_eq!(capped_lines.lines().count(), MAX_NOTES_LINES);
        assert!(capped_lines.ends_with(ELLIPSIS));

        let long_text = vec!["word"; 250].join(" ");
        let capped_chars = format_release_notes(&long_text).unwrap();
        assert!(capped_chars.chars().count() <= MAX_NOTES_CHARS);
        assert!(capped_chars.ends_with(ELLIPSIS));
    }

    #[test]
    fn dialog_copy_matches_handoff_text_and_buttons() {
        let manifest = VersionManifest {
            version: "2026.8.19.0".to_owned(),
            sha256: "abc".to_owned(),
            notes: "- Faster startup".to_owned(),
            url: "https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.8.19.0".to_owned(),
        };
        let copy = dialog_copy(&manifest, "2026.8.18.0", RestartImpact::Idle);
        assert_eq!(copy.title, "Handoff Update");
        assert_eq!(copy.instruction, "Handoff 2026.8.19.0 is available");
        assert_eq!(
            copy.content,
            "You're running 2026.8.18.0. Installing will restart Handoff."
        );
        assert_eq!(copy.default_button, UPDATE_NOW_BUTTON);
        assert_eq!(copy.buttons.len(), 3);
        assert_eq!(
            copy.buttons[0].text,
            "Update now\nDownload and install 2026.8.19.0"
        );
        assert_eq!(
            copy.buttons[1].text,
            "Not now\nAsk again next time Handoff starts"
        );
        assert_eq!(
            copy.buttons[2].text,
            "Don't ask again for this version\nAsk again when a newer release comes out"
        );
        assert_eq!(copy.notes.as_deref(), Some("\u{2022} Faster startup"));
        assert_eq!(
            copy.footer.as_deref(),
            Some(concat!(
                "<a href=\"https://github.com/RealWhyKnot/Handoff/releases/tag/v2026.8.19.0\">",
                "View full release notes on GitHub</a>",
            ))
        );
    }

    #[test]
    fn dialog_copy_reflects_restart_impact_and_empty_current() {
        let manifest = VersionManifest {
            version: "2026.8.19.0".to_owned(),
            sha256: "abc".to_owned(),
            notes: String::new(),
            url: String::new(),
        };
        assert_eq!(
            dialog_copy(&manifest, "", RestartImpact::Idle).content,
            "Installing will restart Handoff."
        );
        assert_eq!(
            dialog_copy(&manifest, "2026.8.18.0", RestartImpact::ActiveSession).content,
            "You're running 2026.8.18.0. \
             Installing ends this session and restarts Handoff. \
             You'll get a new link when you host again."
        );
        assert_eq!(
            dialog_copy(&manifest, "", RestartImpact::ActiveSession).content,
            "Installing ends this session and restarts Handoff. \
             You'll get a new link when you host again."
        );
    }

    #[test]
    fn dialog_copy_escapes_anchor_markup_in_current_version() {
        let manifest = VersionManifest {
            version: "2026.8.19.0".to_owned(),
            sha256: "abc".to_owned(),
            notes: String::new(),
            url: String::new(),
        };
        let copy = dialog_copy(&manifest, "<a href=\"x\">1.0.0.0</a>", RestartImpact::Idle);
        assert!(!copy.content.contains("<a"));
        assert!(!copy.content.contains("</a"));
        assert_eq!(copy.notes, None);
    }

    #[test]
    fn decision_for_maps_buttons_with_later_fallback() {
        assert_eq!(decision_for(UPDATE_NOW_BUTTON), UpdateDecision::UpdateNow);
        assert_eq!(
            decision_for(SKIP_VERSION_BUTTON),
            UpdateDecision::SkipVersion
        );
        assert_eq!(decision_for(LATER_BUTTON), UpdateDecision::Later);
        assert_eq!(decision_for(2), UpdateDecision::Later);
    }
}
