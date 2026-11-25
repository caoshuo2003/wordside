use super::policy::selected_word;
pub use super::selection::Selection;
use super::{Located, ScreenRect};
use ::windows::Win32::{
    Foundation::{HWND, POINT},
    System::Ole::{
        SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetUBound, SafeArrayUnaccessData,
    },
    UI::{
        Accessibility::{
            IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationTextRange,
            UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_IsReadOnlyAttributeId,
            UIA_TextPatternId, UIA_CONTROLTYPE_ID,
        },
        HiDpi::{
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
    },
};
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum TextOrigin {
    Pointer(i32, i32),
    Focused,
    Clipboard(u32),
    ObservedClipboard(u32),
    PebrelClipboard(u32),
    Backup,
    Restore(Option<u32>),
    PebrelRestore(Option<u32>),
    #[cfg(test)]
    Window,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct TextRequest {
    pub pid: u32,
    pub window: isize,
    pub origin: TextOrigin,
    #[serde(default)]
    pub focus: isize,
}
// Fixed classifications only: never persist element names, runtime IDs or text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRejection {
    SourceProcessChanged,
    NativeForegroundChanged,
    NativeFocusChanged,
    NativeFocusForeignRoot,
    NativeRangeSourceChanged,
    AncestorForeignRoot,
    AncestorLimit,
    FinalForegroundChanged,
    FinalNativeFocusChanged,
    UiaFocusChanged,
    ElementUnavailable,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDiagnostics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_at: Option<ProviderRejection>,
    pub ancestor_count: usize,
    /// Where the source showed the word this read returned. Never serialized: the place
    /// goes to the card in `ProbeResult::located`, and the diagnostics file never has it.
    #[serde(skip)]
    pub located: Option<Located>,
}
impl ProviderDiagnostics {
    fn reject(&mut self, reason: ProviderRejection) -> Selection {
        self.rejected_at = Some(reason);
        Selection::SourceMismatch
    }
    fn native_result(&mut self, selection: Selection) -> Selection {
        if matches!(selection, Selection::SourceMismatch) {
            self.rejected_at = Some(ProviderRejection::NativeRangeSourceChanged);
        }
        selection
    }
    pub fn completed(mut self, selection: &Selection) -> Self {
        if !matches!(selection, Selection::SourceMismatch) {
            self.rejected_at = None;
        }
        // A place belongs to the word read with it, and to nothing else.
        if !matches!(selection, Selection::Word(_)) {
            self.located = None;
        }
        self
    }
    /// A native Edit read: its place, or for a RichEdit (which can't say) the place UI
    /// Automation gives for the same selection.
    unsafe fn native_located(
        &mut self,
        read: (Selection, Option<Located>),
        automation: &IUIAutomation,
        window: Handle,
    ) -> Selection {
        let (selection, located) = read;
        if let Selection::Word(word) = &selection {
            self.located = located.or_else(|| {
                let element = automation
                    .ElementFromHandle(HWND(window as *mut c_void))
                    .ok()?;
                located_in(
                    &element,
                    word,
                    std::time::Instant::now() + std::time::Duration::from_millis(150),
                )
            });
        }
        self.native_result(selection)
    }
}
type Handle = isize;
#[derive(Default)]
#[repr(C)]
struct FocusRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}
#[derive(Default)]
#[repr(C)]
struct GuiInfo {
    size: u32,
    flags: u32,
    active: Handle,
    focus: Handle,
    capture: Handle,
    menu: Handle,
    moving: Handle,
    caret: Handle,
    rect: FocusRect,
}
pub fn focus_matches(window: Handle, focus: Handle) -> bool {
    unsafe {
        if focus == 0 {
            return true;
        }
        let thread = GetWindowThreadProcessId(window, std::ptr::null_mut());
        if thread == 0 {
            return false;
        }
        let mut info = GuiInfo {
            size: std::mem::size_of::<GuiInfo>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(thread, &mut info) != 0 && info.focus == focus
    }
}
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Coord {
    x: i16,
    y: i16,
}
#[derive(Default)]
#[repr(C)]
struct SmallRect {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}
#[derive(Default)]
#[repr(C)]
struct ConsoleSelection {
    flags: u32,
    anchor: Coord,
    rect: SmallRect,
}
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    id: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    name: [u16; 260],
}
struct AttachedConsole;
impl Drop for AttachedConsole {
    fn drop(&mut self) {
        unsafe {
            FreeConsole();
        }
    }
}
#[link(name = "user32")]
extern "system" {
    fn GetClassNameW(window: Handle, name: *mut u16, max: i32) -> i32;
    fn GetAncestor(window: Handle, flags: u32) -> Handle;
    fn GetWindowThreadProcessId(window: Handle, pid: *mut u32) -> u32;
    fn GetForegroundWindow() -> Handle;
    fn GetGUIThreadInfo(thread: u32, info: *mut GuiInfo) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(process: u32) -> i32;
    fn FreeConsole() -> i32;
    fn GetConsoleSelectionInfo(info: *mut ConsoleSelection) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const c_void,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn ReadConsoleOutputCharacterW(
        handle: Handle,
        text: *mut u16,
        count: u32,
        start: Coord,
        read: *mut u32,
    ) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
}
fn console_selection(request: &TextRequest) -> Selection {
    unsafe {
        let mut clients = vec![request.pid];
        let snapshot = CreateToolhelp32Snapshot(2, 0);
        if snapshot != -1 {
            let mut entry: ProcessEntry = std::mem::zeroed();
            entry.size = std::mem::size_of::<ProcessEntry>() as u32;
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    if entry.parent == request.pid {
                        clients.push(entry.id);
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
        }
        for client in clients {
            if AttachConsole(client) == 0 {
                continue;
            }
            let _attached = AttachedConsole;
            let mut info = ConsoleSelection::default();
            if GetConsoleSelectionInfo(&mut info) == 0 {
                return Selection::ReadError("GetConsoleSelectionInfo".into());
            }
            if info.flags & 2 == 0 {
                return Selection::NoSelection;
            }
            let rect = info.rect;
            let width = i32::from(rect.right) - i32::from(rect.left) + 1;
            if rect.top != rect.bottom
                || rect.left < 0
                || rect.top < 0
                || !(1..=80).contains(&width)
            {
                return Selection::InvalidWord;
            }
            let path: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
            let output = CreateFileW(path.as_ptr(), 0x80000000, 3, std::ptr::null(), 3, 0, 0);
            if output == -1 {
                return Selection::ReadError("Open console output".into());
            }
            let mut text = [0u16; 80];
            let mut read = 0;
            let ok = ReadConsoleOutputCharacterW(
                output,
                text.as_mut_ptr(),
                width as u32,
                Coord {
                    x: rect.left,
                    y: rect.top,
                },
                &mut read,
            );
            CloseHandle(output);
            if ok == 0 || read != width as u32 {
                return Selection::ReadError("ReadConsoleOutputCharacterW".into());
            }
            return String::from_utf16(&text[..read as usize])
                .ok()
                .and_then(|text| selected_word(&text))
                .map(Selection::Word)
                .unwrap_or(Selection::InvalidWord);
        }
        Selection::ReadError("AttachConsole".into())
    }
}
fn uia_error(
    operation: &str,
    error: ::windows::core::Error,
    trace: &mut ProviderDiagnostics,
) -> Selection {
    let code = error.code().0 as u32;
    if code == ::windows::Win32::UI::Accessibility::UIA_E_TIMEOUT {
        Selection::Timeout
    } else if code == 0x80070005 {
        Selection::AccessDenied
    } else if code == ::windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE {
        trace.reject(ProviderRejection::ElementUnavailable)
    } else {
        Selection::ReadError(format!("{operation}: 0x{code:08x}"))
    }
}

// An empty accessibility range is not proof that a PDF's own selection is
// empty. Only a positively read-only document can use generic copy to check it.
// Editors (including empty rich-text ranges) must not copy a whole line instead.
fn empty_range(document: bool, editor: bool, read_only: Option<bool>) -> Option<Selection> {
    if editor || read_only == Some(false) {
        Some(Selection::NoSelection)
    } else if document && read_only == Some(true) {
        Some(Selection::Unreported)
    } else {
        None
    }
}
unsafe fn read_only(range: &IUIAutomationTextRange) -> Option<bool> {
    let value = range.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok()?;
    // Do not coerce UIA's Mixed/NotSupported sentinel or another VARIANT type.
    (value.vt() == ::windows::Win32::System::Variant::VT_BOOL)
        .then(|| bool::try_from(&value).ok())
        .flatten()
}

fn same_process(first: Handle, second: Handle) -> bool {
    unsafe {
        let (mut a, mut b) = (0u32, 0u32);
        GetWindowThreadProcessId(first, &mut a);
        GetWindowThreadProcessId(second, &mut b);
        a != 0 && a == b
    }
}
/// How many raw-view elements `from_element` walks up from the selection looking for the
/// source window before it gives up as a source mismatch. Chromium pages run deep: chat
/// text in the Claude desktop app sits 36-41 levels down (measured 2026-11-25), past the
/// 32 this used to be. Each level costs well under 1 ms, so 64 stays inside the read budget.
const ANCESTOR_LIMIT: usize = 64;
// Verify the unfiltered ancestor path belongs to this source before reading text.
// Browser renderers can have a different PID from the foreground root window.
unsafe fn from_element(
    automation: &IUIAutomation,
    first: IUIAutomationElement,
    window: Handle,
    original_focus: Handle,
    trace: &mut ProviderDiagnostics,
) -> Selection {
    let root = GetAncestor(window, 2);
    let root = if root == 0 { window } else { root };
    let target = match automation.ElementFromHandle(HWND(root as *mut c_void)) {
        Ok(value) => value,
        Err(error) => return uia_error("Source window", error, trace),
    };
    let walker = match automation.RawViewWalker() {
        Ok(value) => value,
        Err(error) => return uia_error("RawViewWalker", error, trace),
    };
    let mut cursor = first;
    let mut elements = Vec::new();
    let mut belongs = false;
    for _ in 0..ANCESTOR_LIMIT {
        trace.ancestor_count += 1;
        match cursor.CurrentIsPassword() {
            Ok(value) if value.as_bool() => return Selection::Protected,
            Ok(_) => {}
            Err(error) => return uia_error("IsPassword", error, trace),
        }
        let native = match cursor.CurrentNativeWindowHandle() {
            Ok(handle) => {
                let native = handle.0 as isize;
                if native != 0 {
                    let ancestor = GetAncestor(native, 2);
                    if native != root && ancestor != root {
                        // Chromium can park its accessibility host under a hidden top-level window
                        // of its own process (Chrome right after UIA starts). That tree cannot prove
                        // which window owns the selection: read nothing from it, but the verified
                        // source focus may still be copied. Another process remains a mismatch.
                        if same_process(native, root) {
                            return Selection::Unsupported;
                        }
                        return trace.reject(ProviderRejection::AncestorForeignRoot);
                    }
                }
                native
            }
            Err(error) => return uia_error("NativeWindowHandle", error, trace),
        };
        elements.push((cursor.clone(), native));
        match automation.CompareElements(&cursor, &target) {
            Ok(value) if value.as_bool() => {
                belongs = true;
                break;
            }
            Ok(_) => {}
            Err(error) => return uia_error("CompareElements", error, trace),
        }
        match walker.GetParentElement(&cursor) {
            Ok(parent) => cursor = parent,
            Err(error) => return uia_error("Parent element", error, trace),
        }
    }
    if !belongs {
        return trace.reject(ProviderRejection::AncestorLimit);
    }
    if original_focus != 0 {
        if let Some(read) = super::windows_edit::selected_edit_located(original_focus, root) {
            return trace.native_located(read, automation, original_focus);
        }
    }
    let mut supported = false;
    let mut editor = false;
    for (element, native) in elements {
        if native != 0 {
            if let Some(read) = super::windows_edit::selected_edit_located(native, root) {
                return trace.native_located(read, automation, native);
            }
        }
        let control = match element.CurrentControlType() {
            Ok(value) => value,
            Err(error) => return uia_error("Control type", error, trace),
        };
        editor |= control == UIA_EditControlTypeId;
        let pattern =
            match element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                Ok(value) => value,
                Err(error)
                    if matches!(
                        error.code().0 as u32,
                        0 | 0x80004002 | ::windows::Win32::UI::Accessibility::UIA_E_NOTSUPPORTED
                    ) =>
                {
                    continue
                }
                Err(error) => return uia_error("TextPattern", error, trace),
            };
        match pattern.SupportedTextSelection() {
            Ok(value) if value.0 == 0 => continue,
            Ok(_) => {}
            Err(error) => return uia_error("SupportedTextSelection", error, trace),
        }
        supported = true;
        let ranges = match pattern.GetSelection() {
            Ok(value) => value,
            Err(error) if error.code().0 == 0 => continue,
            Err(error) => return uia_error("GetSelection", error, trace),
        };
        let length = match ranges.Length() {
            Ok(value) => value,
            Err(error) => return uia_error("Selection count", error, trace),
        };
        if length == 0 {
            let readonly = pattern
                .DocumentRange()
                .ok()
                .and_then(|range| read_only(&range));
            if let Some(selection) =
                empty_range(control == UIA_DocumentControlTypeId, editor, readonly)
            {
                return selection;
            }
            continue;
        }
        if length != 1 {
            return Selection::InvalidWord;
        }
        let range = match ranges.GetElement(0) {
            Ok(value) => value,
            Err(error) => return uia_error("Selection range", error, trace),
        };
        let text = match range.GetText(101) {
            Ok(value) => value.to_string(),
            Err(error) => return uia_error("Selected text", error, trace),
        };
        if text.is_empty() {
            if let Some(selection) = empty_range(
                control == UIA_DocumentControlTypeId,
                editor,
                read_only(&range),
            ) {
                return selection;
            }
            continue;
        }
        if text.encode_utf16().count() > 100 {
            return Selection::InvalidWord;
        }
        return match selected_word(&text) {
            Some(word) => {
                trace.located = locate_range(&range, &element, control);
                Selection::Word(word)
            }
            None => Selection::InvalidWord,
        };
    }
    if supported {
        Selection::NoSelection
    } else {
        Selection::Unsupported
    }
}
/// Puts the thread in a DPI awareness context until dropped.
struct Awareness(DPI_AWARENESS_CONTEXT);
impl Awareness {
    unsafe fn physical() -> Self {
        Self(SetThreadDpiAwarenessContext(
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ))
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
/// The rectangles UI Automation gives as (left, top, width, height) quadruples: the first
/// line's, or None when it gives none (an off-screen or collapsed range).
fn first_line(values: &[f64]) -> Option<ScreenRect> {
    values
        .chunks_exact(4)
        .find(|quad| quad[2] > 0.0 && quad[3] > 0.0)
        .map(|quad| ScreenRect {
            left: quad[0].round() as i32,
            top: quad[1].round() as i32,
            right: (quad[0] + quad[2]).round() as i32,
            bottom: (quad[1] + quad[3]).round() as i32,
        })
}
/// A field of one line or so: the card goes under the field rather than under the word.
fn single_line(field: ScreenRect, word: ScreenRect) -> bool {
    field.bottom - field.top < 3 * (word.bottom - word.top)
}
/// Where `range`, just read as a word, is on screen in physical pixels. Anything that fails
/// leaves it unknown; nothing here changes what was read.
unsafe fn locate_range(
    range: &IUIAutomationTextRange,
    element: &IUIAutomationElement,
    control: UIA_CONTROLTYPE_ID,
) -> Option<Located> {
    let _physical = Awareness::physical();
    let array = range.GetBoundingRectangles().ok()?;
    if array.is_null() {
        return None;
    }
    let values = (|| {
        let last = SafeArrayGetUBound(array, 1).ok()?;
        let count = usize::try_from(last + 1).ok()?;
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data).ok()?;
        let values = std::slice::from_raw_parts(data as *const f64, count).to_vec();
        let _ = SafeArrayUnaccessData(array);
        Some(values)
    })();
    let _ = SafeArrayDestroy(array);
    let word = first_line(&values?)?;
    let field = if control == UIA_EditControlTypeId {
        element
            .CurrentBoundingRectangle()
            .ok()
            .map(|rect| ScreenRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            })
            .filter(|field| single_line(*field, word))
    } else {
        None
    };
    Some(Located {
        word: Some(word),
        field,
    })
}
/// Where `element`'s selection is, when that selection is still `word`: for a native
/// RichEdit, whose own messages can't say. Gives up once `deadline` has passed.
pub unsafe fn located_in(
    element: &IUIAutomationElement,
    word: &str,
    deadline: std::time::Instant,
) -> Option<Located> {
    let left = || (std::time::Instant::now() < deadline).then_some(());
    let pattern = element
        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        .ok()?;
    left()?;
    let ranges = pattern.GetSelection().ok()?;
    if ranges.Length().ok()? != 1 {
        return None;
    }
    let range = ranges.GetElement(0).ok()?;
    left()?;
    let text = range.GetText(101).ok()?.to_string();
    if selected_word(&text).as_deref() != Some(word) {
        return None;
    }
    let control = element.CurrentControlType().ok()?;
    left()?;
    locate_range(&range, element, control)
}
// Native ranges can be read without touching the clipboard or starting UIA.
// Only a focused, same-root HWND is eligible, rechecked after the range read.
pub fn native_selection(
    request: &TextRequest,
    trace: &mut ProviderDiagnostics,
) -> Option<Selection> {
    unsafe {
        if !matches!(request.origin, TextOrigin::Focused) || request.focus == 0 {
            return None;
        }
        let root = GetAncestor(request.window, 2);
        let root = if root == 0 { request.window } else { root };
        let rejection = || {
            let mut source_pid = 0;
            GetWindowThreadProcessId(root, &mut source_pid);
            let foreground = GetForegroundWindow();
            let active = GetAncestor(foreground, 2);
            if request.pid == 0 || source_pid != request.pid {
                Some(ProviderRejection::SourceProcessChanged)
            } else if (if active == 0 { foreground } else { active }) != root {
                Some(ProviderRejection::NativeForegroundChanged)
            } else if !focus_matches(root, request.focus) {
                Some(ProviderRejection::NativeFocusChanged)
            } else if GetAncestor(request.focus, 2) != root {
                Some(ProviderRejection::NativeFocusForeignRoot)
            } else {
                None
            }
        };
        if let Some(reason) = rejection() {
            return Some(trace.reject(reason));
        }
        let (selection, located) = super::windows_edit::selected_edit_located(request.focus, root)?;
        if matches!(selection, Selection::Word(_)) {
            trace.located = located;
        }
        Some(if let Some(reason) = rejection() {
            trace.reject(reason)
        } else {
            trace.native_result(selection)
        })
    }
}
#[cfg(test)]
pub fn selected_text(automation: &IUIAutomation, request: &TextRequest) -> Selection {
    selected_text_diagnosed(automation, request, &mut ProviderDiagnostics::default())
}
pub fn selected_text_diagnosed(
    automation: &IUIAutomation,
    request: &TextRequest,
    trace: &mut ProviderDiagnostics,
) -> Selection {
    unsafe {
        let root = GetAncestor(request.window, 2);
        let root = if root == 0 { request.window } else { root };
        let mut source_pid = 0;
        GetWindowThreadProcessId(root, &mut source_pid);
        if request.pid == 0 || source_pid != request.pid {
            return trace.reject(ProviderRejection::SourceProcessChanged);
        }
        if matches!(
            request.origin,
            TextOrigin::Focused | TextOrigin::Pointer(..)
        ) {
            let foreground = GetForegroundWindow();
            let active = GetAncestor(foreground, 2);
            if (if active == 0 { foreground } else { active }) != root {
                return trace.reject(ProviderRejection::NativeForegroundChanged);
            }
            if !focus_matches(root, request.focus) {
                return trace.reject(ProviderRejection::NativeFocusChanged);
            }
            if request.focus != 0 {
                let focus_root = GetAncestor(request.focus, 2);
                if request.focus != root && focus_root != root {
                    return trace.reject(ProviderRejection::NativeFocusForeignRoot);
                }
            }
        }
        if let TextOrigin::Clipboard(sequence) = request.origin {
            return super::windows_copy::read_copied(request, sequence, &mut Default::default())
                .selection;
        }
        let mut class = [0u16; 64];
        let length = GetClassNameW(request.window, class.as_mut_ptr(), 64);
        if length > 0 && String::from_utf16_lossy(&class[..length as usize]) == "ConsoleWindowClass"
        {
            return console_selection(request);
        }
        let first = match request.origin {
            TextOrigin::Pointer(x, y) => automation.ElementFromPoint(POINT { x, y }),
            TextOrigin::Focused => automation.GetFocusedElement(),
            TextOrigin::Clipboard(_)
            | TextOrigin::ObservedClipboard(_)
            | TextOrigin::PebrelClipboard(_)
            | TextOrigin::Backup
            | TextOrigin::Restore(_)
            | TextOrigin::PebrelRestore(_) => {
                unreachable!("clipboard operations are dispatched before UIA")
            }
            #[cfg(test)]
            TextOrigin::Window => automation.ElementFromHandle(HWND(request.window as *mut c_void)),
        };
        match first {
            Ok(element) => {
                let original = element.clone();
                let result = from_element(
                    automation,
                    element,
                    request.window,
                    if matches!(request.origin, TextOrigin::Focused) {
                        request.focus
                    } else {
                        0
                    },
                    trace,
                );
                if matches!(
                    request.origin,
                    TextOrigin::Focused | TextOrigin::Pointer(..)
                ) && result != Selection::Protected
                {
                    if GetForegroundWindow() != root {
                        return trace.reject(ProviderRejection::FinalForegroundChanged);
                    }
                    if !focus_matches(root, request.focus) {
                        return trace.reject(ProviderRejection::FinalNativeFocusChanged);
                    }
                }
                if matches!(request.origin, TextOrigin::Focused) && result != Selection::Protected {
                    let current = match automation.GetFocusedElement() {
                        Ok(value) => value,
                        Err(error) => return uia_error("Current focus", error, trace),
                    };
                    match automation.CompareElements(&original, &current) {
                        Ok(value) if value.as_bool() => {}
                        Ok(_) => return trace.reject(ProviderRejection::UiaFocusChanged),
                        Err(error) => return uia_error("Focus identity", error, trace),
                    }
                }
                result
            }
            Err(error) => uia_error("Source element", error, trace),
        }
    }
}

