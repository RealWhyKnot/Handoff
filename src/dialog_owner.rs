#[cfg(windows)]
use windows::Win32::Foundation::HWND;

#[cfg(windows)]
const PSEUDO_CONSOLE_CLASS: &str = "PseudoConsoleWindow";
#[cfg(windows)]
const CLASS_NAME_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowShown {
    Missing,
    Hidden,
    Minimized,
    Visible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleKind {
    Classic,
    Pseudo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleFacts {
    pub console: WindowShown,
    pub kind: ConsoleKind,
    pub root_owner: WindowShown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerChoice {
    Console,
    RootOwner,
    NoOwner,
}

#[must_use]
pub fn choose_owner(facts: ConsoleFacts) -> OwnerChoice {
    if facts.console == WindowShown::Missing {
        return OwnerChoice::NoOwner;
    }
    let (candidate, choice) = match facts.kind {
        ConsoleKind::Classic => (facts.console, OwnerChoice::Console),
        ConsoleKind::Pseudo => (facts.root_owner, OwnerChoice::RootOwner),
    };
    match candidate {
        WindowShown::Visible => choice,
        WindowShown::Missing | WindowShown::Hidden | WindowShown::Minimized => OwnerChoice::NoOwner,
    }
}

#[cfg(windows)]
fn shown(window: HWND) -> WindowShown {
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible};

    // SAFETY: IsWindow accepts any handle value, including null or stale handles.
    if window.is_invalid() || !unsafe { IsWindow(Some(window)) }.as_bool() {
        return WindowShown::Missing;
    }
    // SAFETY: IsWindowVisible only reads window state and accepts any valid handle.
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return WindowShown::Hidden;
    }
    // SAFETY: IsIconic only reads window state and accepts any valid handle.
    if unsafe { IsIconic(window) }.as_bool() {
        return WindowShown::Minimized;
    }
    WindowShown::Visible
}

#[cfg(windows)]
fn kind_of(window: HWND) -> ConsoleKind {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;

    let mut buffer = [0u16; CLASS_NAME_CAPACITY];
    // SAFETY: buffer is live and writable, and GetClassNameW accepts any handle value.
    let written = unsafe { GetClassNameW(window, &mut buffer) };
    let written = usize::try_from(written)
        .unwrap_or_default()
        .min(buffer.len());
    if String::from_utf16_lossy(&buffer[..written]) == PSEUDO_CONSOLE_CLASS {
        ConsoleKind::Pseudo
    } else {
        ConsoleKind::Classic
    }
}

#[cfg(windows)]
fn observe() -> (ConsoleFacts, HWND, HWND) {
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor};

    // SAFETY: GetConsoleWindow takes no arguments and returns null when unattached.
    let console = unsafe { GetConsoleWindow() };
    let console_shown = shown(console);
    if console_shown == WindowShown::Missing {
        let facts = ConsoleFacts {
            console: console_shown,
            kind: ConsoleKind::Classic,
            root_owner: WindowShown::Missing,
        };
        return (facts, console, HWND::default());
    }
    // SAFETY: GetAncestor only reads the owner chain and handles invalid handles safely.
    let root = unsafe { GetAncestor(console, GA_ROOTOWNER) };
    let root_owner = if root == console {
        WindowShown::Missing
    } else {
        shown(root)
    };
    let facts = ConsoleFacts {
        console: console_shown,
        kind: kind_of(console),
        root_owner,
    };
    (facts, console, root)
}

#[cfg(windows)]
#[must_use]
pub fn attach_to_console(dialog: HWND) -> OwnerChoice {
    use windows::Win32::UI::WindowsAndMessaging::{GWLP_HWNDPARENT, SetWindowLongPtrW};

    let (facts, console, root) = observe();
    let choice = choose_owner(facts);
    let owner = match choice {
        OwnerChoice::Console => console,
        OwnerChoice::RootOwner => root,
        OwnerChoice::NoOwner => return choice,
    };
    // SAFETY: dialog is this thread's live task dialog and GWLP_HWNDPARENT sets its owner.
    unsafe { SetWindowLongPtrW(dialog, GWLP_HWNDPARENT, owner.0.addr().cast_signed()) };
    choice
}

#[cfg(windows)]
pub fn detach(dialog: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{GWLP_HWNDPARENT, SetWindowLongPtrW};

    // SAFETY: dialog is this thread's live task dialog and zero clears the owner link.
    unsafe { SetWindowLongPtrW(dialog, GWLP_HWNDPARENT, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_console_uses_no_owner() {
        let facts = ConsoleFacts {
            console: WindowShown::Missing,
            kind: ConsoleKind::Classic,
            root_owner: WindowShown::Visible,
        };
        assert_eq!(choose_owner(facts), OwnerChoice::NoOwner);
    }

    #[test]
    fn classic_console_attaches_only_when_visible() {
        assert_eq!(
            choose_owner(ConsoleFacts {
                console: WindowShown::Visible,
                kind: ConsoleKind::Classic,
                root_owner: WindowShown::Missing,
            }),
            OwnerChoice::Console
        );
        for hidden_state in [WindowShown::Hidden, WindowShown::Minimized] {
            assert_eq!(
                choose_owner(ConsoleFacts {
                    console: hidden_state,
                    kind: ConsoleKind::Classic,
                    root_owner: WindowShown::Visible,
                }),
                OwnerChoice::NoOwner
            );
        }
    }

    #[test]
    fn pseudo_console_uses_root_owner_only_when_visible() {
        assert_eq!(
            choose_owner(ConsoleFacts {
                console: WindowShown::Visible,
                kind: ConsoleKind::Pseudo,
                root_owner: WindowShown::Visible,
            }),
            OwnerChoice::RootOwner
        );
        for blocked_root in [
            WindowShown::Missing,
            WindowShown::Hidden,
            WindowShown::Minimized,
        ] {
            assert_eq!(
                choose_owner(ConsoleFacts {
                    console: WindowShown::Visible,
                    kind: ConsoleKind::Pseudo,
                    root_owner: blocked_root,
                }),
                OwnerChoice::NoOwner
            );
        }
    }
}
