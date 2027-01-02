use super::countdown_text;
use super::dialog::DC_HASDEFID;
use super::dialog::DM_GETDEFID;
use super::dialog::EDIT_SUBCLASS;
use super::dialog::EM_SETLIMITTEXT;
use super::dialog::ID_DETAIL;
use super::dialog::ID_GRANT;
use super::dialog::ID_NO;
use super::dialog::ID_ONCE;
use super::dialog::SS_EDITCONTROL;
use super::dialog::SS_NOPREFIX;
use super::dialog::TIMER;
use super::dialog_layout::crlf;
use super::dialog_layout::rect;
use crate::ui_tokens::{BAND_BACKGROUND, HEADING_TEXT, SURFACE_BACKGROUND};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, FillRect, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT,
    SetBkColor, SetTextColor,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DI_NORMAL, DLGC_HASSETSEL, DLGC_WANTALLKEYS, DLGC_WANTTAB,
    DefWindowProcW, DestroyWindow, DrawIconEx, GWLP_USERDATA, GetWindowLongPtrW, HMENU, IDCANCEL,
    IDI_WARNING, IDNO, KillTimer, LoadIconW, SendMessageW, SetTimer, SetWindowLongPtrW,
    SetWindowTextW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_CTLCOLORSTATIC, WM_GETDLGCODE, WM_NCDESTROY, WM_PAINT, WM_SETFONT, WM_TIMER, WS_CHILD,
    WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

#[derive(Clone, Copy)]
pub(super) enum Role {
    Plain,
    Big,
    Footer,
}

pub(super) struct Child {
    pub(super) class: PCWSTR,
    pub(super) text: String,
    pub(super) style: u32,
    pub(super) ex: u32,
    pub(super) id: i32,
    pub(super) rect: RECT,
    pub(super) font: HFONT,
    pub(super) role: Role,
}

pub(super) fn label(text: &str, rect: RECT, font: HFONT, role: Role) -> Child {
    Child {
        class: w!("STATIC"),
        text: text.to_string(),
        style: SS_NOPREFIX | SS_EDITCONTROL,
        ex: 0,
        id: 0,
        rect,
        font,
        role,
    }
}

pub(super) struct State {
    pub(super) children: Vec<Child>,
    pub(super) statics: Vec<(HWND, Role)>,
    pub(super) band_top: i32,
    pub(super) footer_top: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) icon_at: (i32, i32, i32),
    pub(super) timeout: Duration,
    pub(super) started: Instant,
    pub(super) shown_secs: u64,
    pub(super) footer: Option<HWND>,
    pub(super) result: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) withdrawn: CancellationToken,
    pub(super) was_withdrawn: bool,
    pub(super) done: bool,
    pub(super) white: HBRUSH,
    pub(super) band: HBRUSH,
    pub(super) line: HBRUSH,
}

#[derive(Clone, Copy)]
struct PaintSnapshot {
    width: i32,
    height: i32,
    band_top: i32,
    footer_top: i32,
    icon_at: (i32, i32, i32),
    white: HBRUSH,
    band: HBRUSH,
    line: HBRUSH,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Tick {
    Withdrawn,
    TimedOut,
    Left(Duration),
}

pub(super) fn tick(withdrawn: bool, timeout: Duration, elapsed: Duration) -> Tick {
    if withdrawn {
        return Tick::Withdrawn;
    }
    match timeout.checked_sub(elapsed).filter(|left| !left.is_zero()) {
        None => Tick::TimedOut,
        Some(left) => Tick::Left(left),
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: the three brushes were made in show and are deleted only here.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.white.0));
            let _ = DeleteObject(HGDIOBJ(self.band.0));
            let _ = DeleteObject(HGDIOBJ(self.line.0));
        }
    }
}

unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        // SAFETY: hwnd is the edit box this procedure was attached to in create_children.
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(edit_proc), EDIT_SUBCLASS) };
    }
    // SAFETY: the arguments are the ones Windows passed in for this subclassed window.
    let res = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    if msg == WM_GETDLGCODE {
        let keys = DLGC_WANTALLKEYS | DLGC_WANTTAB | DLGC_HASSETSEL;
        return LRESULT(res.0 & !isize::try_from(keys).unwrap_or(0));
    }
    res
}