#[cfg(test)]
mod semantics_tests {
    use super::*;
    // Catches a rectangle taken from the wrong quadruple, unrounded, or from an empty
    // first line; and a tall editor mistaken for a one-line field.
    #[test]
    fn the_word_is_the_first_line_ui_automation_gives() {
        assert_eq!(first_line(&[]), None);
        assert_eq!(first_line(&[1.0, 2.0, 3.0]), None, "not a whole quadruple");
        assert_eq!(
            first_line(&[10.4, 20.6, 50.0, 18.0]),
            Some(ScreenRect {
                left: 10,
                top: 21,
                right: 60,
                bottom: 39
            })
        );
        // A collapsed first line, then a word wrapped over two lines: the first real one.
        assert_eq!(
            first_line(&[5.0, 5.0, 0.0, 18.0, 300.0, 40.0, 30.0, 18.0, 0.0, 58.0, 25.0, 18.0]),
            Some(ScreenRect {
                left: 300,
                top: 40,
                right: 330,
                bottom: 58
            })
        );
        let word = ScreenRect {
            left: 0,
            top: 0,
            right: 40,
            bottom: 18,
        };
        let field = |height| ScreenRect {
            left: 0,
            top: 0,
            right: 400,
            bottom: height,
        };
        assert!(single_line(field(30), word));
        assert!(single_line(field(53), word));
        assert!(
            !single_line(field(54), word),
            "three lines tall is an editor"
        );
    }
    // Catches the word's place leaking into capture-status.json or outliving its word.
    #[test]
    fn a_place_never_reaches_the_diagnostics_or_another_result() {
        let place = Located {
            word: Some(ScreenRect {
                left: 1234,
                top: 567,
                right: 1300,
                bottom: 590,
            }),
            field: None,
        };
        let detail = ProviderDiagnostics {
            located: Some(place),
            ..Default::default()
        };
        let json = serde_json::to_string(&detail).unwrap();
        assert!(
            !json.contains("1234") && !json.contains("located"),
            "{json}"
        );
        assert_eq!(
            detail.completed(&Selection::Word("runtime".into())).located,
            Some(place)
        );
        for other in [
            Selection::NoSelection,
            Selection::SourceMismatch,
            Selection::InvalidWord,
        ] {
            assert_eq!(detail.completed(&other).located, None, "{other:?}");
        }
    }
    #[test]
    fn provider_trace_only_attributes_the_final_source_mismatch() {
        let mut detail = ProviderDiagnostics::default();
        assert_eq!(
            detail.reject(ProviderRejection::AncestorLimit),
            Selection::SourceMismatch
        );
        assert_eq!(
            detail.native_result(Selection::SourceMismatch),
            Selection::SourceMismatch
        );
        assert_eq!(
            detail.rejected_at,
            Some(ProviderRejection::NativeRangeSourceChanged)
        );
        assert!(detail
            .completed(&Selection::SourceMismatch)
            .rejected_at
            .is_some());
        for outcome in [
            Selection::Timeout,
            Selection::ReadError("private OS detail".into()),
            Selection::Protected,
            Selection::NoSelection,
            Selection::Word("private word".into()),
        ] {
            assert!(
                detail.completed(&outcome).rejected_at.is_none(),
                "a later non-source result must not retain an earlier source rejection"
            );
        }
    }
    #[test]
    fn read_only_document_empty_range_is_unknown_and_requires_copy_verification() {
        let result = empty_range(true, false, Some(true)).unwrap();
        assert_eq!(result, Selection::Unreported);
        assert!(super::super::copy_policy::should_verify(&result));
    }
    #[test]
    fn empty_editors_never_borrow_a_read_only_ancestor_or_copy_a_whole_line() {
        for read_only in [Some(true), Some(false), None] {
            let result = empty_range(true, true, read_only).unwrap();
            assert_eq!(result, Selection::NoSelection);
            assert!(!super::super::copy_policy::should_verify(&result));
        }
        assert_eq!(
            empty_range(true, false, Some(false)),
            Some(Selection::NoSelection)
        );
    }
    #[test]
    fn mixed_unknown_or_non_document_empty_ranges_do_not_authorize_copy() {
        for document in [false, true] {
            assert_eq!(empty_range(document, false, None), None);
        }
        assert_eq!(empty_range(false, false, Some(true)), None);
    }
    #[test]
    fn readonly_attribute_accepts_only_real_variant_booleans() {
        use ::windows::Win32::System::Variant::{VARIANT, VT_BOOL};
        let yes = VARIANT::from(true);
        let no = VARIANT::from(false);
        let numeric = VARIANT::from(1i32);
        assert_eq!(yes.vt(), VT_BOOL);
        assert_eq!(bool::try_from(&yes).ok(), Some(true));
        assert_eq!(bool::try_from(&no).ok(), Some(false));
        assert_ne!(numeric.vt(), VT_BOOL);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ::windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use ::windows::Win32::UI::Accessibility::CUIAutomation;
    use std::{
        io::{BufRead, Write},
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::Duration,
    };
    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        window: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        x: i32,
        y: i32,
        private: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *const c_void,
        ) -> isize;
        fn DestroyWindow(window: isize) -> i32;
        fn SendMessageW(window: isize, message: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(message: *mut Msg, window: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(message: *const Msg) -> i32;
        fn DispatchMessageW(message: *const Msg) -> isize;
        fn PostThreadMessageW(thread: u32, message: u32, wparam: usize, lparam: isize) -> i32;
        fn GetForegroundWindow() -> isize;
        fn GetClipboardSequenceNumber() -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryExW(name: *const u16, file: isize, flags: u32) -> isize;
        fn FreeLibrary(module: isize) -> i32;
    }
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    struct Fixture {
        root: isize,
        other: isize,
        edit: isize,
        password: isize,
        rename: isize,
        thread: u32,
        join: Option<std::thread::JoinHandle<()>>,
        pauses: mpsc::Receiver<()>,
    }
    impl Fixture {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel();
            let (pause_tx, pauses) = mpsc::channel();
            let join = std::thread::spawn(move || unsafe {
                let class = wide("STATIC");
                let title = wide("WordSide-isolated-selection-test");
                // Off-screen, tool/no-activate windows. No user focus, mouse or clipboard changes.
                let root = CreateWindowExW(
                    0x08000080,
                    class.as_ptr(),
                    title.as_ptr(),
                    0x90000000,
                    -30000,
                    -30000,
                    400,
                    220,
                    0,
                    0,
                    0,
                    std::ptr::null(),
                );
                let other = CreateWindowExW(
                    0x08000080,
                    class.as_ptr(),
                    title.as_ptr(),
                    0x90000000,
                    -30000,
                    -30200,
                    400,
                    160,
                    0,
                    0,
                    0,
                    std::ptr::null(),
                );
                let rich = LoadLibraryExW(wide("msftedit.dll").as_ptr(), 0, 0x800);
                assert_ne!(rich, 0);
                let edit = CreateWindowExW(
                    0,
                    wide("RICHEDIT50W").as_ptr(),
                    wide("terminal").as_ptr(),
                    0x50000804,
                    10,
                    10,
                    300,
                    60,
                    root,
                    0,
                    0,
                    std::ptr::null(),
                );
                let password = CreateWindowExW(
                    0,
                    wide("EDIT").as_ptr(),
                    wide("secretword").as_ptr(),
                    0x50000020,
                    10,
                    90,
                    300,
                    30,
                    root,
                    0,
                    0,
                    std::ptr::null(),
                );
                let rename = CreateWindowExW(
                    0,
                    wide("EDIT").as_ptr(),
                    wide("my runtime notes.txt").as_ptr(),
                    0x50000080,
                    10,
                    135,
                    300,
                    30,
                    root,
                    0,
                    0,
                    std::ptr::null(),
                );
                SendMessageW(edit, 0xB1, 0, 8);
                SendMessageW(password, 0xB1, 0, 10);
                SendMessageW(rename, 0xB1, 3, 10);
                tx.send((root, other, edit, password, rename, GetCurrentThreadId()))
                    .unwrap();
                let mut message = Msg::default();
                while GetMessageW(&mut message, 0, 0, 0) > 0 {
                    if message.message == 0x8001 {
                        pause_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(650));
                        continue;
                    }
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                DestroyWindow(root);
                DestroyWindow(other);
                FreeLibrary(rich);
            });
            let (root, other, edit, password, rename, thread) =
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(root != 0 && other != 0 && edit != 0 && password != 0 && rename != 0);
            Self {
                root,
                other,
                edit,
                password,
                rename,
                thread,
                join: Some(join),
                pauses,
            }
        }
        fn pause(&self) {
            unsafe {
                assert_ne!(PostThreadMessageW(self.thread, 0x8001, 0, 0), 0);
            }
            self.pauses.recv_timeout(Duration::from_secs(2)).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                PostThreadMessageW(self.thread, 0x12, 0, 0);
            }
            if let Some(join) = self.join.take() {
                join.join().unwrap();
            }
        }
    }
    // Probe an external process, matching the real capture boundary. RichEdit
    // provides the UIA text pattern; the password fixture stays a plain Win32 edit.
    // Keep native UIA fixture lifetimes separate so independent tests cannot
    // initialise or tear down identical off-screen providers at the same time.
    // Test-only isolation; this does not serialize product lookup requests.
    static NATIVE_FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    pub(crate) struct ExternalFixture {
        pub root: isize,
        pub other: isize,
        pub edit: isize,
        pub password: isize,
        pub rename: isize,
        pub pid: u32,
        output: std::io::BufReader<std::process::ChildStdout>,
        child: Child,
        _fixture_guard: std::sync::MutexGuard<'static, ()>,
    }
    impl ExternalFixture {
        pub fn new() -> Self {
            let fixture_guard = NATIVE_FIXTURE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "capture::windows_text::tests::fixture_process",
                    "--nocapture",
                ])
                .env("WORDSIDE_NATIVE_FIXTURE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            let mut handles = None;
            while output.read_line(&mut line).unwrap() > 0 {
                if let Some(data) = line.trim().strip_prefix("WORDSIDE_FIXTURE ") {
                    handles = Some(
                        data.split_whitespace()
                            .map(|value| value.parse::<isize>().unwrap())
                            .collect::<Vec<_>>(),
                    );
                    break;
                }
                line.clear();
            }
            let handles = handles.expect("native fixture must announce its windows");
            assert_eq!(handles.len(), 5);
            let pid = child.id();
            Self {
                root: handles[0],
                other: handles[1],
                edit: handles[2],
                password: handles[3],
                rename: handles[4],
                pid,
                output,
                child,
                _fixture_guard: fixture_guard,
            }
        }
        pub fn pause(&mut self) {
            let input = self.child.stdin.as_mut().unwrap();
            input.write_all(b"pause\n").unwrap();
            input.flush().unwrap();
            let mut line = String::new();
            loop {
                assert!(self.output.read_line(&mut line).unwrap() > 0);
                if line.trim() == "WORDSIDE_FIXTURE_PAUSED" {
                    break;
                }
                line.clear();
            }
        }
    }
    impl Drop for ExternalFixture {
        fn drop(&mut self) {
            if let Some(mut input) = self.child.stdin.take() {
                let _ = input.write_all(b"exit\n");
            }
            let _ = std::io::copy(&mut self.output, &mut std::io::sink());
            let _ = self.child.wait();
        }
    }
    #[test]
    #[ignore = "isolated subprocess used by the native selection probe"]
    fn fixture_process() {
        if std::env::var("WORDSIDE_NATIVE_FIXTURE").as_deref() != Ok("1") {
            return;
        }
        let fixture = Fixture::new();
        println!(
            "WORDSIDE_FIXTURE {} {} {} {} {}",
            fixture.root, fixture.other, fixture.edit, fixture.password, fixture.rename
        );
        std::io::stdout().flush().unwrap();
        let input = std::io::stdin();
        for line in input.lock().lines() {
            if line.unwrap() == "pause" {
                fixture.pause();
                println!("WORDSIDE_FIXTURE_PAUSED");
                std::io::stdout().flush().unwrap();
            } else {
                break;
            }
        }
        drop(fixture);
    }
    // Catches an ancestor walk too short for deep pages: in the Claude desktop app
    // (Chromium) chat text sits 36-41 raw-view levels below its window, so with a
    // 32-level walk every selection there was refused as a source mismatch (2026-11-25).
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn selection_deep_below_its_window_still_belongs_to_it() {
        const NESTED: usize = 44;
        let _guard = NATIVE_FIXTURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || unsafe {
            let class = wide("STATIC");
            let title = wide("WordSide-deep-selection-test");
            // Off-screen tool/no-activate window, as in `Fixture`.
            let root = CreateWindowExW(
                0x08000080,
                class.as_ptr(),
                title.as_ptr(),
                0x90000000,
                -30000,
                -30000,
                400,
                220,
                0,
                0,
                0,
                std::ptr::null(),
            );
            let mut parent = root;
            for _ in 0..NESTED {
                parent = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    0x50000000,
                    0,
                    0,
                    400,
                    220,
                    parent,
                    0,
                    0,
                    std::ptr::null(),
                );
                assert_ne!(parent, 0);
            }
            let rich = LoadLibraryExW(wide("msftedit.dll").as_ptr(), 0, 0x800);
            assert_ne!(rich, 0);
            let edit = CreateWindowExW(
                0,
                wide("RICHEDIT50W").as_ptr(),
                wide("terminal").as_ptr(),
                0x50000804,
                10,
                10,
                300,
                60,
                parent,
                0,
                0,
                std::ptr::null(),
            );
            SendMessageW(edit, 0xB1, 0, 8);
            tx.send((root, edit, GetCurrentThreadId())).unwrap();
            let mut message = Msg::default();
            while GetMessageW(&mut message, 0, 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            DestroyWindow(root);
            FreeLibrary(rich);
        });
        let (root, edit, thread) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(root != 0 && edit != 0);
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
                let element = automation
                    .ElementFromHandle(HWND(edit as *mut c_void))
                    .unwrap();
                let mut trace = ProviderDiagnostics::default();
                let result = from_element(&automation, element, root, 0, &mut trace);
                assert_eq!(
                    (result, trace.rejected_at),
                    (Selection::Word("terminal".into()), None),
                    "a selection {} windows below its top-level window must still be read; \
                     walked {} elements",
                    NESTED + 1,
                    trace.ancestor_count
                );
            }
            CoUninitialize();
            PostThreadMessageW(thread, 0x12, 0, 0);
        }
        join.join().unwrap();
    }
    // Catches a RichEdit word (Notepad's kind of control) read natively but placed nowhere,
    // or placed in the fixture's own unscaled coordinates: it runs without DPI awareness, so
    // above 100% those are smaller than the screen's physical pixels.
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn rich_edit_word_is_located_through_ui_automation_in_physical_pixels() {
        use ::windows::Win32::{
            Foundation::RECT,
            UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::GetWindowRect},
        };
        unsafe {
            let fixture = ExternalFixture::new();
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
                let element = automation
                    .ElementFromHandle(HWND(fixture.edit as *mut c_void))
                    .unwrap();
                let mut trace = ProviderDiagnostics::default();
                assert_eq!(
                    from_element(&automation, element.clone(), fixture.root, 0, &mut trace),
                    Selection::Word("terminal".into())
                );
                let located = trace.located.expect("the RichEdit word has a place");
                let word = located.word.unwrap();
                let field = {
                    let _physical = Awareness::physical();
                    let mut rect = RECT::default();
                    GetWindowRect(HWND(fixture.edit as *mut c_void), &mut rect).unwrap();
                    rect
                };
                println!("word {word:?} field {field:?} located {located:?}");
                assert!(
                    field.left <= word.left
                        && word.right <= field.right
                        && field.top <= word.top
                        && word.bottom <= field.bottom,
                    "word {word:?} inside the control {field:?}"
                );
                // The fixture's control is 60 of its own pixels tall; physically that is
                // scaled by the monitor's DPI, and the word's line is a good part of it.
                let scale = (field.bottom - field.top) as f32 / 60.0;
                println!(
                    "scale {scale} dpi-for-window {}",
                    GetDpiForWindow(HWND(fixture.edit as *mut c_void))
                );
                let height = (word.bottom - word.top) as f32;
                assert!(height >= 12.0 * scale, "a line at this scale: {height} px");
                let soon = || std::time::Instant::now() + Duration::from_secs(1);
                assert_eq!(
                    located_in(&element, "runtime", soon()),
                    None,
                    "a place is only given for the same selection"
                );
                for run in ["first", "again"] {
                    let started = std::time::Instant::now();
                    assert!(located_in(&element, "terminal", soon()).is_some());
                    println!("located_in, {run}: {:?}", started.elapsed());
                }
                assert_eq!(
                    located_in(&element, "terminal", std::time::Instant::now()),
                    None,
                    "no time left, no place"
                );
            }
            CoUninitialize();
        }
    }
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn plain_rename_edit_keeps_only_selected_word() {
        unsafe {
            let fixture = ExternalFixture::new();
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
                let request = TextRequest {
                    pid: fixture.pid,
                    window: fixture.rename,
                    origin: TextOrigin::Window,
                    focus: 0,
                };
                assert_eq!(
                    selected_text(&automation, &request),
                    Selection::Word("runtime".into()),
                    "selected substring in a plain rename EDIT must be readable without copying"
                );
                let root = automation
                    .ElementFromHandle(HWND(fixture.root as *mut c_void))
                    .unwrap();
                assert_eq!(
                    from_element(
                        &automation,
                        root,
                        fixture.root,
                        fixture.rename,
                        &mut ProviderDiagnostics::default()
                    ),
                    Selection::Word("runtime".into()),
                    "original native focus must work even when the UIA element is its parent"
                );
                let root = automation
                    .ElementFromHandle(HWND(fixture.root as *mut c_void))
                    .unwrap();
                assert_eq!(
                    from_element(
                        &automation,
                        root,
                        fixture.root,
                        fixture.password,
                        &mut ProviderDiagnostics::default()
                    ),
                    Selection::Protected,
                    "native focus must retain password protection"
                );
                let root = automation
                    .ElementFromHandle(HWND(fixture.other as *mut c_void))
                    .unwrap();
                assert_eq!(
                    from_element(
                        &automation,
                        root,
                        fixture.other,
                        fixture.rename,
                        &mut ProviderDiagnostics::default()
                    ),
                    Selection::SourceMismatch,
                    "native focus cannot borrow another source root"
                );
                let (mut start, mut end) = (0u32, 0u32);
                SendMessageW(
                    fixture.rename,
                    0xb0,
                    &mut start as *mut u32 as usize,
                    &mut end as *mut u32 as isize,
                );
                assert_eq!(
                    (start, end),
                    (3, 10),
                    "reading must retain the exact original selection"
                );
                let mut text = [0u16; 128];
                let count =
                    SendMessageW(fixture.rename, 0xd, text.len(), text.as_mut_ptr() as isize);
                assert_eq!(
                    String::from_utf16(&text[..count as usize]).unwrap(),
                    "my runtime notes.txt",
                    "reading must not modify the filename"
                );
            }
            CoUninitialize();
            assert_ne!(GetForegroundWindow(), fixture.root);
            drop(fixture);
        }
    }
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn ordinary_edit_unicode_filter_password_and_long_offsets() {
        unsafe {
            let fixture = ExternalFixture::new();
            let read =
                || super::super::windows_edit::selected_edit(fixture.rename, fixture.root).unwrap();
            assert_eq!(
                super::super::windows_edit::selected_edit(fixture.edit, fixture.root),
                Some(Selection::Word("terminal".into())),
                "RichEdit has an exact native range and does not require clipboard verification"
            );
            assert_eq!(
                super::super::windows_edit::selected_edit(fixture.rename, fixture.other),
                Some(Selection::SourceMismatch)
            );
            assert_eq!(
                super::super::windows_edit::selected_edit(fixture.password, fixture.root),
                Some(Selection::Protected)
            );
            for (value, start, end, expected) in [
                (
                    "中文🧪 runtime suffix.txt".to_string(),
                    5,
                    12,
                    Selection::Word("runtime".into()),
                ),
                (
                    "notes (runtime),.txt".to_string(),
                    6,
                    16,
                    Selection::Word("runtime".into()),
                ),
                (
                    "C:\\Users\\Admin".to_string(),
                    0,
                    14,
                    Selection::InvalidWord,
                ),
                ("foo\r\nbar".to_string(), 0, 8, Selection::InvalidWord),
                ("x".repeat(81), 0, 81, Selection::InvalidWord),
                ("中文🧪 runtime".to_string(), 2, 3, Selection::InvalidWord),
                (
                    " ".repeat(70_000) + "runtime suffix.txt",
                    70_000,
                    70_007,
                    Selection::Word("runtime".into()),
                ),
            ] {
                SendMessageW(fixture.rename, 0xc, 0, wide(&value).as_ptr() as isize);
                SendMessageW(fixture.rename, 0xb1, start, end);
                assert_eq!(read(), expected, "native EDIT range {start}..{end}");
            }
            SendMessageW(fixture.rename, 0xb1, 0, 0);
            assert_eq!(
                read(),
                Selection::NoSelection,
                "an insertion point cannot borrow a previous or parent selection"
            );
            SendMessageW(fixture.rename, 0xcc, '*' as usize, 0);
            SendMessageW(fixture.rename, 0xb1, 70_000, 70_007);
            assert_eq!(
                read(),
                Selection::Protected,
                "runtime masking must prevent reading"
            );
            assert_ne!(GetForegroundWindow(), fixture.root);
            drop(fixture);
        }
    }
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn unresponsive_native_edit_times_out_then_recovers() {
        let mut fixture = ExternalFixture::new();
        fixture.pause();
        let started = std::time::Instant::now();
        assert_eq!(
            super::super::windows_edit::selected_edit(fixture.rename, fixture.root),
            Some(Selection::Timeout),
            "a paused external message loop must not hang the reader"
        );
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "the native message should observe its 150ms budget, not the entire source stall"
        );
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(
            super::super::windows_edit::selected_edit(fixture.rename, fixture.root),
            Some(Selection::Word("runtime".into())),
            "selection remains readable when the same source resumes"
        );
    }
    #[test]
    #[ignore = "live fixture: opens native windows; run by hand"]
    fn native_text_controls_selection_owner_password_and_filtering() {
        unsafe {
            let clipboard = GetClipboardSequenceNumber();
            let fixture = ExternalFixture::new();
            assert_ne!(
                GetForegroundWindow(),
                fixture.root,
                "offscreen fixture must not activate"
            );
            assert_ne!(GetForegroundWindow(), fixture.other);
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
                let read = |window| {
                    selected_text(
                        &automation,
                        &TextRequest {
                            pid: fixture.pid,
                            window,
                            origin: TextOrigin::Window,
                            focus: 0,
                        },
                    )
                };
                let edit = automation
                    .ElementFromHandle(HWND(fixture.edit as *mut c_void))
                    .unwrap();
                assert!(
                    edit.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                        .is_ok(),
                    "isolated RichEdit fixture must expose TextPattern"
                );
                assert_eq!(read(fixture.edit), Selection::Word("terminal".into()));
                assert_eq!(
                    read(fixture.other),
                    Selection::Unsupported,
                    "static control must be distinguished from an empty selectable control"
                );
                assert_eq!(
                    selected_text(
                        &automation,
                        &TextRequest {
                            pid: fixture.pid.wrapping_add(1),
                            window: fixture.edit,
                            origin: TextOrigin::Window,
                            focus: 0
                        }
                    ),
                    Selection::SourceMismatch,
                    "stale process identity must be refused"
                );
                assert_eq!(
                    selected_text(
                        &automation,
                        &TextRequest {
                            pid: fixture.pid,
                            window: fixture.edit,
                            origin: TextOrigin::Focused,
                            focus: fixture.other
                        }
                    ),
                    Selection::SourceMismatch,
                    "manual capture cannot borrow an inactive or foreign focus"
                );
                let element = automation
                    .ElementFromHandle(HWND(fixture.edit as *mut c_void))
                    .unwrap();
                let mut trace = ProviderDiagnostics::default();
                assert_eq!(from_element(&automation,element,fixture.other,0,&mut trace),Selection::Unsupported,"a same-process foreign root lends no text; only a copy from the verified focus may read it");
                assert_eq!(trace.rejected_at, None);
                let local = Fixture::new();
                let element = automation
                    .ElementFromHandle(HWND(fixture.edit as *mut c_void))
                    .unwrap();
                let mut trace = ProviderDiagnostics::default();
                assert_eq!(
                    from_element(&automation, element, local.root, 0, &mut trace),
                    Selection::SourceMismatch,
                    "another process's window must not borrow this selection"
                );
                assert_eq!(
                    trace.rejected_at,
                    Some(ProviderRejection::AncestorForeignRoot)
                );
                drop(local);
                assert_eq!(read(fixture.password), Selection::Protected);
                SendMessageW(fixture.edit, 0xB1, 0, 0);
                // This fixture is ES_READONLY and exposes a Document TextPattern. An empty
                // range is deliberately unknown until copy verification, as in PDF readers.
                assert_eq!(
                    read(fixture.edit),
                    Selection::Unreported,
                    "an empty read-only document must not publish text without verification"
                );
                for (value, expected) in [
                    ("(runtime),", Selection::Word("runtime".into())),
                    ("foo\r\nbar", Selection::InvalidWord),
                    ("C:\\Users\\Admin", Selection::InvalidWord),
                    ("x".repeat(120).as_str(), Selection::InvalidWord),
                ] {
                    SendMessageW(fixture.edit, 0x0C, 0, wide(value).as_ptr() as isize);
                    SendMessageW(fixture.edit, 0xB1, 0, -1);
                    assert_eq!(read(fixture.edit), expected, "{value}");
                }
            }
            CoUninitialize();
            assert_ne!(GetForegroundWindow(), fixture.root);
            assert_ne!(GetForegroundWindow(), fixture.other);
            drop(fixture);
            if GetClipboardSequenceNumber() != clipboard {
                eprintln!("Clipboard changed outside this read-only fixture during the probe.");
            }
        }
    }
}
