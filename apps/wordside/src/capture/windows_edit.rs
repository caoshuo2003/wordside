//! Read-only selection from standard Win32 EDIT and Unicode RichEdit controls.
//! All messages are system messages, marshalled by Windows across processes.
use super::{policy::selected_word, selection::Selection, Located, ScreenRect};
use std::time::Instant;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::{
        HiDpi::{
            GetWindowDpiAwarenessContext, LogicalToPhysicalPointForPerMonitorDPI,
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        WindowsAndMessaging::GetWindowRect,
    },
};

type Handle = isize;
const EM_GETSEL: u32 = 0x00b0;
const EM_GETPASSWORDCHAR: u32 = 0x00d2;
const WM_GETTEXT: u32 = 0x000d;
const EM_LINEINDEX: u32 = 0x00bb;
const EM_GETLINE: u32 = 0x00c4;
// Scalar-only RichEdit message: unlike EM_GETTEXTRANGE it carries no pointer.
const EM_EXLINEFROMCHAR: u32 = 0x0436;
// Standard EDIT only: RichEdit 2.0 and later take a POINTL pointer here, which a message
// from another process must never hand it.
const EM_POSFROMCHAR: u32 = 0x00d6;
const EM_LINEFROMCHAR: u32 = 0x00c9;
const ES_MULTILINE: u32 = 0x0004;
/// Each message that finds the word's place waits this long at most, and the first that
/// fails ends the search: a word already read never waits long on where it is.
const LOCATE_TIMEOUT_MS: u32 = 50;

const MESSAGE_TIMEOUT_MS: u32 = 150;
const MAX_PREFIX_UTF16: u32 = 256 * 1024;