fn create_children(hwnd: HWND, cell: &RefCell<State>) {
    let children = std::mem::take(&mut cell.borrow_mut().children);
    for item in &children {
        let text = HSTRING::from(crlf(&item.text));
        let menu = std::ptr::without_provenance_mut(usize::try_from(item.id).unwrap_or(0));
        // SAFETY: hwnd is the live dialog window, and class and text outlive the call.
        let child = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(item.ex),
                item.class,
                &text,
                WINDOW_STYLE(item.style) | WS_CHILD | WS_VISIBLE,
                item.rect.left,
                item.rect.top,
                item.rect.right - item.rect.left,
                item.rect.bottom - item.rect.top,
                Some(hwnd),
                Some(HMENU(menu)),
                None,
                None,
            )
        };
        let Ok(child) = child else { continue };
        // SAFETY: child was just created and the font lives until the dialog closes.
        unsafe {
            SendMessageW(
                child,
                WM_SETFONT,
                Some(WPARAM(item.font.0.addr())),
                Some(LPARAM(1)),
            );
        }
        if item.id == ID_DETAIL {
            // SAFETY: child is a live edit box; edit_proc removes itself on destroy.
            unsafe {
                SendMessageW(child, EM_SETLIMITTEXT, Some(WPARAM(0)), Some(LPARAM(0)));
                let _ = SetWindowTextW(child, &text);
                let _ = SetWindowSubclass(child, Some(edit_proc), EDIT_SUBCLASS, 0);
            }
        }
        {
            let mut st = cell.borrow_mut();
            if item.class != w!("BUTTON") {
                st.statics.push((child, item.role));
            }
            if matches!(item.role, Role::Footer) {
                st.footer = Some(child);
            }
        }
        if item.id == ID_NO {
            // SAFETY: child is a live window on this thread.
            unsafe {
                let _ = SetFocus(Some(child));
            }
        }
    }
}

fn handle_timer(hwnd: HWND, cell: &RefCell<State>) {
    let status = {
        let st = cell.borrow();
        tick(
            st.withdrawn.is_cancelled(),
            st.timeout,
            st.started.elapsed(),
        )
    };
    match status {
        Tick::Withdrawn => {
            cell.borrow_mut().was_withdrawn = true;
            finish(hwnd, cell, ID_NO);
        }
        Tick::TimedOut => {
            cell.borrow_mut().timed_out = true;
            finish(hwnd, cell, ID_NO);
        }
        Tick::Left(left) => {
            let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            let footer = {
                let mut st = cell.borrow_mut();
                if secs == st.shown_secs {
                    None
                } else {
                    st.shown_secs = secs;
                    st.footer
                }
            };
            if let Some(footer) = footer {
                let text = HSTRING::from(countdown_text(left));
                // SAFETY: footer is the footer label, a live child of this window.
                unsafe {
                    let _ = SetWindowTextW(footer, &text);
                }
            }
        }
    }
}

fn handle_ctlcolorstatic(cell: &RefCell<State>, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let dc = HDC(std::ptr::with_exposed_provenance_mut(wp.0));
    let child = HWND(std::ptr::with_exposed_provenance_mut(lp.0.cast_unsigned()));
    let (role, band, white) = {
        let st = cell.borrow();
        let role = st
            .statics
            .iter()
            .find(|(handle, _)| *handle == child)
            .map_or(Role::Plain, |(_, role)| *role);
        (role, st.band, st.white)
    };
    // SAFETY: for WM_CTLCOLORSTATIC the WPARAM is the child's live device context.
    unsafe {
        match role {
            Role::Footer => {
                SetBkColor(dc, BAND_BACKGROUND);
                LRESULT(band.0.expose_provenance().cast_signed())
            }
            Role::Big => {
                SetTextColor(dc, HEADING_TEXT);
                SetBkColor(dc, SURFACE_BACKGROUND);
                LRESULT(white.0.expose_provenance().cast_signed())
            }
            Role::Plain => {
                SetBkColor(dc, SURFACE_BACKGROUND);
                LRESULT(white.0.expose_provenance().cast_signed())
            }
        }
    }
}

fn handle_paint(hwnd: HWND, cell: &RefCell<State>) {
    let snapshot = {
        let st = cell.borrow();
        PaintSnapshot {
            width: st.width,
            height: st.height,
            band_top: st.band_top,
            footer_top: st.footer_top,
            icon_at: st.icon_at,
            white: st.white,
            band: st.band,
            line: st.line,
        }
    };
    paint(hwnd, snapshot);
}

