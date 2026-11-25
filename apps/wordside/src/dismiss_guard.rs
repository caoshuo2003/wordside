//! While the card shows, puts it away when the reader moves on: the first wheel turn
//! outside the card (swallowed, so the text under it doesn't scroll), typing in the window
//! the word came from, and moving or resizing that window. Its hooks exist only while the
//! card shows, on a thread of their own that does nothing but pass events on and tell the
//! card; it never touches the capture layer's own hooks.
use crate::capture::copy_policy::own_input;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN},
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetAncestor, GetForegroundWindow, GetMessageW,
            GetWindowRect, GetWindowThreadProcessId, PostMessageW, PostThreadMessageW,
            SetWindowsHookExW, UnhookWindowsHookEx, WindowFromPoint, EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_SYSTEM_MOVESIZESTART, GA_ROOT, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
            WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_APP, WM_KEYDOWN, WM_MOUSEHWHEEL,
            WM_MOUSEWHEEL, WM_QUIT, WM_SYSKEYDOWN,
        },
    },
};

/// Posted to the card: the reader moved on, put the card away (unless it is pinned).
pub const WM_GUARD: u32 = WM_APP + 9;

/// Whether a key pressed in the source window types there. Shortcuts (Ctrl, Alt or the
/// Windows key held), modifiers on their own, and keys that only move the caret don't.
pub fn typing(key: u32, ctrl: bool, alt: bool, win: bool) -> bool {
    if ctrl || alt || win {
        return false;
    }
    matches!(
        key,
        0x08 | 0x09 | 0x0d | 0x20 | 0x2e // Backspace, Tab, Enter, space, Delete
            | 0x30..=0x39 | 0x41..=0x5a // digits, letters
            | 0x60..=0x6f // numpad digits and operators
            | 0xba..=0xc0 | 0xdb..=0xdf | 0xe2 // punctuation keys
            | 0xe5 // a key the IME composes with
    )
}

/// The guard of the card on show; dropping it takes the hooks down.
pub struct Guard {
    thread: u32,
    generation: u64,
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Its hooks stop acting at once; a newer guard's go on.
        retire(&GENERATION, self.generation);
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

/// A new guard's generation: from now on only its hooks act.
fn begin(current: &AtomicU64) -> u64 {
    current.fetch_add(1, Ordering::SeqCst) + 1
}
/// A guard going away stops its hooks, unless a newer guard has taken over already.
fn retire(current: &AtomicU64, mine: u64) {
    let _ = current.compare_exchange(mine, mine + 1, Ordering::SeqCst, Ordering::SeqCst);
}

/// Which guard is current; a hook acts only for its own.
static GENERATION: AtomicU64 = AtomicU64::new(0);
static CARD: AtomicIsize = AtomicIsize::new(0);
static SOURCE: AtomicIsize = AtomicIsize::new(0);
static SOURCE_RECT: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];
/// Told the card once already: later events just pass on.
static FIRED: AtomicBool = AtomicBool::new(false);
thread_local! {
    static MINE: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

fn current() -> bool {
    MINE.with(|mine| mine.get()) == GENERATION.load(Ordering::SeqCst)
        && !FIRED.load(Ordering::SeqCst)
}

fn fire() {
    if !FIRED.swap(true, Ordering::SeqCst) {
        unsafe {
            let card = HWND(CARD.load(Ordering::SeqCst) as *mut _);
            let _ = PostMessageW(Some(card), WM_GUARD, WPARAM(0), LPARAM(0));
        }
    }
}

fn rect_of(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }
        .ok()
        .map(|_| rect)
}

/// Guards the card `card` that shows a word from `source` (its top-level window), if any.
pub fn start(card: HWND, source: Option<HWND>) -> Option<Guard> {
    let generation = begin(&GENERATION);
    FIRED.store(false, Ordering::SeqCst);
    CARD.store(card.0 as isize, Ordering::SeqCst);
    let source = source.unwrap_or_default();
    SOURCE.store(source.0 as isize, Ordering::SeqCst);
    let rect = rect_of(source).unwrap_or_default();
    for (slot, value) in SOURCE_RECT
        .iter()
        .zip([rect.left, rect.top, rect.right, rect.bottom])
    {
        slot.store(value, Ordering::SeqCst);
    }
    let (sent, thread) = std::sync::mpsc::channel();
    let source = source.0 as isize;
    std::thread::spawn(move || run(generation, HWND(source as *mut _), sent));
    match thread.recv_timeout(std::time::Duration::from_secs(1)) {
        Ok(thread) => Some(Guard { thread, generation }),
        Err(_) => {
            // No handle to stop it with: retired now, its thread quits once it gets going.
            retire(&GENERATION, generation);
            None
        }
    }
}