#[link(name = "user32")]
extern "system" {
    fn GetClassNameW(window: Handle, text: *mut u16, count: i32) -> i32;
    fn GetAncestor(window: Handle, flags: u32) -> Handle;
    fn GetWindowLongW(window: Handle, index: i32) -> i32;
    fn SendMessageTimeoutW(
        window: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout: u32,
        result: *mut usize,
    ) -> isize;
}
#[link(name = "kernel32")]
extern "system" {
    fn SetLastError(code: u32);
    fn GetLastError() -> u32;
}
fn native_error(operation: &str, code: u32) -> Selection {
    match code {
        5 => Selection::AccessDenied,
        1400 => Selection::SourceMismatch,
        1460 => Selection::Timeout,
        _ => Selection::ReadError(format!("{operation}: Win32 {code}")),
    }
}
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}
fn hwnd(window: Handle) -> HWND {
    HWND(window as *mut std::ffi::c_void)
}
unsafe fn message(
    window: Handle,
    id: u32,
    wparam: usize,
    lparam: isize,
) -> Result<usize, Selection> {
    message_within(window, id, wparam, lparam, MESSAGE_TIMEOUT_MS)
}
unsafe fn message_within(
    window: Handle,
    id: u32,
    wparam: usize,
    lparam: isize,
    timeout: u32,
) -> Result<usize, Selection> {
    let mut result = 0;
    SetLastError(0);
    let started = Instant::now();
    // BLOCK | ABORTIFHUNG | ERRORONEXIT. No NOTIMEOUTIFNOTHUNG flag.
    if SendMessageTimeoutW(window, id, wparam, lparam, 0x23, timeout, &mut result) == 0 {
        let code = GetLastError();
        // Windows may leave LastError unset; only classify it as timeout when
        // the actual wait exhausted our bound, otherwise retain a read error.
        return Err(
            if code == 0 && started.elapsed().as_millis() >= u128::from(timeout) {
                Selection::Timeout
            } else {
                native_error("Edit message", code)
            },
        );
    }
    Ok(result)
}
unsafe fn password_guard(window: Handle) -> Result<(), Selection> {
    SetLastError(0);
    let style = GetWindowLongW(window, -16) as u32;
    let error = GetLastError();
    if style == 0 && error != 0 {
        return Err(native_error("Edit style", error));
    }
    if style & 0x20 != 0 || message(window, EM_GETPASSWORDCHAR, 0, 0)? != 0 {
        return Err(Selection::Protected);
    }
    Ok(())
}
unsafe fn range(window: Handle) -> Result<(u32, u32), Selection> {
    // Full DWORD offsets, not the packed 16-bit return value of EM_GETSEL.
    let (mut start, mut end) = (0u32, 0u32);
    message(
        window,
        EM_GETSEL,
        (&mut start as *mut u32) as usize,
        (&mut end as *mut u32) as isize,
    )?;
    Ok((start, end))
}
fn rich_class(name: &str) -> bool {
    [
        "richedit20w",
        "richedit50w",
        "richedit60w",
        "richeditd2d",
        "richeditd2dpt",
    ]
    .contains(&name)
}
unsafe fn rich_slice(window: Handle, start: u32, end: u32) -> Result<Vec<u16>, Selection> {
    let mut cursor = start;
    let mut text = Vec::with_capacity((end - start) as usize);
    while cursor < end {
        let line = message(window, EM_EXLINEFROMCHAR, 0, cursor as isize)?;
        let index = message(window, EM_LINEINDEX, line, 0)?;
        if index > cursor as usize {
            return Err(Selection::SourceMismatch);
        }
        let next = message(window, EM_LINEINDEX, line + 1, 0)?;
        let until = if next == usize::MAX {
            end as usize
        } else {
            next.min(end as usize)
        };
        if until <= cursor as usize || until < index {
            return Err(Selection::SourceMismatch);
        }
        let needed = until - index;
        // EM_GETLINE's first WORD is the maximum UTF-16 count. No unchecked
        // narrowing, whole-document read, remote memory or pointer WM_USER call.
        if needed > u16::MAX as usize {
            return Err(Selection::Unsupported);
        }
        let mut line_text = vec![0u16; needed.max(1)];
        line_text[0] = needed as u16;
        let count = message(window, EM_GETLINE, line, line_text.as_mut_ptr() as isize)?;
        if count > line_text.len() {
            return Err(Selection::SourceMismatch);
        }
        let offset = cursor as usize - index;
        if count < needed {
            // An incomplete line cannot reconstruct the exact selected text.
            // Never join different words across a missing gap into a false word.
            return Err(Selection::InvalidWord);
        }
        text.extend_from_slice(&line_text[offset..needed]);
        cursor = until as u32;
    }
    Ok(text)
}
/// None means this HWND is not a supported native text control.
/// A recognised control with an insertion point returns NoSelection; a parent
/// or old clipboard must not supply a retained selection for it.
pub fn selected_edit(window: Handle, source: Handle) -> Option<Selection> {
    read_edit(window, source).map(|(selection, _)| selection)
}
/// `selected_edit`, and for a word, where the control shows it. The word is read exactly
/// as `selected_edit` reads it; finding its place comes after and can't change it.
// The providers start using it in M3 ③, which hands the place on to the card.
#[cfg_attr(not(test), allow(dead_code))]
pub fn selected_edit_located(
    window: Handle,
    source: Handle,
) -> Option<(Selection, Option<Located>)> {
    let (selection, range) = read_edit(window, source)?;
    let located = match (&selection, range) {
        (Selection::Word(_), Some((start, end, rich))) => unsafe {
            locate(window, start, end, rich)
        },
        _ => None,
    };
    Some((selection, located))
}
/// The selection, and for a word its range and whether the control is a RichEdit.
type EditRead = (Selection, Option<(u32, u32, bool)>);
fn read_edit(window: Handle, source: Handle) -> Option<EditRead> {
    unsafe {
        let mut name = [0u16; 64];
        let count = GetClassNameW(window, name.as_mut_ptr(), name.len() as i32);
        if count <= 0 {
            return None;
        }
        let name = String::from_utf16_lossy(&name[..count as usize]).to_ascii_lowercase();
        let rich = rich_class(&name);
        if name != "edit" && !rich {
            return None;
        }
        let source_root = GetAncestor(source, 2);
        let source_root = if source_root == 0 {
            source
        } else {
            source_root
        };
        if GetAncestor(window, 2) != source_root {
            return Some((Selection::SourceMismatch, None));
        }
        let read = || -> Result<EditRead, Selection> {
            password_guard(window)?;
            let (start, end) = range(window)?;
            if start == end {
                return Ok((Selection::NoSelection, None));
            }
            if start > end || end - start > 100 {
                return Ok((Selection::InvalidWord, None));
            }
            password_guard(window)?;
            let text = if rich {
                // RichEdit uses CR positions internally; WM_GETTEXT may expand
                // CRLF. Line indices and line text share the native coordinate
                // system, so earlier paragraphs cannot shift the selected word.
                rich_slice(window, start, end)?
            } else {
                if end > MAX_PREFIX_UTF16 {
                    return Ok((Selection::InvalidWord, None));
                }
                let mut text = vec![0u16; end as usize + 1];
                let count = message(window, WM_GETTEXT, text.len(), text.as_mut_ptr() as isize)?;
                if count < end as usize || count >= text.len() {
                    return Err(Selection::SourceMismatch);
                }
                text[start as usize..end as usize].to_vec()
            };
            if range(window)? != (start, end) || GetAncestor(window, 2) != source_root {
                return Err(Selection::SourceMismatch);
            }
            password_guard(window)?;
            let selected = String::from_utf16(&text).map_err(|_| Selection::InvalidWord)?;
            Ok(match selected_word(&selected) {
                Some(word) => (Selection::Word(word), Some((start, end, rich))),
                None => (Selection::InvalidWord, None),
            })
        };
        Some(read().unwrap_or_else(|failure| (failure, None)))
    }
}