pub(super) unsafe extern "system" fn proc_(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let create = std::ptr::with_exposed_provenance::<CREATESTRUCTW>(lp.0.cast_unsigned());
        // SAFETY: for WM_CREATE the LPARAM points at the CREATESTRUCTW of this window.
        let state = unsafe { (*create).lpCreateParams };
        // SAFETY: hwnd is the window being created, and the slot holds the RefCell<State> pointer.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state.expose_provenance().cast_signed()) };
    }
    // SAFETY: hwnd is the live window Windows is delivering this message to.
    let slot = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    let ptr = std::ptr::with_exposed_provenance::<RefCell<State>>(slot.cast_unsigned());
    if ptr.is_null() {
        // SAFETY: the arguments are the ones Windows passed in for this window.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // SAFETY: the slot holds a shared RefCell<State> kept alive on this thread by show().
    let cell = unsafe { &*ptr };
    match msg {
        WM_CREATE => {
            create_children(hwnd, cell);
            // SAFETY: hwnd is this live window; finish kills the timer.
            unsafe { SetTimer(Some(hwnd), TIMER, 250, None) };
            LRESULT(0)
        }
        WM_TIMER => {
            handle_timer(hwnd, cell);
            LRESULT(0)
        }
        DM_GETDEFID => LRESULT((DC_HASDEFID << 16) | isize::try_from(ID_NO).unwrap_or(0)),
        WM_COMMAND => {
            match i32::try_from(wp.0 & 0xFFFF).unwrap_or(0) {
                id @ (ID_GRANT | ID_ONCE | ID_NO) => finish(hwnd, cell, id),
                id if id == IDCANCEL.0 || id == IDNO.0 => finish(hwnd, cell, ID_NO),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            finish(hwnd, cell, ID_NO);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => handle_ctlcolorstatic(cell, wp, lp),
        WM_PAINT => {
            handle_paint(hwnd, cell);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            // SAFETY: detaching userdata on final window teardown prevents dangling accesses.
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        // SAFETY: no borrow of State is live across DefWindowProcW, which may re-enter proc_.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn paint(hwnd: HWND, snapshot: PaintSnapshot) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: ps is a live local, and EndPaint closes the paint BeginPaint opened on hwnd.
    unsafe {
        let dc = BeginPaint(hwnd, &raw mut ps);
        FillRect(
            dc,
            &rect(0, 0, snapshot.width, snapshot.band_top),
            snapshot.white,
        );
        FillRect(
            dc,
            &rect(
                0,
                snapshot.band_top,
                snapshot.width,
                snapshot.height - snapshot.band_top,
            ),
            snapshot.band,
        );
        FillRect(
            dc,
            &rect(0, snapshot.band_top, snapshot.width, 1),
            snapshot.line,
        );
        FillRect(
            dc,
            &rect(0, snapshot.footer_top, snapshot.width, 1),
            snapshot.line,
        );
        if let Ok(icon) = LoadIconW(None, IDI_WARNING) {
            let (left, top, size) = snapshot.icon_at;
            let _ = DrawIconEx(dc, left, top, icon, size, size, 0, None, DI_NORMAL);
        }
        let _ = EndPaint(hwnd, &raw const ps);
    }
}

fn begin_finish(cell: &RefCell<State>, id: i32) -> bool {
    let mut st = cell.borrow_mut();
    if st.done {
        return false;
    }
    st.result = Some(id);
    st.done = true;
    true
}

fn finish_with<Destroy: FnOnce()>(cell: &RefCell<State>, id: i32, destroy: Destroy) {
    if !begin_finish(cell, id) {
        return;
    }
    destroy();
}

fn finish(hwnd: HWND, cell: &RefCell<State>, id: i32) {
    finish_with(cell, id, || {
        // SAFETY: all borrows of State are dropped before detaching userdata and destroying hwnd.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER);
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> RefCell<State> {
        RefCell::new(State {
            children: Vec::new(),
            statics: Vec::new(),
            band_top: 0,
            footer_top: 0,
            width: 100,
            height: 100,
            icon_at: (0, 0, 0),
            timeout: Duration::from_secs(30),
            started: Instant::now(),
            shown_secs: 30,
            footer: None,
            result: None,
            timed_out: false,
            withdrawn: CancellationToken::new(),
            was_withdrawn: false,
            done: false,
            white: HBRUSH::default(),
            band: HBRUSH::default(),
            line: HBRUSH::default(),
        })
    }

    #[test]
    fn a_withdrawn_ask_closes_before_the_countdown_ends() {
        assert_eq!(
            tick(true, Duration::from_secs(120), Duration::from_secs(5)),
            Tick::Withdrawn
        );
    }

    #[test]
    fn the_countdown_runs_out_when_nobody_answers() {
        assert_eq!(
            tick(false, Duration::from_secs(120), Duration::from_secs(120)),
            Tick::TimedOut
        );
        assert_eq!(
            tick(false, Duration::from_secs(120), Duration::from_secs(45)),
            Tick::Left(Duration::from_secs(75))
        );
    }

    #[test]
    fn finish_releases_state_borrow_before_synchronous_reentry() {
        let cell = test_state();
        let mut reentered = false;
        finish_with(&cell, ID_GRANT, || {
            reentered = true;
            assert!(
                cell.try_borrow_mut().is_ok(),
                "State borrow must be released before DestroyWindow re-enters proc_"
            );
            assert!(!begin_finish(&cell, ID_NO));
        });
        assert!(reentered);
        let st = cell.borrow();
        assert!(st.done);
        assert_eq!(st.result, Some(ID_GRANT));
    }
}
