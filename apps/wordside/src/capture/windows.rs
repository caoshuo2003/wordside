use super::compatibility::{allows_fallback, Capture, Input, Intent, Snapshot, Source};
use super::input::{Event, Kind, Observer};
use super::policy::{copy_chord, permits_source};
use super::timing::{Activity, Released};
use super::windows_text::{focus_matches, TextOrigin, TextRequest};
use super::*;
use super::{
    hotkey::Driver,
    probe::{ProbeRequest, Worker},
    selection::Selection,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, Receiver, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};
type Handle = isize;
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}
#[derive(Default)]
#[repr(C)]
struct Rect {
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
    rect: Rect,
}
#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(key: i32) -> i16;
    fn GetDoubleClickTime() -> u32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn GetForegroundWindow() -> Handle;
    fn GetAncestor(window: Handle, flags: u32) -> Handle;
    fn GetWindowThreadProcessId(window: Handle, pid: *mut u32) -> u32;
    fn GetClipboardSequenceNumber() -> u32;
    fn GetGUIThreadInfo(thread: u32, info: *mut GuiInfo) -> i32;
    fn GetClipboardOwner() -> Handle;
    fn GetWindowRect(window: Handle, rect: *mut Rect) -> i32;
    fn IsWindowVisible(window: Handle) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        name: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}
/// The source program's executable name, for `Card::captured`. Empty if Windows won't say.
fn source_app(pid: u32) -> SourceApp {
    // PROCESS_QUERY_LIMITED_INFORMATION: enough for the image name, even of most
    // elevated programs.
    let process = unsafe { OpenProcess(0x1000, 0, pid) };
    if process == 0 {
        return SourceApp::default();
    }
    let mut image = [0u16; 1024];
    let mut length = image.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, image.as_mut_ptr(), &mut length) };
    unsafe {
        CloseHandle(process);
    }
    if ok == 0 {
        return SourceApp::default();
    }
    SourceApp(app_name(&String::from_utf16_lossy(
        &image[..length as usize],
    )))
}
/// `C:\Program Files\Foo\Foo.EXE` → `foo.exe`.
fn app_name(image: &str) -> String {
    image
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_lowercase()
}
fn pid(window: Handle) -> u32 {
    let mut value = 0;
    unsafe {
        GetWindowThreadProcessId(window, &mut value);
    }
    value
}
fn source_process(window: Handle) -> Option<u32> {
    let id = pid(window);
    permits_source(id, std::process::id()).then_some(id)
}
fn inside(window: Handle, p: Point) -> bool {
    let mut r = Rect::default();
    unsafe {
        GetWindowRect(window, &mut r) != 0
            && p.x >= r.left
            && p.x < r.right
            && p.y >= r.top
            && p.y < r.bottom
    }
}
/// Hands a finished capture to the card on the window's thread. The reply says whether it
/// was consumed (published or rejected for good); `false` asks to try again later.
fn show(
    bridge: &Arc<Bridge>,
    point: Point,
    serial: u64,
    manual: bool,
    expected_epoch: u64,
    source: Handle,
    source_pid: u32,
    focus: Handle,
    compatibility: Option<Snapshot>,
    input_guard: Option<(Arc<AtomicU64>, u64)>,
    release: Option<(Activity, u64)>,
    selection: Selection,
    located: Option<Located>,
) -> Receiver<bool> {
    let (tx, reply) = channel();
    let state = bridge.clone();
    (bridge.post)(Box::new(move |card: &mut dyn Card| {
        let consumed = (|| {
            if state.capture_epoch.load(Ordering::SeqCst) != expected_epoch
                || state.capture_serial.load(Ordering::SeqCst) != serial
                || root_window(unsafe { GetForegroundWindow() }) != source
                || pid(source) != source_pid
            {
                return true;
            }
            if matches!(selection, Selection::Word(_)) && !focus_matches(source, focus) {
                return true;
            }
            if input_guard.as_ref().is_some_and(|(generation, expected)| {
                generation.load(Ordering::SeqCst) != *expected
            }) {
                return true;
            }
            if compatibility.as_ref().is_some_and(|value| {
                !value.valid_at(unsafe { GetClipboardSequenceNumber() }, Instant::now())
            }) {
                return true;
            }
            if !publication_ready(release.as_ref()) || !sampled_released() {
                return false;
            }
            // The card places itself (unless pinned) and shows without taking the focus.
            let at = (point.x, point.y);
            match &selection {
                Selection::Word(word) => card.captured(
                    word,
                    Anchor::new(at, located),
                    source_app(source_pid),
                    manual,
                ),
                failure => {
                    let (code, _) = failure
                        .failure()
                        .expect("failed capture has a user message");
                    card.capture_failed(code, at, manual);
                }
            }
            true
        })();
        let _ = tx.send(consumed);
    }));
    reply
}

#[derive(Clone)]
struct Awaiting {
    serial: u64,
    pid: u32,
    window: Handle,
    point: Point,
    epoch: u64,
    manual: bool,
    focus: Handle,
    origin: TextOrigin,
    pointer_retry: bool,
    failure: Option<Selection>,
    submitted: bool,
    retried: bool,
    not_before: Instant,
    queued_at: Instant,
    release: Option<Activity>,
    guard: Option<(Arc<AtomicU64>, u64)>,
}
impl Awaiting {
    fn automatic(
        serial: u64,
        epoch: u64,
        intent: Intent,
        guard: Option<(Arc<AtomicU64>, u64)>,
        release: Option<Activity>,
    ) -> Self {
        // Automatic and manual lookup must first ask the same focused control.
        Self {
            serial,
            pid: intent.source.pid,
            window: intent.source.window,
            point: Point {
                x: intent.x,
                y: intent.y,
            },
            epoch,
            manual: false,
            focus: intent.source.focus,
            origin: TextOrigin::Focused,
            pointer_retry: intent.pointer,
            failure: None,
            submitted: false,
            retried: false,
            not_before: Instant::now(),
            queued_at: Instant::now(),
            release,
            guard,
        }
    }
}
struct Candidate {
    window: Handle,
    pid: u32,
    point: Point,
    selection: Selection,
    publication: Option<Receiver<bool>>,
    release: Option<Activity>,
    epoch: u64,
    manual: bool,
    focus: Handle,
    after: Instant,
    compatibility: Option<Snapshot>,
    guard: Option<(Arc<AtomicU64>, u64)>,
    /// Where the source reported the word; only for a word the provider read itself.
    located: Option<Located>,
}
fn publication_consumed(value: &mut Candidate) -> bool {
    match value.publication.as_ref().map(|reply| reply.try_recv()) {
        Some(Ok(true) | Err(TryRecvError::Disconnected)) => true,
        Some(Ok(false)) => {
            value.publication = None;
            false
        }
        _ => false,
    }
}
fn root_window(window: Handle) -> Handle {
    let root = unsafe { GetAncestor(window, 2) };
    if root != 0 {
        root
    } else {
        window
    }
}
fn pressed(key: i32) -> bool {
    unsafe { GetAsyncKeyState(key) < 0 }
}
fn sampled_released() -> bool {
    !(1..256).any(pressed)
}
fn release_stamp(observer: Option<&Observer>) -> Option<u64> {
    observer
        .map(|observer| observer.activity().stamp())
        .unwrap_or_else(|| sampled_released().then_some(0))
}
fn publication_ready(release: Option<&(Activity, u64)>) -> bool {
    release
        .map(|(activity, stamp)| activity.stamp() == Some(*stamp))
        .unwrap_or_else(sampled_released)
}
fn current_source(window: Handle) -> Source {
    let pid = source_process(window).unwrap_or(0);
    let thread = unsafe { GetWindowThreadProcessId(window, std::ptr::null_mut()) };
    let mut info = GuiInfo {
        size: std::mem::size_of::<GuiInfo>() as u32,
        ..Default::default()
    };
    let focus = if thread != 0 && unsafe { GetGUIThreadInfo(thread, &mut info) } != 0 {
        info.focus
    } else {
        0
    };
    Source { window, pid, focus }
}
fn begin(bridge: &Arc<Bridge>, serial: u64, manual: bool, expected_epoch: u64) {
    let state = bridge.clone();
    (bridge.post)(Box::new(move |card: &mut dyn Card| {
        if state.capture_epoch.load(Ordering::SeqCst) != expected_epoch
            || state.capture_serial.load(Ordering::SeqCst) != serial
        {
            return;
        }
        card.capture_started(manual);
    }));
}
/// Clicked elsewhere: nothing in flight may show any more, and pinning ends with the card.
fn dismiss(bridge: &Arc<Bridge>) {
    bridge.capture_epoch.fetch_add(1, Ordering::SeqCst);
    bridge.pinned.store(false, Ordering::SeqCst);
    (bridge.post)(Box::new(|card: &mut dyn Card| card.dismiss()));
}
fn invalidate(worker: &Worker, state: &Bridge, serial: u64) {
    state.capture_serial.store(serial, Ordering::SeqCst);
    worker.cancel(serial);
}
fn probe_request(value: &Awaiting) -> ProbeRequest {
    ProbeRequest {
        serial: value.serial,
        text: TextRequest {
            pid: value.pid,
            window: value.window,
            origin: value.origin,
            focus: value.focus,
        },
    }
}
fn request(worker: &Worker, value: &mut Awaiting) {
    let point = value
        .pointer_retry
        .then_some((value.point.x, value.point.y));
    value.pointer_retry = false;
    worker.submit_verified_at(
        probe_request(value),
        value.guard.clone(),
        value.release.clone(),
        point,
    );
    value.submitted = true;
}
#[derive(Clone, Copy)]
struct ManualPress {
    source: Source,
    point: Point,
    generation: Option<u64>,
}
fn manual_presses(
    observed: bool,
    binding: u64,
    inputs: &[Event],
    registered: &[super::hotkey::Trigger],
) -> Vec<ManualPress> {
    if observed {
        inputs
            .iter()
            .filter_map(|event| {
                event
                    .shortcut
                    .filter(|(recorded, source)| {
                        *recorded == binding
                            && binding != 0
                            && source.window == event.window
                            && source.pid != 0
                    })
                    .map(|(_, source)| ManualPress {
                        source,
                        point: Point {
                            x: event.point.x,
                            y: event.point.y,
                        },
                        generation: Some(event.generation),
                    })
            })
            .collect()
    } else {
        registered
            .iter()
            .map(|event| ManualPress {
                source: Source {
                    window: event.window,
                    pid: event.pid,
                    focus: event.focus,
                },
                point: Point {
                    x: event.x,
                    y: event.y,
                },
                generation: None,
            })
            .collect()
    }
}
fn manual_request(
    serial: u64,
    epoch: u64,
    event: ManualPress,
    now: Instant,
    capture: &Capture,
    guard: Option<(Arc<AtomicU64>, u64)>,
    release: Option<Activity>,
) -> Awaiting {
    let point = capture.selection_point(event.source, now);
    Awaiting {
        serial,
        pid: event.source.pid,
        window: event.source.window,
        focus: event.source.focus,
        point: point.map(|(x, y)| Point { x, y }).unwrap_or(event.point),
        epoch,
        manual: true,
        origin: TextOrigin::Focused,
        pointer_retry: point.is_some(),
        failure: None,
        submitted: false,
        retried: false,
        not_before: now,
        queued_at: now,
        release,
        guard,
    }
}
fn candidate(
    value: Awaiting,
    selection: Selection,
    now: Instant,
    compatibility: Option<Snapshot>,
) -> Candidate {
    Candidate {
        window: value.window,
        pid: value.pid,
        point: value.point,
        selection,
        publication: None,
        release: value.release,
        epoch: value.epoch,
        manual: value.manual,
        focus: value.focus,
        after: now,
        compatibility,
        guard: value.guard,
        located: None,
    }
}
fn sampled_press_invalidates(observed_events: bool, down: bool, was_down: bool) -> bool {
    !observed_events && down && !was_down
}
// A mouse down runs before Windows activates the window under the pointer.
// Retain that actual target; mouse up must still match the fresh foreground.
fn input_source(
    kind: Kind,
    window: Handle,
    foreground: Source,
    resolve: impl FnOnce(Handle) -> Source,
) -> Source {
    if kind == Kind::Down {
        resolve(window)
    } else {
        foreground
    }
}

