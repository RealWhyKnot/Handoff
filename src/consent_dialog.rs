use super::dialog_layout::Fonts;
use super::dialog_layout::Layout;
use super::dialog_layout::STYLE;
use super::dialog_layout::layout;
use super::dialog_layout::rect;
use super::dialog_proc::State;
use super::dialog_proc::proc_;
use std::cell::RefCell;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DestroyWindow, DispatchMessageW, EnumThreadWindows,
    GWLP_USERDATA, GetMessageW, IDC_ARROW, IDNO, IDYES, IsDialogMessageW, LoadCursorW,
    MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MSG, MessageBoxW, PostMessageW,
    RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, TranslateMessage, WM_COMMAND,
    WM_USER, WNDCLASSEXW, WS_EX_DLGMODALFRAME, WS_EX_TOPMOST, WS_VISIBLE,
};
use windows::core::{BOOL, HSTRING, w};

pub use super::dialog_layout::Area;
pub use super::dialog_layout::crlf;
pub use super::dialog_layout::measure;
pub use super::dialog_layout::work_area;
use super::{Answer, ConsentError, PROMPT_TIMEOUT, PROMPT_TITLE, Request, Term, prompt_text};

pub const ID_GRANT: i32 = 1001;
pub const ID_ONCE: i32 = 1002;
pub const ID_NO: i32 = 1003;
pub const ID_DETAIL: i32 = 1020;

pub const BOX_ROWS_MAX: i32 = 14;
pub const BOX_ROWS_MIN: i32 = 3;

pub(super) const SS_NOPREFIX: u32 = 0x80;
pub(super) const SS_EDITCONTROL: u32 = 0x2000;
pub(super) const ES_MULTILINE: u32 = 0x4;
pub(super) const ES_READONLY: u32 = 0x800;
pub(super) const BS_DEFPUSHBUTTON: u32 = 0x1;
pub(super) const EM_SETLIMITTEXT: u32 = 0xC5;
pub(super) const DM_GETDEFID: u32 = WM_USER;
pub(super) const DC_HASDEFID: isize = 0x534B;
pub(super) const TIMER: usize = 7;
pub(super) const EDIT_SUBCLASS: usize = 1;

use crate::ui_tokens::{BAND_BACKGROUND, DIVIDER_LINE, SURFACE_BACKGROUND};

pub struct Options {
    pub steal_focus: bool,
    pub timeout: Duration,
    pub area: Option<Area>,
    pub dpi: Option<i32>,
    pub withdrawn: CancellationToken,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            steal_focus: true,
            timeout: PROMPT_TIMEOUT,
            area: None,
            dpi: None,
            withdrawn: CancellationToken::new(),
        }
    }
}

fn pump(hwnd: HWND, state: *const RefCell<State>) {
    let mut msg = MSG::default();
    loop {
        // SAFETY: state is allocated on this thread and the borrow drops before message dispatch.
        let done = unsafe { (*state).borrow().done };
        if done {
            break;
        }
        // SAFETY: msg is a live MSG the call fills in.
        let got = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break;
        }
        // SAFETY: msg was just filled in by GetMessageW and hwnd is the dialog window.
        unsafe {
            if !IsDialogMessageW(hwnd, &raw const msg).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
    }
}

fn initial_state(layout_result: Layout, fonts: &Fonts, options: &Options) -> *mut RefCell<State> {
    // SAFETY: CreateSolidBrush takes a colour only; State's Drop deletes the brushes.
    let (white, band, line) = unsafe {
        (
            CreateSolidBrush(SURFACE_BACKGROUND),
            CreateSolidBrush(BAND_BACKGROUND),
            CreateSolidBrush(DIVIDER_LINE),
        )
    };
    Box::into_raw(Box::new(RefCell::new(State {
        children: layout_result.children,
        statics: Vec::new(),
        band_top: layout_result.band_top,
        footer_top: layout_result.footer_top,
        width: layout_result.width,
        height: layout_result.height,
        icon_at: (fonts.px(14), fonts.px(14), fonts.px(32)),
        timeout: options.timeout,
        started: Instant::now(),
        shown_secs: options.timeout.as_secs(),
        footer: None,
        result: None,
        timed_out: false,
        withdrawn: options.withdrawn.clone(),
        was_withdrawn: false,
        done: false,
        white,
        band,
        line,
    })))
}