fn run(generation: u64, source: HWND, sent: std::sync::mpsc::Sender<u32>) {
    MINE.with(|mine| mine.set(generation));
    unsafe {
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0).ok();
        let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), None, 0).ok();
        // Only the source's own process: far fewer events than every window's.
        let mut process = 0;
        if !source.is_invalid() {
            GetWindowThreadProcessId(source, Some(&mut process));
        }
        let window_hooks: Vec<HWINEVENTHOOK> = if process == 0 {
            Vec::new()
        } else {
            [EVENT_SYSTEM_MOVESIZESTART, EVENT_OBJECT_LOCATIONCHANGE]
                .into_iter()
                .map(|event| {
                    SetWinEventHook(
                        event,
                        event,
                        None,
                        Some(window_event),
                        process,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    )
                })
                .filter(|hook| !hook.is_invalid())
                .collect()
        };
        // Nobody waiting any more (it took too long), or retired meanwhile: quit at once.
        let wanted = sent.send(GetCurrentThreadId()).is_ok()
            && GENERATION.load(Ordering::SeqCst) == generation;
        let mut message = MSG::default();
        while wanted && GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
        for hook in window_hooks {
            let _ = UnhookWinEvent(hook);
        }
        if let Some(hook) = keys {
            let _ = UnhookWindowsHookEx(hook);
        }
        if let Some(hook) = mouse {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

/// Over one of WordSide's own windows (the card, its menus, the verification window).
fn ours(point: POINT) -> bool {
    unsafe {
        let window = WindowFromPoint(point);
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        process == std::process::id()
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wparam.0 as u32, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) && current() {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if !ours(info.pt) {
            fire();
            // This turn only puts the card away: the text under the pointer stays put.
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) && current() {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let source = SOURCE.load(Ordering::SeqCst);
        let held = |key: u16| GetAsyncKeyState(key as i32) < 0;
        // WordSide's own Ctrl+C from the copy check is not the reader typing.
        if !own_input(info.flags.0, info.dwExtraInfo)
            && source != 0
            && GetAncestor(GetForegroundWindow(), GA_ROOT).0 as isize == source
            && typing(
                info.vkCode,
                held(VK_CONTROL.0),
                held(VK_MENU.0),
                held(VK_LWIN.0) || held(VK_RWIN.0),
            )
        {
            fire();
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn window_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    // The source window itself (OBJID_WINDOW, CHILDID_SELF), not its caret or a control.
    if window.0 as isize != SOURCE.load(Ordering::SeqCst) || object != 0 || child != 0 {
        return;
    }
    if !current() {
        return;
    }
    let moved = event == EVENT_SYSTEM_MOVESIZESTART
        || rect_of(window).is_some_and(|rect| {
            [rect.left, rect.top, rect.right, rect.bottom]
                .iter()
                .zip(&SOURCE_RECT)
                .any(|(now, then)| *now != then.load(Ordering::SeqCst))
        });
    if moved {
        fire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches a card shown again while showing (the tray, or the card coming back after
    // verification) losing its guard: the new guard starts before the old one is dropped.
    #[test]
    fn dropping_an_old_guard_leaves_the_new_one_working() {
        let current = AtomicU64::new(0);
        let old = begin(&current);
        let new = begin(&current);
        retire(&current, old);
        assert_eq!(
            current.load(Ordering::SeqCst),
            new,
            "the new guard still acts"
        );
        retire(&current, new);
        assert_ne!(
            current.load(Ordering::SeqCst),
            new,
            "and stops when it goes"
        );
        assert_ne!(current.load(Ordering::SeqCst), old);
    }

    // Catches a guard that puts the card away on the reader's own shortcuts (the lookup
    // shortcut, Ctrl+C to copy the word), on caret moves or modifiers, or that misses
    // real typing, the IME included.
    #[test]
    fn only_keys_that_change_the_text_count_as_typing() {
        for key in [
            0x41, // A
            0x5a, // Z
            0x30, // 0
            0x20, // space
            0x08, // Backspace
            0x2e, // Delete
            0x0d, // Enter
            0x09, // Tab
            0xbe, // . on most layouts
            0xde, // ' on most layouts
            0x65, // numpad 5
            0x6b, // numpad +
            0xe5, // a key the IME is composing with
        ] {
            assert!(typing(key, false, false, false), "{key:#x}");
        }
        for key in [
            0x10, 0x11, 0x12, 0x5b, // Shift, Ctrl, Alt, Windows on their own
            0x25, 0x26, 0x27, 0x28, // arrows
            0x21, 0x22, 0x23, 0x24, // Page Up/Down, End, Home
            0x1b, // Esc
            0x70, 0x7b, // F1, F12
            0x14, 0x90, // Caps Lock, Num Lock
        ] {
            assert!(!typing(key, false, false, false), "{key:#x}");
        }
        // Ctrl+C, Ctrl+Alt+A (the lookup shortcut), Alt+Tab, Win+D.
        assert!(!typing(0x43, true, false, false));
        assert!(!typing(0x41, true, true, false));
        assert!(!typing(0x09, false, true, false));
        assert!(!typing(0x44, false, false, true));
    }
}
