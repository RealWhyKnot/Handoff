use super::dialog::BOX_ROWS_MAX;
use super::dialog::BOX_ROWS_MIN;
use super::dialog::BS_DEFPUSHBUTTON;
use super::dialog::ES_MULTILINE;
use super::dialog::ES_READONLY;
use super::dialog::ID_DETAIL;
use super::dialog::ID_GRANT;
use super::dialog::ID_NO;
use super::dialog::ID_ONCE;
use super::dialog::SS_NOPREFIX;
use super::dialog_proc::Child;
use super::dialog_proc::Role;
use super::dialog_proc::label;
use super::{Request, countdown_text, prompt_parts};
use crate::ui_tokens::{self, BODY_FONT, HEADING_FONT, MONO_FONT};
use std::time::Duration;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DT_CALCRECT, DT_EDITCONTROL, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK,
    DeleteObject, DrawTextW, GetDC, GetDeviceCaps, HFONT, HGDIOBJ, LOGFONTW, LOGPIXELSY, ReleaseDC,
    SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, GetSystemMetrics, NONCLIENTMETRICSW, SM_CYEDGE, SPI_GETNONCLIENTMETRICS,
    SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW, WINDOW_STYLE,
    WS_CAPTION, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
    WS_VSCROLL,
};
use windows::core::w;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

#[must_use]
pub fn work_area() -> Area {
    let mut bounds = RECT::default();
    // SAFETY: bounds is a live RECT, the type SPI_GETWORKAREA fills in.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(std::ptr::from_mut(&mut bounds).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    Area {
        left: bounds.left,
        top: bounds.top,
        width: bounds.right - bounds.left,
        height: bounds.bottom - bounds.top,
    }
}

pub(super) struct Fonts {
    body: HFONT,
    big: HFONT,
    mono: HFONT,
    dpi: i32,
}

impl Fonts {
    pub(super) fn new(dpi: Option<i32>) -> Fonts {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: u32::try_from(std::mem::size_of::<NONCLIENTMETRICSW>()).unwrap_or(0),
            ..Default::default()
        };
        // SAFETY: metrics is a live NONCLIENTMETRICSW and cbSize holds its size.
        let _ = unsafe {
            SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                Some(std::ptr::from_mut(&mut metrics).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        // SAFETY: the screen DC from GetDC is released before the block ends.
        let system = unsafe {
            let dc = GetDC(None);
            let pixels_per_inch = GetDeviceCaps(Some(dc), LOGPIXELSY);
            ReleaseDC(None, dc);
            pixels_per_inch.max(1)
        };
        let dpi = dpi.unwrap_or(system).max(1);
        let mut body_lf = metrics.lfMessageFont;
        if body_lf.lfHeight == 0 {
            body_lf.lfHeight = ui_tokens::pt_to_lf_height(BODY_FONT.pt, dpi);
        } else {
            body_lf.lfHeight = body_lf.lfHeight * dpi / system;
        }
        let mut big_lf = body_lf;
        big_lf.lfHeight = ui_tokens::pt_to_lf_height(HEADING_FONT.pt, dpi);
        let mut mono_lf = LOGFONTW {
            lfHeight: ui_tokens::pt_to_lf_height(MONO_FONT.pt, dpi),
            ..Default::default()
        };
        if let Some(face) = MONO_FONT.face {
            for (index, code_unit) in face
                .encode_utf16()
                .take(mono_lf.lfFaceName.len() - 1)
                .enumerate()
            {
                mono_lf.lfFaceName[index] = code_unit;
            }
        }
        // SAFETY: each LOGFONTW is a live local for the length of its call.
        unsafe {
            Fonts {
                body: CreateFontIndirectW(&raw const body_lf),
                big: CreateFontIndirectW(&raw const big_lf),
                mono: CreateFontIndirectW(&raw const mono_lf),
                dpi,
            }
        }
    }

    pub(super) fn px(&self, value: i32) -> i32 {
        ui_tokens::scale_px(value, self.dpi)
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        // SAFETY: the three fonts were made in Fonts::new and are deleted only here.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.body.0));
            let _ = DeleteObject(HGDIOBJ(self.big.0));
            let _ = DeleteObject(HGDIOBJ(self.mono.0));
        }
    }
}