// Reconcile a drained prefix with the live hook generation. New edges can be
// queued after drain(), so this boundary must preserve an unfinished gesture.
fn reconcile_input(capture: &mut Capture, processed: u64, observed: u64) {
    // Guarded requests/publication already reject a newer generation. Clear only
    // selectable evidence here: its queued event must still be allowed to finish
    // the original drag or the first click of a double click on the next poll.
    if processed != observed {
        capture.recent.clear();
    }
}
fn reject_failure(failure: &Selection, capture: &mut Capture) {
    // A failed provider cannot authorize this attempt's clipboard fallback. It
    // must not erase an independent, still-valid gesture that a later direct
    // focused read may confirm. Protection/invalid text invalidate both paths.
    if matches!(failure, Selection::Protected | Selection::InvalidWord) {
        capture.clear();
    }
}
fn operation_source_valid(value: &Awaiting, source: Source, epoch: u64, enabled: bool) -> bool {
    source.window == value.window
        && source.pid == value.pid
        && epoch == value.epoch
        && (value.manual || enabled)
        && !value
            .guard
            .as_ref()
            .is_some_and(|(generation, expected)| generation.load(Ordering::SeqCst) != *expected)
}
fn operation_valid(
    value: &Awaiting,
    source: Source,
    epoch: u64,
    enabled: bool,
    _pinned: bool,
) -> bool {
    operation_source_valid(value, source, epoch, enabled)
        && (value.manual && !value.submitted && !value.retried
            || value.focus == 0
            || source.focus == value.focus)
}
fn focus_failure(
    mut value: Awaiting,
    source: Source,
    epoch: u64,
    enabled: bool,
    serial: u64,
    now: Instant,
) -> Option<Candidate> {
    // A same-window programmatic focus change must reject the word, but need
    // not swallow a manual request. Only a real, unchanged input guard grants
    // this source-bound failure card; never use fallback or resubmit the copy.
    if !value.manual
        || !value.submitted
        || value.guard.is_none()
        || value.focus == source.focus
        || !operation_source_valid(&value, source, epoch, enabled)
    {
        return None;
    }
    value.serial = serial;
    value.focus = 0;
    Some(candidate(value, Selection::SourceMismatch, now, None))
}
fn selection_requires_focus(selection: &Selection) -> bool {
    matches!(selection, Selection::Word(_))
}
enum Preparation {
    Ready,
    Wait,
    InFlight,
    Failed,
    Cancelled,
}
fn prepare_submission(
    value: &mut Awaiting,
    source: Source,
    epoch: u64,
    enabled: bool,
    now: Instant,
    input_ready: bool,
) -> Preparation {
    if !operation_valid(value, source, epoch, enabled, false) {
        return Preparation::Cancelled;
    }
    // Once dispatched, a modifier edge must not cancel and restart this work:
    // the worker may already have sent its one copy. Real selection/source
    // changes still fail operation_valid; the worker/publication release gates
    // handle held modifiers without authorizing another copy.
    if value.submitted || value.failure.is_some() {
        return Preparation::InFlight;
    }
    if !input_ready || now < value.not_before {
        return Preparation::Wait;
    }
    prepare_focus(value, source, now)
}
fn prepare_focus(value: &mut Awaiting, source: Source, now: Instant) -> Preparation {
    if !value.manual || value.submitted || value.retried {
        return Preparation::Ready;
    }
    // WM_HOTKEY arrives before its modifiers are released. Menu/child focus can
    // settle during that release. Wait for the original control; never rebind
    // an unrelated input or let an unknown original focus authorize a copy.
    if value.focus != 0 && source.focus == value.focus {
        return Preparation::Ready;
    }
    if now.saturating_duration_since(value.queued_at) < Duration::from_millis(750) {
        return Preparation::Wait;
    }
    // An unavailable focus must not become a wildcard authorizing a copy.
    // A source-bound failure card can still explain the failed request.
    Preparation::Failed
}
// Retry the provider once after a short settling interval. Never borrow an old
// clipboard or move to a different control, even if its HWND changes silently.
fn retry_probe(
    value: &mut Awaiting,
    failure: &Selection,
    retryable: bool,
    source: Source,
    epoch: u64,
    enabled: bool,
    now: Instant,
) -> bool {
    if !retryable
        || value.retried
        || !value.submitted
        || value.guard.is_none()
        || value.focus == 0
        || !matches!(
            failure,
            Selection::NoSelection
                | Selection::SourceMismatch
                | Selection::Timeout
                | Selection::ReadError(_)
        )
        || !operation_valid(value, source, epoch, enabled, false)
    {
        return false;
    }
    value.retried = true;
    value.submitted = false;
    value.failure = None;
    value.not_before = now + Duration::from_millis(80);
    true
}
enum Resolution {
    Ready(Candidate),
    Wait(Awaiting),
    Failed(Awaiting, Selection),
}
/// `finish_located` for a provider that reported no rectangles.
#[cfg(test)]
fn finish_probe(
    value: Awaiting,
    selection: Selection,
    capture: &mut Capture,
    observed_events: bool,
    now: Instant,
) -> Resolution {
    finish_located(value, selection, None, capture, observed_events, now)
}
fn finish_located(
    mut value: Awaiting,
    selection: Selection,
    located: Option<Located>,
    capture: &mut Capture,
    observed_events: bool,
    now: Instant,
) -> Resolution {
    match selection {
        Selection::Word(word) => {
            let mut ready = candidate(value, Selection::Word(word), now, None);
            ready.located = located;
            Resolution::Ready(ready)
        }
        failure => {
            reject_failure(&failure, capture);
            if allows_fallback(&failure) && (!value.manual || observed_events) {
                value.failure = Some(failure);
                Resolution::Wait(value)
            } else {
                Resolution::Failed(value, failure)
            }
        }
    }
}
fn resolve_deferred(
    mut value: Awaiting,
    capture: &Capture,
    sequence: u32,
    now: Instant,
) -> Resolution {
    let failure = value
        .failure
        .take()
        .expect("only a completed, unsupported read is deferred");
    let source = Source {
        window: value.window,
        pid: value.pid,
        focus: value.focus,
    };
    if let Some(snapshot) = capture.recent.fallback(&failure, source, sequence, now) {
        return Resolution::Ready(compatible(&value, snapshot, now));
    }
    if capture.recent.pending() {
        value.failure = Some(failure);
        return Resolution::Wait(value);
    }
    Resolution::Failed(value, failure)
}
fn apply_resolution(
    resolution: Resolution,
    awaiting: &mut Option<Awaiting>,
    pending: &mut Option<Candidate>,
) {
    match resolution {
        Resolution::Ready(value) => *pending = Some(value),
        Resolution::Wait(value) => *awaiting = Some(value),
        Resolution::Failed(value, failure) => {
            *pending = if value.manual {
                Some(candidate(value, failure, Instant::now(), None))
            } else {
                None
            };
        }
    }
}
fn compatible(value: &Awaiting, snapshot: Snapshot, now: Instant) -> Candidate {
    candidate(
        value.clone(),
        Selection::Word(snapshot.word.clone()),
        now,
        Some(snapshot),
    )
}