pub fn show(req: &Request, opts: &Options) -> Result<Answer, ConsentError> {
    if opts.withdrawn.is_cancelled() {
        return Err(ConsentError::Cancelled);
    }
    let fonts = Fonts::new(opts.dpi);
    let area = opts.area.unwrap_or_else(work_area);
    let layout_result = layout(&fonts, req, area, opts.timeout);
    let (layout_width, layout_height) = (layout_result.width, layout_result.height);
    let state = initial_state(layout_result, &fonts, opts);
    // SAFETY: LoadCursorW with no module loads a shared system cursor.
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();

    let class = w!("HandoffConsentPrompt");
    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(std::mem::size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(proc_),
        hCursor: cursor,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: wc is a live WNDCLASSEXW whose class name is a static string.
    unsafe { RegisterClassExW(&raw const wc) };
    let ex = if opts.steal_focus {
        WS_EX_DLGMODALFRAME | WS_EX_TOPMOST
    } else {
        WS_EX_DLGMODALFRAME
    };
    let mut window_rect = rect(0, 0, layout_width, layout_height);
    // SAFETY: window_rect is a live RECT the call adjusts in place.
    let _ = unsafe { AdjustWindowRectEx(&raw mut window_rect, STYLE, false, ex) };
    let (ow, oh) = (
        window_rect.right - window_rect.left,
        window_rect.bottom - window_rect.top,
    );
    let left = area.left + (area.width - ow).max(0) / 2;
    let top = area.top + (area.height - oh).max(0) / 2;
    let title = HSTRING::from(PROMPT_TITLE);
    // SAFETY: class and title outlive the call; state stays allocated until the loop ends.
    let created = unsafe {
        CreateWindowExW(
            ex,
            class,
            &title,
            STYLE | WS_VISIBLE,
            left,
            top,
            ow,
            oh,
            None,
            None,
            None,
            Some(state.cast_const().cast()),
        )
    };
    let Ok(hwnd) = created else {
        // SAFETY: state came from Box::into_raw above and no window holds it.
        drop(unsafe { Box::from_raw(state) });
        return message_box(req, opts);
    };
    if opts.steal_focus {
        // SAFETY: hwnd is the window created above.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }
    pump(hwnd, state);
    let needs_destroy = {
        // SAFETY: state is live on this thread and no RefCell borrow is active after pump returns.
        let mut st = unsafe { (*state).borrow_mut() };
        if st.done {
            false
        } else {
            st.done = true;
            true
        }
    };
    if needs_destroy {
        // SAFETY: no borrow of state is active while detaching userdata and destroying hwnd.
        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }
    // SAFETY: state came from Box::into_raw above and hwnd has detached userdata and closed.
    let state = unsafe { Box::from_raw(state) }.into_inner();
    if state.was_withdrawn {
        return Err(ConsentError::Cancelled);
    }
    if state.timed_out {
        return Err(ConsentError::TimedOut);
    }
    Ok(match state.result {
        Some(ID_GRANT) => Answer::ForGrant,
        Some(ID_ONCE) => Answer::Once,
        _ => Answer::No,
    })
}

fn message_box(req: &Request, opts: &Options) -> Result<Answer, ConsentError> {
    let text = HSTRING::from(prompt_text(req));
    let title = HSTRING::from(PROMPT_TITLE);
    let mut style = MB_YESNO | MB_ICONWARNING;
    if opts.steal_focus {
        style |= MB_SETFOREGROUND | MB_TOPMOST;
    }
    // SAFETY: text and title are live strings for the length of the call.
    let ret = unsafe { MessageBoxW(None, &text, &title, style) };
    if ret.0 == 0 {
        return Err(ConsentError::Other(format!(
            "consent prompt failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(match (ret == IDYES, req.term()) {
        (false, _) => Answer::No,
        (true, Term::Once) => Answer::Once,
        (true, _) => Answer::ForGrant,
    })
}

pub fn close(thread_id: u32) {
    unsafe extern "system" fn press_no(hwnd: HWND, _: LPARAM) -> BOOL {
        let no = WPARAM(usize::try_from(IDNO.0).unwrap_or(0));
        // SAFETY: hwnd is a live window EnumThreadWindows handed to this callback.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_COMMAND, no, LPARAM(0)) };
        BOOL(1)
    }
    // SAFETY: press_no matches the callback signature and uses no state.
    unsafe {
        let _ = EnumThreadWindows(thread_id, Some(press_no), LPARAM(0));
    }
}