#[must_use]
pub fn measure(font: HFONT, text: &str, width: i32, single: bool) -> (i32, i32) {
    let mut buf: Vec<u16> = text.encode_utf16().collect();
    if buf.is_empty() {
        return (0, 0);
    }
    let mut bounds = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    let flags = if single {
        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX
    } else {
        DT_CALCRECT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX
    };
    // SAFETY: buf and bounds are live; the screen DC restores its old font before release.
    unsafe {
        let dc = GetDC(None);
        let old = SelectObject(dc, HGDIOBJ(font.0));
        DrawTextW(dc, &mut buf, &raw mut bounds, flags);
        SelectObject(dc, old);
        ReleaseDC(None, dc);
    }
    (bounds.right - bounds.left, bounds.bottom - bounds.top)
}

#[must_use]
pub fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

pub(super) fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

pub(super) const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0);

fn chrome() -> (i32, i32) {
    let mut bounds = rect(0, 0, 100, 100);
    // SAFETY: bounds is a live RECT the call adjusts in place.
    let _ = unsafe { AdjustWindowRectEx(&raw mut bounds, STYLE, false, WS_EX_DLGMODALFRAME) };
    (
        (bounds.right - bounds.left) - 100,
        (bounds.bottom - bounds.top) - 100,
    )
}

fn button_row(fonts: &Fonts, labels: &[(i32, String)], right: i32, top: i32) -> Vec<Child> {
    let height = fonts.px(26);
    let gap = fonts.px(8);
    let mut cursor_x = right;
    let mut out = Vec::new();
    for (id, text) in labels.iter().rev() {
        let (text_width, _) = measure(fonts.body, text, 10_000, true);
        let width = (text_width + fonts.px(32)).max(fonts.px(96));
        cursor_x -= width;
        let mut style = WS_TABSTOP.0;
        if *id == ID_NO {
            style |= BS_DEFPUSHBUTTON;
        }
        out.push(Child {
            class: w!("BUTTON"),
            text: text.clone(),
            style,
            ex: 0,
            id: *id,
            rect: rect(cursor_x, top, width, height),
            font: fonts.body,
            role: Role::Plain,
        });
        cursor_x -= gap;
    }
    out.reverse();
    out
}

pub(super) struct Layout {
    pub(super) children: Vec<Child>,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) band_top: i32,
    pub(super) footer_top: i32,
}

fn button_labels(grant: Option<&str>) -> Vec<(i32, String)> {
    let mut labels = Vec::new();
    if let Some(label_text) = grant {
        labels.push((ID_GRANT, label_text.to_string()));
    }
    labels.push((ID_ONCE, "Just this once".to_string()));
    labels.push((ID_NO, "Don't allow".to_string()));
    labels
}

fn footer_child(
    fonts: &Fonts,
    timeout: Duration,
    text_width: i32,
    width: i32,
    footer_top: i32,
    footer_height: i32,
) -> Child {
    let footer = countdown_text(timeout);
    let (_, footer_text_height) = measure(fonts.body, &footer, text_width, true);
    Child {
        class: w!("STATIC"),
        text: footer,
        style: SS_NOPREFIX,
        ex: 0,
        id: 0,
        rect: rect(
            fonts.px(16),
            footer_top + (footer_height - footer_text_height) / 2,
            width - fonts.px(32),
            footer_text_height,
        ),
        font: fonts.body,
        role: Role::Footer,
    }
}

fn detail_child(fonts: &Fonts, text: String, bounds: RECT) -> Child {
    Child {
        class: w!("EDIT"),
        text,
        style: ES_MULTILINE | ES_READONLY | WS_VSCROLL.0 | WS_TABSTOP.0,
        ex: WS_EX_CLIENTEDGE.0,
        id: ID_DETAIL,
        rect: bounds,
        font: fonts.mono,
        role: Role::Plain,
    }
}

struct DetailMetrics {
    head: String,
    body: String,
    summary_height: i32,
    rows: i32,
}