pub fn run(bridge: Arc<Bridge>, hotkey: String) {
    let initial = super::shortcut::parse(&hotkey);
    let invalid = initial.as_ref().err().cloned();
    let mut keys = Driver::new(bridge.hotkeys.clone(), initial.unwrap_or(None));
    if let Some(error) = invalid {
        bridge.hotkeys.set_error(error);
    }
    let mut observer = match Observer::new(keys.input_binding()) {
        Ok(value) => Some(value),
        Err(_) => {
            (bridge.post)(Box::new(|card: &mut dyn Card| card.capture_unavailable()));
            None
        }
    };
    // Elevated windows and the secure desktop also bypass our hooks, so a
    // re-arm that changes nothing is retried at most this often.
    const REARM_INTERVAL: Duration = Duration::from_secs(30);
    let mut rearmed: Option<Instant> = None;
    let (worker, answers) = Worker::new(bridge.status_file.clone());
    let mut capture = Capture::default();
    let mut capture_generation = 0;
    let mut released = Released::default();
    let mut candidate: Option<Candidate> = None;
    let mut awaiting: Option<Awaiting> = None;
    let mut observation: Option<(u64, Source, u64)> = None;
    let mut observed_attempt: Option<(Source, u32, u64)> = None;
    let mut serial = 0u64;
    let mut was_down = false;
    let mut was_copy = false;
    let mut previous_sequence = unsafe { GetClipboardSequenceNumber() };
    let mut source = 0;
    let mut dismissal = crate::dismissal::Dismissal::default();
    let mut observed_binding = keys.input_binding();
    let mut observed_epoch = bridge.capture_epoch.load(Ordering::SeqCst);
    loop {
        let state = &*bridge;
        let popup_hwnd = bridge.card.load(Ordering::SeqCst);
        let enabled = state.enabled.load(Ordering::SeqCst);
        let was_visible = unsafe { IsWindowVisible(popup_hwnd) != 0 };
        Driver::wait(poll_interval(
            enabled,
            was_visible || awaiting.is_some() || candidate.is_some() || capture.recent.pending(),
        ));
        let visible = unsafe { IsWindowVisible(popup_hwnd) != 0 };
        let registered = keys.drain();
        let binding = keys.input_binding();
        // Re-arm hooks that Windows removed (or never installed) only between
        // requests: no guard, release fence or observation refers to the old one.
        if observer.as_ref().is_none_or(Observer::stalled)
            && awaiting.is_none()
            && candidate.is_none()
            && observation.is_none()
            && rearmed.is_none_or(|at| at.elapsed() >= REARM_INTERVAL)
        {
            drop(observer.take());
            rearmed = Some(Instant::now());
            observer = Observer::new(binding).ok();
            capture.clear();
            capture_generation = 0;
            observed_attempt = None;
        }
        if let Some(observer) = observer.as_ref() {
            observer.set_shortcut(keys.input_binding());
            observer.refresh();
        }
        let (lost, mut inputs) = observer.as_ref().map(Observer::drain).unwrap_or_default();
        let down = pressed(1);
        let copy = copy_chord(
            pressed(0x11),
            pressed(0x43),
            pressed(0x2D),
            pressed(0x12),
            pressed(0x5B) || pressed(0x5C),
        );
        let foreground = root_window(unsafe { GetForegroundWindow() });
        let context = current_source(foreground);
        let mut point = Point::default();
        unsafe {
            GetCursorPos(&mut point);
        }
        // 0.4.0 A1 (先读): selections are read whether or not automatic lookup is on; with
        // it off the card shows the dot instead. Only the idle polling above follows it.
        let enabled = true;
        let pinned = state.pinned.load(Ordering::SeqCst);
        let now = Instant::now();
        let input_stamp = release_stamp(observer.as_ref());
        let idle = released.ready(input_stamp, now);
        let mut epoch = state.capture_epoch.load(Ordering::SeqCst);
        if epoch != observed_epoch {
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            capture.clear();
            awaiting = None;
            candidate = None;
            observed_epoch = epoch;
        }
        if binding != observed_binding {
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            capture.clear();
            awaiting = None;
            candidate = None;
            observed_binding = binding;
        }
        if lost {
            // Partial input histories cannot authorize a clipboard read.
            inputs.clear();
            capture.clear();
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            awaiting = None;
            candidate = None;
        }
        let shortcuts = manual_presses(observer.is_some(), binding, &inputs, &registered);
        // When the hook saw the shortcut (registered presses: now).
        let seen_at = inputs
            .iter()
            .rev()
            .find(|event| event.shortcut.is_some())
            .map(|event| event.at);
        let outside_press = inputs.iter().any(|event| {
            event.kind == Kind::Down
                && !inside(
                    popup_hwnd,
                    Point {
                        x: event.point.x,
                        y: event.point.y,
                    },
                )
        });
        let focus = if foreground == 0 || source == 0 {
            crate::dismissal::Focus::Unknown
        } else if foreground == source {
            crate::dismissal::Focus::Source
        } else if crate::dismissal::belongs_to_window(foreground, popup_hwnd) {
            crate::dismissal::Focus::Popup
        } else {
            crate::dismissal::Focus::Other
        };
        if dismissal.update(
            now,
            crate::dismissal::Snapshot {
                visible,
                pinned,
                press_started: outside_press
                    || sampled_press_invalidates(observer.is_some(), down, was_down),
                mouse_down: down,
                inside_popup: !outside_press && inside(popup_hwnd, point),
                focus,
            },
        ) {
            dismiss(&bridge);
            source = 0;
            epoch = state.capture_epoch.load(Ordering::SeqCst);
            observed_epoch = epoch;
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            capture.clear();
            awaiting = None;
            candidate = None;
        }
        // Preserve the old automatic path if system hook registration failed. A
        // sampled history is never trusted for manual clipboard compatibility.
        if observer.is_none() && enabled && !awaiting.as_ref().is_some_and(|v| v.manual) {
            let event = |kind| Event {
                kind,
                window: foreground,
                point: super::input::Point {
                    x: point.x,
                    y: point.y,
                },
                sequence: previous_sequence,
                shift: pressed(0x10),
                at: now,
                generation: 0,
                shortcut: None,
            };
            if down && !was_down {
                inputs.push(event(Kind::Down));
            }
            if !down && was_down {
                inputs.push(event(Kind::Up));
            }
            if copy && !was_copy {
                inputs.push(event(Kind::Key {
                    code: 0x43,
                    modifiers: 2,
                }));
            }
        }
        for event in inputs {
            let input = match event.kind {
                Kind::Down => Input::Down {
                    window: event.window,
                    x: event.point.x,
                    y: event.point.y,
                    sequence: event.sequence,
                    shift: event.shift,
                    at: event.at,
                },
                Kind::Up => Input::Up {
                    window: event.window,
                    x: event.point.x,
                    y: event.point.y,
                    at: event.at,
                },
                Kind::Other => Input::Changed,
                Kind::Key { code, modifiers } => {
                    if event
                        .shortcut
                        .is_some_and(|(recorded, _)| recorded == binding)
                    {
                        capture_generation = event.generation;
                        continue;
                    }
                    if event.window == foreground
                        && copy_chord(
                            modifiers & 2 != 0,
                            code == 0x43,
                            code == 0x2D,
                            modifiers & 1 != 0,
                            modifiers & 8 != 0,
                        )
                    {
                        Input::Copy {
                            x: event.point.x,
                            y: event.point.y,
                            sequence: event.sequence,
                            at: event.at,
                        }
                    } else {
                        Input::Changed
                    }
                }
            };
            capture_generation = event.generation;
            let automatic = enabled
                && shortcuts.is_empty()
                && !awaiting.as_ref().is_some_and(|v| v.manual)
                && !candidate.as_ref().is_some_and(|v| v.manual);
            let event_source = input_source(event.kind, event.window, context, current_source);
            let effect = capture.input(
                input,
                event_source,
                automatic,
                Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() })),
            );
            if effect.invalidate {
                serial = serial.wrapping_add(1);
                state.capture_serial.store(serial, Ordering::SeqCst);
                // Passive observation must not wake an idle selection worker on every keystroke.
                if awaiting.is_some() {
                    worker.cancel(serial);
                }
                awaiting = None;
                candidate = None;
            }
            if let Some(intent) = effect.lookup {
                let value = Awaiting::automatic(
                    serial,
                    epoch,
                    intent,
                    observer
                        .as_ref()
                        .map(|observer| (observer.guard().0, capture_generation)),
                    observer.as_ref().map(Observer::activity),
                );
                awaiting = Some(value);
            }
        }
        if let Some(observer) = observer.as_ref() {
            reconcile_input(&mut capture, capture_generation, observer.generation());
        }
        // The coordinator must never call GetClipboardData: delayed rendering
        // can block it even though the input hooks have their own thread.
        for reply in worker.observed() {
            if !observation
                .as_ref()
                .is_some_and(|(token, _, _)| *token == reply.serial)
            {
                continue;
            }
            let (_, observed_source, generation) = observation.take().unwrap();
            let unchanged = observer
                .as_ref()
                .is_none_or(|observer| observer.generation() == generation);
            if observed_source == context && unchanged {
                if let (Selection::Word(word), Some(sequence)) =
                    (reply.selection, reply.clipboard_sequence)
                {
                    if unsafe { GetClipboardSequenceNumber() } == sequence {
                        capture
                            .recent
                            .accept(context, sequence, true, &word, Instant::now());
                    }
                }
            }
        }
        let sequence = unsafe { GetClipboardSequenceNumber() };
        let observed_at = Instant::now();
        capture.recent.observe(context, sequence, observed_at);
        let generation = observer.as_ref().map(Observer::generation).unwrap_or(0);
        let wants = capture
            .recent
            .wants_clipboard(context, sequence, observed_at);
        if observation.as_ref().is_some_and(|(_, source, expected)| {
            !wants || *source != context || *expected != generation
        }) {
            worker.cancel_observed(observation.take().unwrap().0);
        }
        if wants
            && observation.is_none()
            && observed_attempt != Some((context, sequence, generation))
        {
            let owner = unsafe { GetClipboardOwner() };
            if owner != 0 && pid(owner) != context.pid && root_window(owner) != context.window {
                capture.recent.clear();
            } else {
                let text = TextRequest {
                    pid: context.pid,
                    window: context.window,
                    focus: context.focus,
                    origin: TextOrigin::ObservedClipboard(sequence),
                };
                let deadline = capture
                    .recent
                    .clipboard_deadline(context, sequence, observed_at)
                    .expect("fresh gesture has its original deadline");
                let token = worker.observe_clipboard(
                    text,
                    observer.as_ref().map(Observer::guard),
                    deadline,
                );
                observation = Some((token, context, generation));
                observed_attempt = Some((context, sequence, generation));
            }
        }
        for event in shortcuts {
            // The app hears of each press at once, before the wait for the keys to come up,
            // so hover lookup's ring waits on no capture. What follows is unchanged.
            let pressed = seen_at.unwrap_or_else(Instant::now);
            (bridge.post)(Box::new(move |card: &mut dyn Card| {
                card.shortcut_pressed(pressed)
            }));
            // Each captured physical key-down is a new request. Typematic is
            // already filtered by the hook; no same-window request dedup here.
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            capture.manual();
            awaiting = None;
            candidate = None;
            let window = root_window(event.source.window);
            if window != foreground || source_process(window) != Some(event.source.pid) {
                continue;
            }
            let guard = observer
                .as_ref()
                .zip(event.generation)
                .map(|(observer, generation)| (observer.guard().0, generation));
            awaiting = Some(manual_request(
                serial,
                epoch,
                event,
                now,
                &capture,
                guard,
                observer.as_ref().map(Observer::activity),
            ));
        }
        while let Ok(result) = answers.try_recv() {
            if result.serial != serial {
                continue;
            }
            if let Some(mut value) = awaiting.take() {
                if result.serial != value.serial {
                    continue;
                }
                let latest = current_source(root_window(unsafe { GetForegroundWindow() }));
                if !operation_valid(&value, latest, epoch, enabled, pinned) {
                    serial = serial.wrapping_add(1);
                    invalidate(&worker, state, serial);
                    candidate = focus_failure(value, latest, epoch, enabled, serial, now);
                    if let Some(value) = candidate.as_ref() {
                        begin(&bridge, serial, true, value.epoch);
                    }
                    continue;
                }
                if retry_probe(
                    &mut value,
                    &result.selection,
                    result.retryable,
                    latest,
                    epoch,
                    enabled,
                    now,
                ) {
                    awaiting = Some(value);
                    continue;
                }
                let resolution = finish_located(
                    value,
                    result.selection,
                    result.located,
                    &mut capture,
                    observer.is_some(),
                    now,
                );
                apply_resolution(resolution, &mut awaiting, &mut candidate);
            }
        }
        if awaiting.is_some() {
            // Decide cancellation and its feedback from one fresh snapshot. A
            // child focus may already have returned since this loop's context.
            let latest = current_source(root_window(unsafe { GetForegroundWindow() }));
            if awaiting.as_ref().is_some_and(|v| {
                !operation_valid(v, latest, epoch, enabled, pinned)
                    || sampled_press_invalidates(observer.is_some(), down, was_down)
            }) {
                let value = awaiting.take().unwrap();
                serial = serial.wrapping_add(1);
                invalidate(&worker, state, serial);
                capture.clear();
                candidate = focus_failure(value, latest, epoch, enabled, serial, now);
                if let Some(value) = candidate.as_ref() {
                    begin(&bridge, serial, true, value.epoch);
                }
            }
        }
        let mut dispatch_rejected = None;
        if let Some(value) = awaiting.as_mut() {
            // Decide source, in-flight state and release readiness together.
            let latest = current_source(root_window(unsafe { GetForegroundWindow() }));
            match prepare_submission(
                value,
                latest,
                epoch,
                enabled,
                Instant::now(),
                idle && release_stamp(observer.as_ref()) == input_stamp,
            ) {
                Preparation::Ready => {
                    begin(&bridge, value.serial, value.manual, value.epoch);
                    request(&worker, value);
                }
                Preparation::Cancelled => {
                    dispatch_rejected = Some(latest);
                }
                Preparation::Wait | Preparation::InFlight => {}
                Preparation::Failed => {
                    begin(&bridge, value.serial, value.manual, value.epoch);
                    value.failure = Some(Selection::SourceMismatch);
                }
            }
        }
        if let Some(latest) = dispatch_rejected {
            let value = awaiting
                .take()
                .expect("dispatch rejection belongs to the current request");
            serial = serial.wrapping_add(1);
            invalidate(&worker, state, serial);
            capture.clear();
            candidate = focus_failure(value, latest, epoch, enabled, serial, now);
            if let Some(value) = candidate.as_ref() {
                begin(&bridge, serial, true, value.epoch);
            }
        }
        if awaiting.as_ref().is_some_and(|v| v.failure.is_some()) {
            let resolution = resolve_deferred(
                awaiting.take().unwrap(),
                &capture,
                unsafe { GetClipboardSequenceNumber() },
                Instant::now(),
            );
            apply_resolution(resolution, &mut awaiting, &mut candidate);
        }
        if let Some(value) = candidate.as_mut() {
            let selection_source = Source {
                window: value.window,
                pid: value.pid,
                focus: value.focus,
            };
            let expired = value.compatibility.as_ref().is_some_and(|v| {
                !capture.recent.current(
                    v.revision,
                    selection_source,
                    unsafe { GetClipboardSequenceNumber() },
                    Instant::now(),
                )
            });
            let input_changed = value.guard.as_ref().is_some_and(|(generation, expected)| {
                generation.load(Ordering::SeqCst) != *expected
            });
            if foreground != value.window
                || pid(foreground) != value.pid
                || state.capture_epoch.load(Ordering::SeqCst) != value.epoch
                || (selection_requires_focus(&value.selection)
                    && !focus_matches(value.window, value.focus))
                || (!value.manual && !enabled)
                || expired
                || input_changed
            {
                candidate = None;
            } else if publication_consumed(value) {
                candidate = None;
            } else {
                if idle
                    && release_stamp(observer.as_ref()) == input_stamp
                    && Instant::now() >= value.after
                    && awaiting.is_none()
                    && value.publication.is_none()
                {
                    source = value.window;
                    dismissal.showing();
                    let release = value
                        .release
                        .as_ref()
                        .and_then(|activity| input_stamp.map(|stamp| (activity.clone(), stamp)));
                    value.publication = Some(show(
                        &bridge,
                        value.point,
                        serial,
                        value.manual,
                        value.epoch,
                        value.window,
                        value.pid,
                        value.focus,
                        value.compatibility.clone(),
                        value.guard.clone(),
                        release,
                        value.selection.clone(),
                        value.located,
                    ));
                }
            }
        }
        was_down = down;
        was_copy = copy;
        previous_sequence = sequence;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source() -> Source {
        Source {
            window: 20,
            pid: 200,
            focus: 21,
        }
    }
    fn operation() -> Awaiting {
        Awaiting::automatic(
            1,
            1,
            Intent {
                source: source(),
                x: 40,
                y: 10,
                pointer: true,
            },
            None,
            None,
        )
    }
    fn selected(capture: &mut Capture, now: Instant) {
        capture.recent.begin(source(), 7, now);
        assert!(capture.recent.accept(source(), 8, true, "terminal", now));
    }
    fn drag(capture: &mut Capture, now: Instant, automatic: bool) -> Option<Awaiting> {
        capture.input(
            Input::Down {
                window: 20,
                x: 10,
                y: 10,
                sequence: 7,
                shift: false,
                at: now,
            },
            source(),
            automatic,
            Duration::from_millis(500),
        );
        capture
            .input(
                Input::Up {
                    window: 20,
                    x: 40,
                    y: 10,
                    at: now + Duration::from_millis(10),
                },
                source(),
                automatic,
                Duration::from_millis(500),
            )
            .lookup
            .map(|intent| Awaiting::automatic(1, 1, intent, None, None))
    }
    fn deferred(resolution: Resolution) -> Awaiting {
        match resolution {
            Resolution::Wait(value) => value,
            _ => panic!("the completed read should await only its authorized selection"),
        }
    }
    fn ready(resolution: Resolution) -> Candidate {
        match resolution {
            Resolution::Ready(value) => value,
            _ => panic!("the authorized word should be ready exactly once"),
        }
    }
    fn shortcut_event(binding: u64, generation: u64) -> Event {
        Event {
            kind: Kind::Key {
                code: 0x44,
                modifiers: 1,
            },
            window: 20,
            point: super::super::input::Point { x: 40, y: 10 },
            sequence: 7,
            shift: false,
            at: Instant::now(),
            generation,
            shortcut: Some((binding, source())),
        }
    }
    #[test]
    fn manual_edges_are_bound_to_the_actual_registration_source_and_generation() {
        let binding = 0x10144;
        let os = [super::super::hotkey::Trigger {
            window: 30,
            pid: 300,
            focus: 31,
            x: 5,
            y: 5,
        }];
        let event = shortcut_event(binding, 10);
        let values = manual_presses(true, binding, &[event], &os);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].source, source());
        assert_eq!(values[0].generation, Some(10));
        assert!(
            manual_presses(true, binding, &[], &os).is_empty(),
            "a later OS message cannot replay the physical press"
        );
        assert!(
            manual_presses(
                true,
                binding,
                &[Event {
                    shortcut: None,
                    ..event
                }],
                &os
            )
            .is_empty(),
            "an ordinary queued key cannot become a shortcut after reconfiguration"
        );
        assert!(
            manual_presses(true, binding + 0x10000, &[event], &os).is_empty(),
            "a prior registration's press is stale"
        );
        let values = manual_presses(false, binding, &[], &os);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].source.window, 30);
        assert_eq!(values[0].generation, None);
    }
    #[test]
    fn manual_independent_edges_replace_a_pending_request_instead_of_deduplicating() {
        let binding = 0x10144;
        let inputs = [shortcut_event(binding, 10), shortcut_event(binding, 10)];
        let events = manual_presses(true, binding, &inputs, &[]);
        assert_eq!(events.len(), 2, "the hook already filters held-key repeat");
        let now = Instant::now();
        let generation = Arc::new(AtomicU64::new(11));
        let request = manual_request(
            2,
            1,
            events[1],
            now,
            &Capture::default(),
            Some((generation, events[1].generation.unwrap())),
            None,
        );
        assert!(
            !operation_valid(&request, source(), 1, false, false),
            "input newer than the actual key edge cancels the old request"
        );
    }
    #[test]
    fn manual_regression_original_input_focus_cannot_be_rebound_after_alt_release() {
        let mut value = operation();
        value.manual = true;
        let at = value.queued_at;
        assert!(matches!(
            prepare_focus(
                &mut value,
                Source {
                    focus: 22,
                    ..source()
                },
                at + Duration::from_millis(80)
            ),
            Preparation::Wait
        ));
        assert_eq!(
            value.focus, 21,
            "a shortcut from one input must not bind another input"
        );
        assert!(matches!(
            prepare_focus(&mut value, source(), at + Duration::from_millis(100)),
            Preparation::Ready
        ));
    }
    #[test]
    fn notepad_regression_drag_from_inactive_window_uses_mouse_target_then_fresh_release_focus() {
        let at = Instant::now();
        let mut capture = Capture::default();
        let previous = Source {
            window: 30,
            pid: 300,
            focus: 31,
        };
        let target = Source {
            focus: 0,
            ..source()
        };
        let context = input_source(Kind::Down, 20, previous, |window| {
            assert_eq!(window, 20);
            target
        });
        let down = capture.input(
            Input::Down {
                window: 20,
                x: 10,
                y: 10,
                sequence: 7,
                shift: false,
                at,
            },
            context,
            true,
            Duration::from_millis(500),
        );
        assert!(down.lookup.is_none());
        let context = input_source(Kind::Up, 20, source(), |_| {
            panic!("release must use current foreground")
        });
        let up = capture.input(
            Input::Up {
                window: 20,
                x: 70,
                y: 10,
                at: at + Duration::from_millis(100),
            },
            context,
            true,
            Duration::from_millis(500),
        );
        let intent = up
            .lookup
            .expect("first drag into an inactive application must not be lost");
        assert_eq!(
            intent.source,
            source(),
            "bind the selected control from the fresh release, not an inactive focus"
        );
    }
    #[test]
    fn capture_race_copy_failure_does_not_start_a_second_pointer_copy() {
        let now = Instant::now();
        let mut capture = Capture::default();
        let value = deferred(finish_probe(
            operation(),
            Selection::CopyUnavailable,
            &mut capture,
            true,
            now,
        ));
        assert!(
            matches!(
                resolve_deferred(value, &capture, 7, now),
                Resolution::Failed(_, Selection::CopyUnavailable)
            ),
            "a copied gesture must finish instead of opening another transaction"
        );
    }
    #[test]
    fn capture_race_manual_dispatch_binds_fresh_child_focus_only_in_the_same_source() {
        let now = Instant::now();
        let mut value = operation();
        value.manual = true;
        let latest = Source {
            focus: 22,
            ..source()
        };
        assert!(matches!(
            prepare_submission(&mut value, latest, 1, false, now, true),
            Preparation::Wait
        ));
        assert_eq!(value.focus, 21);
        let old = value.focus;
        assert!(matches!(
            prepare_submission(
                &mut value,
                Source {
                    window: 30,
                    focus: 31,
                    ..source()
                },
                1,
                false,
                now,
                true
            ),
            Preparation::Cancelled
        ));
        assert_eq!(
            value.focus, old,
            "another source cannot bind its child to this request"
        );
    }
    #[test]
    fn capture_race_new_input_rejects_old_evidence_without_losing_pending_gesture() {
        let at = Instant::now();
        let mut capture = Capture::default();
        selected(&mut capture, at);
        let snapshot = capture.recent.snapshot(source(), 8, at).unwrap();
        reconcile_input(&mut capture, 2, 3);
        assert!(!capture.recent.current(snapshot.revision, source(), 8, at));
        let mut value = operation();
        let generation = Arc::new(AtomicU64::new(3));
        value.guard = Some((generation, 2));
        assert!(
            !operation_valid(&value, source(), 1, true, false),
            "a newer queued edge still rejects old publication"
        );
    }
    #[test]
    fn capture_race_queued_release_does_not_erase_drained_press() {
        let at = Instant::now();
        let mut capture = Capture::default();
        capture.input(
            Input::Down {
                window: 20,
                x: 10,
                y: 10,
                sequence: 7,
                shift: false,
                at,
            },
            source(),
            true,
            Duration::from_millis(500),
        );
        // Up(g2) is already queued, but this iteration only drained Down(g1).
        reconcile_input(&mut capture, 1, 2);
        let effect = capture.input(
            Input::Up {
                window: 20,
                x: 70,
                y: 10,
                at: at + Duration::from_millis(80),
            },
            source(),
            true,
            Duration::from_millis(500),
        );
        assert!(
            effect.lookup.is_some(),
            "the queued release must complete its original drag"
        );
    }
    #[test]
    fn capture_race_queued_second_press_preserves_double_click() {
        let at = Instant::now();
        let mut capture = Capture::default();
        let double = Duration::from_millis(500);
        capture.input(
            Input::Down {
                window: 20,
                x: 10,
                y: 10,
                sequence: 7,
                shift: false,
                at,
            },
            source(),
            true,
            double,
        );
        capture.input(
            Input::Up {
                window: 20,
                x: 10,
                y: 10,
                at: at + Duration::from_millis(30),
            },
            source(),
            true,
            double,
        );
        // The second Down(g3) is queued after the first click was drained.
        reconcile_input(&mut capture, 2, 3);
        capture.input(
            Input::Down {
                window: 20,
                x: 10,
                y: 10,
                sequence: 7,
                shift: false,
                at: at + Duration::from_millis(90),
            },
            source(),
            true,
            double,
        );
        let effect = capture.input(
            Input::Up {
                window: 20,
                x: 10,
                y: 10,
                at: at + Duration::from_millis(120),
            },
            source(),
            true,
            double,
        );
        assert!(
            effect.lookup.is_some(),
            "a double click split across polls must still select a word"
        );
    }
    #[test]
    fn capture_race_delayed_hide_is_requested_once_across_double_click() {
        use crate::dismissal::{Dismissal, Focus, Snapshot as Popup};
        let at = Instant::now();
        let mut capture = Capture::default();
        let mut dismissal = Dismissal::default();
        let mut hides = 0;
        let mut lookup = None;
        for offset in [0, 90] {
            let now = at + Duration::from_millis(offset);
            // Native visibility remains true until the asynchronous hide runs.
            if dismissal.update(
                now,
                Popup {
                    visible: true,
                    pinned: false,
                    press_started: true,
                    mouse_down: true,
                    inside_popup: false,
                    focus: Focus::Source,
                },
            ) {
                hides += 1;
                capture.clear();
            }
            capture.input(
                Input::Down {
                    window: 20,
                    x: 10,
                    y: 10,
                    sequence: 7,
                    shift: false,
                    at: now,
                },
                source(),
                true,
                Duration::from_millis(500),
            );
            lookup = capture
                .input(
                    Input::Up {
                        window: 20,
                        x: 10,
                        y: 10,
                        at: now + Duration::from_millis(30),
                    },
                    source(),
                    true,
                    Duration::from_millis(500),
                )
                .lookup;
        }
        assert_eq!(hides, 1, "pending native hide is one lifecycle transition");
        assert!(
            lookup.is_some(),
            "hiding an old card must not consume the second click"
        );
    }
    #[test]
    fn notepad_regression_transient_provider_failure_retries_once_with_the_same_focus() {
        let now = Instant::now();
        for manual in [false, true] {
            for failure in [
                Selection::NoSelection,
                Selection::SourceMismatch,
                Selection::Timeout,
                Selection::ReadError("provider".into()),
            ] {
                let mut value = operation();
                value.manual = manual;
                value.submitted = true;
                value.guard = Some((Arc::new(AtomicU64::new(10)), 10));
                assert!(retry_probe(
                    &mut value,
                    &failure,
                    true,
                    source(),
                    1,
                    !manual,
                    now
                ));
                assert!(!value.submitted);
                assert_eq!(value.not_before, now + Duration::from_millis(80));
                assert_eq!(value.focus, source().focus);
                assert!(
                    !operation_valid(
                        &value,
                        Source {
                            focus: 22,
                            ..source()
                        },
                        1,
                        !manual,
                        false
                    ),
                    "retry must not rebind another control"
                );
                assert!(matches!(
                    prepare_focus(
                        &mut value,
                        Source {
                            focus: 22,
                            ..source()
                        },
                        now
                    ),
                    Preparation::Ready
                ));
                assert_eq!(
                    value.focus,
                    source().focus,
                    "initial hotkey focus settling must not rebind a retry"
                );
                value.submitted = true;
                assert!(
                    !retry_probe(&mut value, &failure, true, source(), 1, !manual, now),
                    "one physical action has at most one settling retry"
                );
            }
        }
    }
    #[test]
    fn notepad_regression_retry_rejects_new_input_changed_source_and_unsafe_failures() {
        let now = Instant::now();
        let mut value = operation();
        value.manual = true;
        value.submitted = true;
        let generation = Arc::new(AtomicU64::new(10));
        value.guard = Some((generation.clone(), 10));
        for source in [
            Source {
                window: 30,
                ..source()
            },
            Source {
                pid: 300,
                ..source()
            },
            Source {
                focus: 22,
                ..source()
            },
        ] {
            assert!(!retry_probe(
                &mut value.clone(),
                &Selection::NoSelection,
                true,
                source,
                1,
                false,
                now
            ));
        }
        for failure in [
            Selection::Protected,
            Selection::InvalidWord,
            Selection::AccessDenied,
            Selection::ClipboardUnavailable,
            Selection::CopyUnavailable,
            Selection::ClipboardRestoreFailed,
            Selection::Word("old".into()),
        ] {
            assert!(!retry_probe(
                &mut value.clone(),
                &failure,
                true,
                source(),
                1,
                false,
                now
            ));
        }
        for failure in [
            Selection::NoSelection,
            Selection::SourceMismatch,
            Selection::Timeout,
            Selection::ReadError("provider".into()),
        ] {
            assert!(
                !retry_probe(&mut value.clone(), &failure, false, source(), 1, false, now),
                "post-copy failures must not authorize a second transaction"
            );
        }
        assert!(!retry_probe(
            &mut value.clone(),
            &Selection::NoSelection,
            true,
            source(),
            2,
            false,
            now
        ));
        generation.store(11, Ordering::SeqCst);
        assert!(!retry_probe(
            &mut value,
            &Selection::NoSelection,
            true,
            source(),
            1,
            false,
            now
        ));
        value.guard = None;
        assert!(!retry_probe(
            &mut value,
            &Selection::NoSelection,
            true,
            source(),
            1,
            false,
            now
        ));
    }
    #[test]
    fn submitted_manual_focus_change_rejects_the_word_but_keeps_one_failure_card() {
        let mut value = operation();
        value.manual = true;
        value.submitted = true;
        value.guard = Some((Arc::new(AtomicU64::new(10)), 10));
        let result = focus_failure(
            value,
            Source {
                focus: 22,
                ..source()
            },
            1,
            false,
            2,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(result.selection, Selection::SourceMismatch);
        assert_eq!(result.focus, 0);
        assert!(result.compatibility.is_none());
        assert!(result.manual);
        assert!(
            !selection_requires_focus(&result.selection),
            "a failure may explain the rejected query in the same source window"
        );
        assert!(selection_requires_focus(&Selection::Word(
            "never_display_this_old_word".into()
        )));
    }
    #[test]
    fn manual_focus_return_before_cancellation_preserves_the_submitted_request() {
        let mut value = operation();
        value.manual = true;
        value.submitted = true;
        value.guard = Some((Arc::new(AtomicU64::new(10)), 10));
        let earlier = Source {
            focus: 22,
            ..source()
        };
        assert!(!operation_valid(&value, earlier, 1, false, false));
        let latest = source();
        assert!(
            operation_valid(&value, latest, 1, false, false),
            "use the fresh source before canceling, not the earlier loop snapshot"
        );
        assert!(focus_failure(value, latest, 1, false, 2, Instant::now()).is_none());
    }
    #[test]
    fn focus_failure_never_survives_new_input_other_source_or_absent_observer() {
        let mut value = operation();
        value.manual = true;
        value.submitted = true;
        let generation = Arc::new(AtomicU64::new(10));
        value.guard = Some((generation.clone(), 10));
        let changed = Source {
            focus: 22,
            ..source()
        };
        let now = Instant::now();
        for context in [
            Source {
                window: 30,
                ..changed
            },
            Source {
                pid: 300,
                ..changed
            },
            source(),
        ] {
            assert!(focus_failure(value.clone(), context, 1, false, 2, now).is_none());
        }
        assert!(focus_failure(value.clone(), changed, 2, false, 2, now).is_none());
        generation.store(11, Ordering::SeqCst);
        assert!(focus_failure(value.clone(), changed, 1, false, 2, now).is_none());
        value.guard = None;
        assert!(focus_failure(value.clone(), changed, 1, false, 2, now).is_none());
        value.manual = false;
        assert!(focus_failure(value, changed, 1, true, 2, now).is_none());
    }
    #[test]
    fn queued_manual_survives_same_window_focus_transition_until_release() {
        let mut value = operation();
        value.manual = true;
        value.submitted = false;
        assert!(
            operation_valid(
                &value,
                Source {
                    focus: 22,
                    ..source()
                },
                1,
                false,
                false
            ),
            "a hotkey queued while Alt is held must not be silently lost before release"
        );
        assert!(
            operation_valid(
                &value,
                Source {
                    focus: 0,
                    ..source()
                },
                1,
                false,
                false
            ),
            "a transient unavailable focus must wait instead of consuming the one press"
        );
        value.submitted = true;
        assert!(
            !operation_valid(
                &value,
                Source {
                    focus: 22,
                    ..source()
                },
                1,
                false,
                false
            ),
            "once submitted, a changed control must still invalidate the result"
        );
    }
    #[test]
    fn manual_focus_waits_for_the_original_control_and_unknown_focus_has_a_deadline() {
        let mut value = operation();
        value.manual = true;
        let at = value.queued_at;
        for focus in [0, 22] {
            assert!(matches!(
                prepare_focus(
                    &mut value,
                    Source { focus, ..source() },
                    at + Duration::from_millis(80)
                ),
                Preparation::Wait
            ));
            assert_eq!(value.focus, 21);
        }
        assert!(matches!(
            prepare_focus(&mut value, source(), at + Duration::from_millis(100)),
            Preparation::Ready
        ));
        assert!(matches!(
            prepare_focus(
                &mut value,
                Source {
                    focus: 22,
                    ..source()
                },
                at + Duration::from_millis(751)
            ),
            Preparation::Failed
        ));
        assert_eq!(value.focus, 21);
        value.focus = 0;
        assert!(matches!(
            prepare_focus(&mut value, source(), at),
            Preparation::Wait
        ));
    }
    #[test]
    fn one_physical_hotkey_waits_for_release_and_a_new_press_has_a_new_request() {
        let activity = Activity::default();
        let mut gate = Released::default();
        let now = Instant::now();
        activity.changed(true);
        assert!(!gate.ready(activity.stamp(), now));
        activity.changed(false);
        assert!(!gate.ready(activity.stamp(), now + Duration::from_millis(100)));
        assert!(gate.ready(activity.stamp(), now + Duration::from_millis(140)));
        let event = ManualPress {
            source: source(),
            point: Point { x: 40, y: 10 },
            generation: Some(10),
        };
        let capture = Capture::default();
        let first = manual_request(1, 1, event, now, &capture, None, Some(activity.clone()));
        let second = manual_request(
            2,
            1,
            event,
            now + Duration::from_millis(200),
            &capture,
            None,
            Some(activity),
        );
        assert_eq!(first.serial, 1);
        assert_eq!(second.serial, 2);
        assert!(!second.submitted);
    }
    #[test]
    fn failure_and_success_use_the_same_release_checked_publication_path() {
        for selection in [
            Selection::Word("runtime".into()),
            Selection::ClipboardUnavailable,
            Selection::SourceMismatch,
        ] {
            let activity = Activity::default();
            let mut manual = operation();
            manual.manual = true;
            manual.release = Some(activity.clone());
            let mut capture = Capture::default();
            let now = Instant::now();
            let mut awaiting = None;
            let mut pending = None;
            apply_resolution(
                finish_probe(manual, selection.clone(), &mut capture, true, now),
                &mut awaiting,
                &mut pending,
            );
            let candidate = pending.unwrap();
            assert_eq!(candidate.selection, selection);
            let stamp = activity.stamp().unwrap();
            assert!(publication_ready(Some(&(activity.clone(), stamp))));
            activity.changed(true);
            assert!(!publication_ready(Some(&(activity.clone(), stamp))));
            activity.changed(false);
            assert!(
                !publication_ready(Some(&(activity.clone(), stamp))),
                "a release after main-thread queuing must defer, not publish with an old fence"
            );
        }
    }
    #[test]
    fn main_thread_deferral_keeps_the_candidate_for_a_later_publication() {
        let mut value = candidate(
            operation(),
            Selection::Word("runtime".into()),
            Instant::now(),
            None,
        );
        let (tx, reply) = channel();
        value.publication = Some(reply);
        assert!(!publication_consumed(&mut value));
        tx.send(false).unwrap();
        assert!(!publication_consumed(&mut value));
        assert!(value.publication.is_none());
        let (tx, reply) = channel();
        value.publication = Some(reply);
        tx.send(true).unwrap();
        assert!(publication_consumed(&mut value));
    }
    #[test]
    fn api6_regression_automatic_provider_failure_keeps_fresh_selection_for_manual() {
        let now = Instant::now();
        let mut capture = Capture::default();
        selected(&mut capture, now);
        assert!(
            matches!(
                finish_probe(
                    operation(),
                    Selection::SourceMismatch,
                    &mut capture,
                    true,
                    now
                ),
                Resolution::Failed(_, Selection::SourceMismatch)
            ),
            "the failed automatic attempt must not display"
        );
        let mut manual = operation();
        manual.manual = true;
        manual.pointer_retry = false;
        // The physical source/focus and clipboard are unchanged. A later direct
        // focused read reports Unsupported, exactly as it does with automatic OFF.
        let value = deferred(finish_probe(
            manual,
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        let result = ready(resolve_deferred(value, &capture, 8, now));
        assert!(result.manual);
        assert_eq!(result.selection, Selection::Word("terminal".into()));
    }
    // Catches a rectangle that outlives its word: only a word the provider read itself
    // keeps where the source said it was; a failure, and a word that the copy check
    // supplied instead, are placed by the point.
    #[test]
    fn only_a_directly_read_word_keeps_its_rectangles() {
        let now = Instant::now();
        let located = Some(Located {
            word: Some(ScreenRect {
                left: 10,
                top: 20,
                right: 60,
                bottom: 38,
            }),
            field: None,
        });
        let mut capture = Capture::default();
        let value = drag(&mut capture, now, true).unwrap();
        let read = ready(finish_located(
            value,
            Selection::Word("runtime".into()),
            located,
            &mut capture,
            true,
            now,
        ));
        assert_eq!(read.located, located);

        let mut capture = Capture::default();
        let value = drag(&mut capture, now, true).unwrap();
        assert!(capture.recent.accept(
            source(),
            8,
            true,
            "terminal",
            now + Duration::from_millis(15)
        ));
        let value = deferred(finish_located(
            value,
            Selection::Unsupported,
            located,
            &mut capture,
            true,
            now,
        ));
        let copied = ready(resolve_deferred(value, &capture, 8, now));
        assert_eq!(copied.selection, Selection::Word("terminal".into()));
        assert_eq!(
            copied.located, None,
            "the copied word was not where the provider said"
        );
    }
    #[test]
    fn source_app_is_the_lowercase_file_name() {
        assert_eq!(app_name(r"C:\Program Files\Foo\Foo.EXE"), "foo.exe");
        assert_eq!(app_name("notepad.exe"), "notepad.exe");
        assert_eq!(app_name(""), "");
        assert!(source_app(std::process::id()).0.ends_with(".exe"));
        assert_eq!(source_app(0), SourceApp::default());
    }
    #[test]
    fn api6_regression_mouse_up_event_does_not_cancel_selection_using_old_button_sample() {
        let now = Instant::now();
        let mut capture = Capture::default();
        let value = drag(&mut capture, now, true).unwrap();
        // The LL hook wakes capture before the asynchronous button-state update.
        if sampled_press_invalidates(true, true, false) {
            capture.clear();
        }
        assert!(
            capture.recent.accept(
                source(),
                8,
                true,
                "terminal",
                now + Duration::from_millis(15)
            ),
            "a recorded up must not be mistaken for a new down"
        );
        let value = deferred(finish_probe(
            value,
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        assert_eq!(
            ready(resolve_deferred(value, &capture, 8, now)).selection,
            Selection::Word("terminal".into())
        );
        assert!(!sampled_press_invalidates(true, true, false));
        assert!(
            sampled_press_invalidates(false, true, false),
            "sampled mode still cancels on a new press"
        );
    }
    #[test]
    fn api6_recorded_mouse_up_cannot_hide_existing_card_using_a_stale_button_sample() {
        let now = Instant::now();
        let mut dismissal = crate::dismissal::Dismissal::default();
        assert!(
            !dismissal.update(
                now,
                crate::dismissal::Snapshot {
                    visible: true,
                    pinned: false,
                    press_started: sampled_press_invalidates(true, true, false),
                    mouse_down: true,
                    inside_popup: false,
                    focus: crate::dismissal::Focus::Source
                }
            ),
            "an observed up must not trigger hide_popup/capture.clear"
        );
        assert!(
            dismissal.update(
                now,
                crate::dismissal::Snapshot {
                    visible: true,
                    pinned: false,
                    press_started: true,
                    mouse_down: true,
                    inside_popup: false,
                    focus: crate::dismissal::Focus::Source
                }
            ),
            "an actual outside down still dismisses the old card"
        );
    }
    #[test]
    fn continuous_lookup_modifier_edges_never_restart_an_inflight_copy() {
        let at = Instant::now();
        let generation = Arc::new(AtomicU64::new(10));
        for manual in [false, true] {
            let mut value = operation();
            value.manual = manual;
            value.guard = Some((generation.clone(), 10));
            value.not_before = at;
            assert!(matches!(
                prepare_submission(&mut value, source(), 1, true, at, true),
                Preparation::Ready
            ));
            value.submitted = true;
            let serial = value.serial;
            // A modifier edge changes Activity; the selected text and input
            // generation are unchanged. The first worker may already be copying.
            assert!(matches!(
                prepare_submission(
                    &mut value,
                    source(),
                    1,
                    true,
                    at + Duration::from_millis(100),
                    false
                ),
                Preparation::InFlight
            ));
            assert!(matches!(
                prepare_submission(
                    &mut value,
                    source(),
                    1,
                    true,
                    at + Duration::from_millis(200),
                    true
                ),
                Preparation::InFlight
            ));
            assert!(value.submitted);
            assert_eq!(value.serial, serial);
        }
    }
    #[test]
    fn continuous_lookup_real_input_source_and_epoch_changes_still_cancel() {
        let at = Instant::now();
        let generation = Arc::new(AtomicU64::new(10));
        let mut value = operation();
        value.submitted = true;
        value.guard = Some((generation.clone(), 10));
        for ready in [false, true] {
            assert!(matches!(
                prepare_submission(
                    &mut value,
                    Source {
                        window: 99,
                        ..source()
                    },
                    1,
                    true,
                    at,
                    ready
                ),
                Preparation::Cancelled
            ));
            assert!(matches!(
                prepare_submission(
                    &mut value,
                    Source {
                        focus: 99,
                        ..source()
                    },
                    1,
                    true,
                    at,
                    ready
                ),
                Preparation::Cancelled
            ));
            assert!(matches!(
                prepare_submission(&mut value, source(), 2, true, at, ready),
                Preparation::Cancelled
            ));
        }
        generation.store(11, Ordering::SeqCst);
        assert!(matches!(
            prepare_submission(&mut value, source(), 1, true, at, false),
            Preparation::Cancelled
        ));
    }
    #[test]
    fn api6_automatic_and_manual_probe_the_same_real_focus_before_pointer_retry() {
        let automatic = probe_request(&operation());
        let mut value = operation();
        value.manual = true;
        value.pointer_retry = false;
        let manual = probe_request(&value);
        assert!(matches!(automatic.text.origin, TextOrigin::Focused));
        assert!(matches!(manual.text.origin, TextOrigin::Focused));
        assert_eq!(
            (
                automatic.text.window,
                automatic.text.pid,
                automatic.text.focus
            ),
            (manual.text.window, manual.text.pid, manual.text.focus)
        );
        assert_eq!(
            automatic.text.focus, 21,
            "automatic lookup must retain the native focus"
        );
    }
    #[test]
    fn api6_automatic_unsupported_reads_before_or_after_late_copy_yield_one_guarded_word() {
        for failure in [Selection::NoSelection, Selection::Unsupported] {
            for copied in [false, true] {
                let now = Instant::now();
                let mut capture = Capture::default();
                let value = drag(&mut capture, now, true).unwrap();
                if copied {
                    assert!(capture.recent.accept(
                        source(),
                        8,
                        true,
                        "terminal",
                        now + Duration::from_millis(15)
                    ));
                }
                let value = deferred(finish_probe(
                    value,
                    failure.clone(),
                    &mut capture,
                    true,
                    now + Duration::from_millis(20),
                ));
                let value = if !copied {
                    let value = deferred(resolve_deferred(
                        value,
                        &capture,
                        7,
                        now + Duration::from_millis(20),
                    ));
                    assert!(capture.recent.accept(
                        source(),
                        8,
                        true,
                        "terminal",
                        now + Duration::from_millis(25)
                    ));
                    value
                } else {
                    value
                };
                let result = ready(resolve_deferred(
                    value,
                    &capture,
                    8,
                    now + Duration::from_millis(30),
                ));
                assert!(!result.manual);
                assert_eq!(result.selection, Selection::Word("terminal".into()));
                assert_eq!(result.focus, 21);
                assert_eq!(result.compatibility.unwrap().sequence, 8);
            }
        }
    }
    #[test]
    fn api6_transient_provider_errors_abort_only_current_attempt_before_or_after_copy() {
        for failure in [
            Selection::SourceMismatch,
            Selection::AccessDenied,
            Selection::Timeout,
            Selection::ReadError("provider".into()),
        ] {
            for copied in [false, true] {
                let now = Instant::now();
                let mut capture = Capture::default();
                let value = drag(&mut capture, now, true).unwrap();
                if copied {
                    assert!(capture.recent.accept(
                        source(),
                        8,
                        true,
                        "terminal",
                        now + Duration::from_millis(15)
                    ));
                }
                assert!(
                    matches!(
                        finish_probe(value, failure.clone(), &mut capture, true, now),
                        Resolution::Failed(_, _)
                    ),
                    "{failure:?}, copied={copied}"
                );
                if !copied {
                    assert!(capture.recent.accept(
                        source(),
                        8,
                        true,
                        "terminal",
                        now + Duration::from_millis(25)
                    ));
                }
                capture.manual();
                let mut manual = operation();
                manual.manual = true;
                manual.pointer_retry = false;
                let value = deferred(finish_probe(
                    manual,
                    Selection::Unsupported,
                    &mut capture,
                    true,
                    now,
                ));
                assert_eq!(
                    ready(resolve_deferred(
                        value,
                        &capture,
                        8,
                        now + Duration::from_millis(30)
                    ))
                    .selection,
                    Selection::Word("terminal".into())
                );
            }
        }
    }
    #[test]
    fn api6_protected_or_invalid_selection_clears_both_capture_paths_before_or_after_copy() {
        for failure in [Selection::Protected, Selection::InvalidWord] {
            for copied in [false, true] {
                let now = Instant::now();
                let mut capture = Capture::default();
                let value = drag(&mut capture, now, true).unwrap();
                if copied {
                    assert!(capture.recent.accept(
                        source(),
                        8,
                        true,
                        "terminal",
                        now + Duration::from_millis(15)
                    ));
                }
                assert!(matches!(
                    finish_probe(value, failure.clone(), &mut capture, true, now),
                    Resolution::Failed(_, _)
                ));
                assert!(!capture.recent.accept(
                    source(),
                    8,
                    true,
                    "terminal",
                    now + Duration::from_millis(25)
                ));
                assert!(capture
                    .recent
                    .fallback(&Selection::Unsupported, source(), 8, now)
                    .is_none());
            }
        }
    }
    #[test]
    fn provider_point_fallback_never_starts_a_second_copy_after_the_worker() {
        let now = Instant::now();
        let mut capture = Capture::default();
        let value = drag(&mut capture, now, true).unwrap();
        let value = deferred(finish_probe(
            value,
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        let end = now + Duration::from_millis(361);
        capture.recent.observe(source(), 7, end);
        assert!(matches!(
            resolve_deferred(value, &capture, 7, end),
            Resolution::Failed(_, Selection::Unsupported)
        ));
        selected(&mut capture, now);
        let value = deferred(finish_probe(
            operation(),
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        assert_eq!(
            ready(resolve_deferred(value, &capture, 8, now)).selection,
            Selection::Word("terminal".into())
        );
    }
    #[test]
    fn api6_manual_off_remains_independent_and_does_not_retry_pointer_or_sampled_clipboard() {
        let now = Instant::now();
        let mut capture = Capture::default();
        assert!(drag(&mut capture, now, false).is_none());
        assert!(capture.recent.accept(
            source(),
            8,
            true,
            "runtime",
            now + Duration::from_millis(15)
        ));
        let mut manual = operation();
        manual.manual = true;
        manual.pointer_retry = false;
        assert!(operation_valid(&manual, source(), 1, false, false));
        let value = deferred(finish_probe(
            manual.clone(),
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        let result = ready(resolve_deferred(value, &capture, 8, now));
        assert!(result.manual);
        assert_eq!(result.selection, Selection::Word("runtime".into()));
        assert!(
            matches!(
                finish_probe(
                    manual.clone(),
                    Selection::Unsupported,
                    &mut capture,
                    false,
                    now
                ),
                Resolution::Failed(_, _)
            ),
            "without actual input observation, OFF/manual never trusts sampled history"
        );
        capture.clear();
        let value = deferred(finish_probe(
            manual,
            Selection::Unsupported,
            &mut capture,
            true,
            now,
        ));
        assert!(
            matches!(
                resolve_deferred(value, &capture, 8, now),
                Resolution::Failed(_, _)
            ),
            "manual lookup has no point fallback"
        );
    }
    #[test]
    fn api6_direct_words_win_and_late_copy_does_not_generate_a_second_result() {
        let now = Instant::now();
        let mut capture = Capture::default();
        let value = drag(&mut capture, now, true).unwrap();
        let result = ready(finish_probe(
            value,
            Selection::Word("runtime".into()),
            &mut capture,
            true,
            now,
        ));
        assert_eq!(result.selection, Selection::Word("runtime".into()));
        assert!(result.compatibility.is_none());
        assert!(capture.recent.accept(
            source(),
            8,
            true,
            "terminal",
            now + Duration::from_millis(15)
        ));
        // The copy remains a passive record; it no longer creates a second
        // automatic candidate independently of the completed probe request.
        assert_eq!(result.selection, Selection::Word("runtime".into()));
    }
    #[test]
    fn api6_source_focus_epoch_mode_or_new_input_change_invalidates_in_flight_operation() {
        let value = operation();
        assert!(operation_valid(&value, source(), 1, true, false));
        for changed in [
            Source {
                window: 30,
                ..source()
            },
            Source {
                pid: 300,
                ..source()
            },
            Source {
                focus: 22,
                ..source()
            },
        ] {
            assert!(!operation_valid(&value, changed, 1, true, false));
        }
        assert!(!operation_valid(&value, source(), 2, true, false));
        assert!(!operation_valid(&value, source(), 1, false, false));
        assert!(
            operation_valid(&value, source(), 1, true, true),
            "pin must not pause automatic lookup"
        );
        let mut manual = value.clone();
        manual.manual = true;
        assert!(operation_valid(&manual, source(), 1, false, true));
        let generation = Arc::new(AtomicU64::new(10));
        let mut value = value;
        value.guard = Some((generation.clone(), 10));
        assert!(operation_valid(&value, source(), 1, true, false));
        generation.fetch_add(1, Ordering::SeqCst);
        assert!(!operation_valid(&value, source(), 1, true, false));
    }
    #[test]
    fn api6_preserved_provider_failure_record_cannot_survive_physical_source_or_sequence_change() {
        for changed in [
            Source {
                window: 30,
                ..source()
            },
            Source {
                pid: 300,
                ..source()
            },
            Source {
                focus: 22,
                ..source()
            },
        ] {
            let now = Instant::now();
            let mut capture = Capture::default();
            selected(&mut capture, now);
            assert!(matches!(
                finish_probe(
                    operation(),
                    Selection::SourceMismatch,
                    &mut capture,
                    true,
                    now
                ),
                Resolution::Failed(_, _)
            ));
            capture.recent.observe(changed, 8, now);
            assert!(capture
                .recent
                .fallback(&Selection::Unsupported, source(), 8, now)
                .is_none());
        }
        let now = Instant::now();
        let mut capture = Capture::default();
        selected(&mut capture, now);
        assert!(matches!(
            finish_probe(
                operation(),
                Selection::SourceMismatch,
                &mut capture,
                true,
                now
            ),
            Resolution::Failed(_, _)
        ));
        capture.recent.observe(source(), 9, now);
        assert!(capture
            .recent
            .fallback(&Selection::Unsupported, source(), 8, now)
            .is_none());
    }
}