/// Puts the thread in a DPI awareness context until dropped.
struct Awareness(DPI_AWARENESS_CONTEXT);
impl Awareness {
    unsafe fn set(context: DPI_AWARENESS_CONTEXT) -> Self {
        Self(SetThreadDpiAwarenessContext(context))
    }
}
impl Drop for Awareness {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}
/// Where an Edit shows its selected word, in physical screen pixels: the word's line for a
/// standard multi-line EDIT, and the whole field when it is a single line. None when it
/// can't tell.
unsafe fn locate(window: Handle, start: u32, end: u32, rich: bool) -> Option<Located> {
    let multiline = GetWindowLongW(window, -16) as u32 & ES_MULTILINE != 0;
    let field = if multiline {
        None
    } else {
        // Rectangles go out in physical pixels.
        let _physical = Awareness::set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut rect = RECT::default();
        GetWindowRect(hwnd(window), &mut rect)
            .ok()
            .map(|_| ScreenRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            })
    };
    let word = if rich || !multiline {
        None
    } else {
        edit_word(window, start, end)
    };
    (word.is_some() || field.is_some()).then_some(Located { word, field })
}
/// The top-left of character `index`, in the control's client coordinates.
unsafe fn char_at(window: Handle, index: u32) -> Option<Point> {
    let packed =
        message_within(window, EM_POSFROMCHAR, index as usize, 0, LOCATE_TIMEOUT_MS).ok()?;
    // -1: the index is past the text.
    if packed as u32 == u32::MAX {
        return None;
    }
    Some(Point {
        x: (packed & 0xffff) as u16 as i16 as i32,
        y: ((packed >> 16) & 0xffff) as u16 as i16 as i32,
    })
}
/// How tall a line is: the step to the next line, or from the previous one. A line on its
/// own gives no step to measure.
unsafe fn line_height(window: Handle, start: u32, top: i32) -> Option<i32> {
    let line = message_within(
        window,
        EM_LINEFROMCHAR,
        start as usize,
        0,
        LOCATE_TIMEOUT_MS,
    )
    .ok()?;
    let step = |other: usize| -> Option<i32> {
        let index = message_within(window, EM_LINEINDEX, other, 0, LOCATE_TIMEOUT_MS).ok()?;
        let index = u32::try_from(index).ok()?;
        Some((char_at(window, index)?.y - top).abs())
    };
    step(line + 1)
        .or_else(|| line.checked_sub(1).and_then(step))
        .filter(|height| *height > 0)
}
unsafe fn edit_word(window: Handle, start: u32, end: u32) -> Option<ScreenRect> {
    let first = char_at(window, start)?;
    let height = line_height(window, start, first.y)?;
    // The character after the word gives its right edge on the same line; at the end of
    // the text or the line there is none, and the left edge stands in.
    let right = char_at(window, end)
        .filter(|after| after.y == first.y && after.x > first.x)
        .map_or(first.x, |after| after.x);
    let top_left = to_screen(window, first)?;
    let bottom_right = to_screen(
        window,
        Point {
            x: right,
            y: first.y + height,
        },
    )?;
    Some(ScreenRect {
        left: top_left.x,
        top: top_left.y,
        right: bottom_right.x,
        bottom: bottom_right.y,
    })
}
/// A point in the control's client area, in physical screen pixels whatever DPI awareness
/// the control's program runs with.
unsafe fn to_screen(window: Handle, point: Point) -> Option<Point> {
    let mut point = POINT {
        x: point.x,
        y: point.y,
    };
    {
        // Client to screen in the control's own coordinates...
        let _own = Awareness::set(GetWindowDpiAwarenessContext(hwnd(window)));
        if !ClientToScreen(hwnd(window), &mut point).as_bool() {
            return None;
        }
    }
    // ...then from those to physical pixels.
    LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd(window)), &mut point)
        .as_bool()
        .then_some(Point {
            x: point.x,
            y: point.y,
        })
}

#[cfg(test)]
#[path = "windows_edit_tests.rs"]
mod tests;