fn fit_summary_and_detail(
    fonts: &Fonts,
    summary: &str,
    detail: Option<&str>,
    text_width: i32,
    line_height: i32,
    available_height: i32,
) -> DetailMetrics {
    let room_for = |summary_height: i32| {
        let header = if summary_height > 0 {
            summary_height + fonts.px(8)
        } else {
            0
        };
        (available_height - header) / line_height
    };
    let mut head = summary.to_owned();
    let mut body = detail.unwrap_or_default().to_owned();
    let mut summary_height = measure(fonts.body, &head, text_width, false).1;
    if !head.is_empty() && room_for(summary_height) < BOX_ROWS_MIN {
        body = if body.is_empty() {
            head.clone()
        } else {
            format!("{head}\n\n{body}")
        };
        head.clear();
        summary_height = 0;
    }
    let inner = text_width - fonts.px(30);
    let wanted = if body.is_empty() {
        0
    } else {
        let (_, body_height) = measure(fonts.mono, &crlf(&body), inner, false);
        ((body_height + line_height - 1) / line_height).max(1)
    };
    let rows = wanted
        .min(BOX_ROWS_MAX)
        .min(room_for(summary_height).max(BOX_ROWS_MIN));
    DetailMetrics {
        head,
        body,
        summary_height,
        rows,
    }
}

pub(super) fn layout(fonts: &Fonts, req: &Request, area: Area, timeout: Duration) -> Layout {
    let parts = prompt_parts(req);
    let (chrome_width, chrome_height) = chrome();
    let width = fonts
        .px(620)
        .min(area.width - chrome_width - fonts.px(16))
        .max(fonts.px(360));
    let origin_x = fonts.px(56);
    let text_width = width - origin_x - fonts.px(20);
    let (_, line_height) = measure(fonts.mono, "Xy", 10_000, true);
    let line_height = line_height.max(1);
    // SAFETY: GetSystemMetrics takes an index only.
    let edge = 2 * unsafe { GetSystemMetrics(SM_CYEDGE) };
    let scope = parts.scope_line();
    let (_, instruction_height) = measure(fonts.big, &parts.instruction, text_width, false);
    let (_, scope_height) = measure(fonts.body, &scope, text_width, false);
    let (_, caution_height) = measure(fonts.body, &parts.caution, text_width, false);
    let band_height = fonts.px(46);
    let footer_height = fonts.px(34);
    let fixed_height = fonts.px(14)
        + instruction_height
        + 2 * fonts.px(10)
        + scope_height
        + fonts.px(8)
        + caution_height
        + fonts.px(16)
        + band_height
        + footer_height;
    let available_height = area.height - fonts.px(24) - chrome_height - fixed_height - edge;
    let detail = fit_summary_and_detail(
        fonts,
        &parts.summary,
        parts.detail.as_deref(),
        text_width,
        line_height,
        available_height,
    );

    let mut kids = Vec::new();
    let mut cursor_y = fonts.px(14);
    kids.push(label(
        &parts.instruction,
        rect(origin_x, cursor_y, text_width, instruction_height),
        fonts.big,
        Role::Big,
    ));
    cursor_y += instruction_height + fonts.px(10);
    if !detail.head.is_empty() {
        kids.push(label(
            &detail.head,
            rect(origin_x, cursor_y, text_width, detail.summary_height),
            fonts.body,
            Role::Plain,
        ));
        cursor_y += detail.summary_height + fonts.px(8);
    }
    if detail.rows > 0 {
        let box_height = detail.rows * line_height + edge;
        kids.push(detail_child(
            fonts,
            detail.body,
            rect(origin_x, cursor_y, text_width, box_height),
        ));
        cursor_y += box_height;
    }
    cursor_y += fonts.px(10);
    kids.push(label(
        &scope,
        rect(origin_x, cursor_y, text_width, scope_height),
        fonts.body,
        Role::Plain,
    ));
    cursor_y += scope_height + fonts.px(8);
    kids.push(label(
        &parts.caution,
        rect(origin_x, cursor_y, text_width, caution_height),
        fonts.body,
        Role::Plain,
    ));
    cursor_y += caution_height + fonts.px(16);

    let band_top = cursor_y;
    kids.extend(button_row(
        fonts,
        &button_labels(parts.grant_button.as_deref()),
        width - fonts.px(12),
        band_top + fonts.px(10),
    ));
    let footer_top = band_top + band_height;
    kids.push(footer_child(
        fonts,
        timeout,
        text_width,
        width,
        footer_top,
        footer_height,
    ));
    Layout {
        children: kids,
        width,
        height: footer_top + footer_height,
        band_top,
        footer_top,
    }
}
