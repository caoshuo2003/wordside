//! Cambridge verification (0.4.0 M2). When Cloudflare stops WordSide's own requests, the
//! person passes Cambridge's check themselves in a WebView2 window; that same WebView2 then
//! fetches the pages and sounds, so its pass is never taken out of it.
//!
//! This file holds the rules, the replies and the bridge from the lookups (tokio) to the
//! browser's thread; `webview.rs` holds the window and the WebView2 itself.
//!
//! Rules, each tested below:
//! - Cambridge's own scripts run only while the window is on screen for the person. A
//!   browser started out of sight (to reuse an earlier pass) has them off, so a check that
//!   shows up there cannot run, let alone complete, without the person.
//! - Words travel only inside same-origin `fetch` calls with `no-store`, never as a
//!   navigation, so they stay out of the browser's history and cache.
//! - A 403 or 429 from a fetch closes the browser and forgets the pass; the card offers
//!   the button again. Nothing retries in the background.

/// What the browser is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No browser.
    Closed,
    /// The window shows Cambridge's home page; the person may be passing the check.
    Checking,
    /// Through: the window's browser closes and a quiet one, scripts off, loads the small
    /// page the fetches run from.
    Settling,
    /// On the small page, out of sight: pages and sounds can be fetched.
    Ready,
    /// Started out of sight to reuse an earlier pass: scripts off, loading the small page.
    Resuming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The card's "去 Cambridge 验证".
    Verify,
    /// A lookup was stopped and an earlier pass may still hold.
    Resume,
    /// One reading of the page on screen: through (a finished Cambridge page, no check)
    /// or not.
    Probe(bool),
    /// The small page finished loading with this HTTP status (0: it failed to load).
    Loaded(u16),
    /// A fetch came back 403 or 429: the pass no longer holds.
    Blocked,
    /// The person closed the window.
    WindowClosed,
    /// Nothing fetched for `IDLE`.
    Idle,
    /// WebView2 could not start, or its process went away.
    Crashed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Start the browser. `scripts` is Cambridge's own scripts.
    Start {
        visible: bool,
        scripts: bool,
    },
    /// Open the home page in the window, where the check shows.
    Home,
    /// Cambridge's scripts off, then the small page.
    Light,
    Show,
    Hide,
    /// Close the browser and end its thread.
    Close,
    /// Fetches may go ahead; wakes the requests waiting for a resume.
    Go,
    /// Wakes the waiting requests with "still stopped"; the card offers the button again.
    Fail,
    /// The person got through: the card looks the word up again.
    Passed,
    /// Note that a pass exists, so a later lookup may resume it.
    Remember,
    Forget,
}

/// Readings in a row that must say "through", so a page caught between two navigations
/// doesn't count (the first run of the premise check was fooled by one).
pub const THROUGH: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    pub phase: Phase,
    through: u8,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            phase: Phase::Closed,
            through: 0,
        }
    }
}

impl Machine {
    pub fn on(&mut self, event: Event) -> Vec<Effect> {
        use {Effect::*, Event::*, Phase::*};
        let (phase, effects) = match (self.phase, event) {
            (Closed, Verify) => (
                Checking,
                vec![
                    Start {
                        visible: true,
                        scripts: true,
                    },
                    Home,
                ],
            ),
            (Closed, Resume) => (
                Resuming,
                vec![
                    Start {
                        visible: false,
                        scripts: false,
                    },
                    Light,
                ],
            ),
            (Checking, Verify) => (Checking, vec![Show]),
            (Checking, Probe(through)) => {
                self.through = if through { self.through + 1 } else { 0 };
                if self.through >= THROUGH {
                    let quiet = Start {
                        visible: false,
                        scripts: false,
                    };
                    (Settling, vec![Hide, Close, quiet, Light])
                } else {
                    (Checking, Vec::new())
                }
            }
            (Checking, WindowClosed) => (Closed, vec![Close, Fail]),
            (Settling, Loaded(200)) => (Ready, vec![Remember, Go, Passed]),
            (Settling, Loaded(_)) => (Closed, vec![Close, Fail]),
            (Resuming, Loaded(200)) => (Ready, vec![Go]),
            (Resuming, Loaded(_)) => (Closed, vec![Close, Forget, Fail]),
            (Ready, Verify) => (Ready, vec![Passed]),
            (Ready, Resume) => (Ready, vec![Go]),
            (Ready, Blocked) => (Closed, vec![Close, Forget, Fail]),
            (Ready, Idle) => (Closed, vec![Close]),
            (Checking | Settling | Ready | Resuming, Crashed) => (Closed, vec![Close, Fail]),
            (phase, _) => (phase, Vec::new()),
        };
        if phase != Checking {
            self.through = 0;
        }
        self.phase = phase;
        effects
    }
}

/// What a fetch should bring back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A page, as text.
    Text,
    /// A sound, as bytes (sent across as base64).
    Bytes,
}

/// One fetch's answer, as the page reported it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reply {
    pub status: u16,
    /// Where the fetch ended up after redirects.
    pub url: String,
    /// `None` when it was longer than the limit, or when bytes were asked for.
    pub text: Option<String>,
    pub bytes: Option<Vec<u8>>,
    /// The fetch itself threw (network error, CORS, page gone).
    pub failed: bool,
}

/// The script that fetches `url` inside the page and posts the answer back with `id`.
/// Same-origin, the browser's own cookies, never from or into the cache.
pub fn fetch_script(id: u64, url: &str, kind: Kind, limit: usize) -> String {
    let url = serde_json::to_string(url).unwrap_or_default();
    let body = match kind {
        Kind::Text => {
            "const t = await r.text();
            if (t.length > LIMIT) out.tooLong = true; else out.text = t;"
        }
        Kind::Bytes => {
            "const b = new Uint8Array(await r.arrayBuffer());
            if (b.length > LIMIT) out.tooLong = true; else {
                let s = '';
                for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));
                out.base64 = btoa(s);
            }"
        }
    }
    .replace("LIMIT", &limit.to_string());
    format!(
        "(async () => {{
            const out = {{id: {id}}};
            try {{
                const r = await fetch({url}, {{credentials: 'include', cache: 'no-store'}});
                out.status = r.status; out.url = r.url;
                {body}
            }} catch (e) {{ out.error = String(e && e.name); }}
            chrome.webview.postMessage(JSON.stringify(out));
        }})()"
    )
}

/// Reads what `fetch_script` posted. `None` when it isn't one of ours.
pub fn parse_reply(json: &str) -> Option<(u64, Reply)> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let id = value.get("id")?.as_u64()?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let bytes = text("base64").map(|b| base64(&b));
    let reply = Reply {
        status: value
            .get("status")
            .and_then(|v| v.as_u64())
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(0),
        url: text("url").unwrap_or_default(),
        text: text("text"),
        failed: value.get("error").is_some() || matches!(bytes, Some(None)),
        bytes: bytes.flatten(),
    };
    Some((id, reply))
}

/// Standard base64 with padding, as `btoa` writes it.
fn base64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let quads = text.len() / 4;
    for (index, quad) in text.chunks(4).enumerate() {
        // Padding only at the very end, and never more than two.
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && index + 1 != quads) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = n << 6 | u32::from(value(c)?);
        }
        n <<= 6 * pad as u32;
        out.extend_from_slice(&n.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

// ---- The bridge: lookups on tokio, the browser on its own thread, the card on the UI thread.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::oneshot;

/// Posted to the card's window: `wparam` 1 when the person got through, 0 when it ended
/// without (window closed, browser gone, pass ran out).
pub const WM_VERIFY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 8;
/// Pages above this are refused, as on the direct path; sounds above `audio`'s own limit.
pub const PAGE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Timeout,
    /// The browser closed before answering.
    Gone,
}

struct Shared {
    machine: Machine,
    /// The card's window; 0 until `init`, so the command-line tools never start a browser.
    app: isize,
    /// The browser's window; 0 while there is none.
    browser: isize,
    commands: VecDeque<Effect>,
    scripts: VecDeque<String>,
    pending: BTreeMap<u64, oneshot::Sender<Reply>>,
    waiters: Vec<oneshot::Sender<bool>>,
    next: u64,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    machine: Machine {
        phase: Phase::Closed,
        through: 0,
    },
    app: 0,
    browser: 0,
    commands: VecDeque::new(),
    scripts: VecDeque::new(),
    pending: BTreeMap::new(),
    waiters: Vec::new(),
    next: 1,
});

fn shared() -> std::sync::MutexGuard<'static, Shared> {
    SHARED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn post(hwnd: isize, message: u32, wparam: usize) {
    use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::PostMessageW};
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut _)),
                message,
                WPARAM(wparam),
                LPARAM(0),
            );
        }
    }
}

/// `%LOCALAPPDATA%\<app identifier>`: the WebView2 data folder (Cambridge's cookies and the
/// browser's own files) and the note that a pass exists. No words are written there.
pub fn data_folder() -> Option<std::path::PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(local).join(crate::settings::IDENTIFIER))
}

fn note() -> Option<std::path::PathBuf> {
    Some(data_folder()?.join("cambridge-pass"))
}

fn remembered() -> bool {
    note().is_some_and(|note| note.exists())
}

/// Called once by the card's window. Until then nothing here starts a browser.
pub fn init(app: isize) {
    shared().app = app;
}

/// Whether the button can be offered: the WebView2 runtime is installed.
pub fn available() -> bool {
    crate::webview::installed()
}

/// Feeds one event to the rules and carries out what they say.
pub fn dispatch(event: Event) {
    let mut start = None;
    let (app, browser) = {
        let mut s = shared();
        if s.app == 0 {
            return;
        }
        for effect in s.machine.on(event) {
            match effect {
                Effect::Start { visible, scripts } => start = Some((visible, scripts)),
                Effect::Home | Effect::Light | Effect::Show | Effect::Hide | Effect::Close => {
                    s.commands.push_back(effect)
                }
                Effect::Go => {
                    for waiter in s.waiters.drain(..) {
                        let _ = waiter.send(true);
                    }
                }
                Effect::Fail => {
                    for waiter in s.waiters.drain(..) {
                        let _ = waiter.send(false);
                    }
                    post(s.app, WM_VERIFY, 0);
                }
                Effect::Passed => post(s.app, WM_VERIFY, 1),
                Effect::Remember => {
                    if let Some(note) = note() {
                        let _ = std::fs::create_dir_all(note.parent().unwrap());
                        let _ = std::fs::write(note, b"");
                    }
                }
                Effect::Forget => {
                    if let Some(note) = note() {
                        let _ = std::fs::remove_file(note);
                    }
                }
            }
        }
        if matches!(s.machine.phase, Phase::Closed) {
            // Requests not yet sent get "gone" now rather than at their deadline.
            s.scripts.clear();
        }
        (s.app, s.browser)
    };
    let _ = app;
    // The old browser (if any) takes its commands up to its `Close` first; the new one,
    // started after the old thread has ended, takes the rest.
    post(browser, crate::webview::WM_WAKE, 0);
    if let Some((visible, scripts)) = start {
        crate::webview::spawn(visible, scripts);
    }
}

/// The browser's window exists (called on its thread).
pub fn register(browser: isize) {
    shared().browser = browser;
}

/// The browser with this window is ending: the fetches it still owed are dropped.
/// Commands stay for a browser started after it, unless none is coming.
pub fn gone(browser: isize) {
    let mut s = shared();
    if s.browser == browser {
        s.browser = 0;
    }
    s.pending.clear();
    if s.machine.phase == Phase::Closed {
        s.commands.clear();
        s.scripts.clear();
    }
}

/// For the browser's thread: its commands, up to and including a `Close` (what follows
/// is for the next browser), then the fetches to run.
pub fn take_work() -> (Vec<Effect>, Vec<String>) {
    let mut s = shared();
    let mut commands = Vec::new();
    while let Some(command) = s.commands.pop_front() {
        commands.push(command);
        if command == Effect::Close {
            return (commands, Vec::new());
        }
    }
    (commands, s.scripts.drain(..).collect())
}

/// Fetches sent and not answered yet; the browser doesn't close for being idle meanwhile.
pub fn busy() -> bool {
    !shared().pending.is_empty()
}

pub fn phase() -> Phase {
    shared().machine.phase
}

/// A fetch's answer, as the page posted it.
pub fn deliver(json: &str) {
    let Some((id, reply)) = parse_reply(json) else {
        return;
    };
    let blocked = matches!(reply.status, 403 | 429);
    if let Some(sender) = shared().pending.remove(&id) {
        let _ = sender.send(reply);
    }
    if blocked {
        dispatch(Event::Blocked);
    }
}

/// Fetches `url` through the verified browser.
///
/// `None`: no browser to use; the caller keeps its own answer. With `stopped` (the direct
/// request was just refused), an earlier pass is tried out of sight first.
pub async fn get(
    url: &str,
    kind: Kind,
    deadline: Instant,
    stopped: bool,
) -> Option<Result<Reply, Failure>> {
    let limit = match kind {
        Kind::Text => PAGE_LIMIT,
        Kind::Bytes => crate::audio::CLIP_LIMIT,
    };
    let deadline = tokio::time::Instant::from_std(deadline);
    let waiting = {
        let mut s = shared();
        if s.app == 0 {
            return None;
        }
        match s.machine.phase {
            Phase::Ready => None,
            Phase::Closed if stopped && remembered() => {
                let (tx, rx) = oneshot::channel();
                s.waiters.push(tx);
                Some((rx, true))
            }
            Phase::Resuming if stopped => {
                let (tx, rx) = oneshot::channel();
                s.waiters.push(tx);
                Some((rx, false))
            }
            _ => return None,
        }
    };
    if let Some((rx, resume)) = waiting {
        if resume {
            dispatch(Event::Resume);
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(true)) => {}
            Ok(_) => return None,
            Err(_) => return Some(Err(Failure::Timeout)),
        }
    }
    let (tx, rx) = oneshot::channel();
    let browser = {
        let mut s = shared();
        if s.machine.phase != Phase::Ready {
            return None;
        }
        let id = s.next;
        s.next += 1;
        s.pending.insert(id, tx);
        s.scripts.push_back(fetch_script(id, url, kind, limit));
        s.browser
    };
    post(browser, crate::webview::WM_WAKE, 0);
    match tokio::time::timeout_at(deadline, rx).await {
        Ok(Ok(reply)) => Some(Ok(reply)),
        Ok(Err(_)) => Some(Err(Failure::Gone)),
        Err(_) => Some(Err(Failure::Timeout)),
    }
}

#[cfg(test)]
mod tests {
    use super::{Effect::*, Event::*, Phase::*, *};

    #[test]
    fn base64_by_hand() {
        assert_eq!(base64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(base64("AAEC/w==").unwrap(), [0, 1, 2, 255]);
        assert_eq!(base64("+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        assert_eq!(base64("").unwrap(), b"");
        for bad in ["SGVsbG8", "SGV$bG8=", "S===", "SGVsbG8=AA"] {
            assert_eq!(base64(bad), None, "{bad}");
        }
    }

    /// Catches: the address breaking out of its string; a cached or cookie-less fetch.
    #[test]
    fn the_fetch_script_quotes_the_address_and_skips_the_cache() {
        let script = fetch_script(
            7,
            "https://dictionary.cambridge.org/a'b\"c",
            Kind::Text,
            100,
        );
        assert!(
            script.contains(r#"fetch("https://dictionary.cambridge.org/a'b\"c""#),
            "{script}"
        );
        assert!(script.contains("cache: 'no-store'") && script.contains("credentials: 'include'"));
        assert!(script.contains("id: 7") && script.contains("100"));
        assert!(script.contains("chrome.webview.postMessage(JSON.stringify("));
        assert!(fetch_script(1, "https://x", Kind::Bytes, 5).contains("btoa("));
        assert!(!fetch_script(1, "https://x", Kind::Text, 5).contains("btoa("));
    }

    #[test]
    fn replies() {
        let page = r#"{"id":3,"status":200,"url":"https://dictionary.cambridge.org/x","text":"<html>é</html>"}"#;
        assert_eq!(
            parse_reply(page),
            Some((
                3,
                Reply {
                    status: 200,
                    url: "https://dictionary.cambridge.org/x".into(),
                    text: Some("<html>é</html>".into()),
                    ..Reply::default()
                }
            ))
        );
        let sound = r#"{"id":4,"status":200,"url":"u","base64":"AAEC/w=="}"#;
        assert_eq!(
            parse_reply(sound).unwrap().1.bytes,
            Some(vec![0, 1, 2, 255])
        );
        let long = r#"{"id":5,"status":200,"url":"u","tooLong":true}"#;
        assert_eq!(parse_reply(long).unwrap().1.text, None);
        let thrown = r#"{"id":6,"error":"TypeError"}"#;
        assert!(parse_reply(thrown).unwrap().1.failed);
        // Broken base64 is a failed fetch, not an empty sound.
        assert!(
            parse_reply(r#"{"id":8,"status":200,"url":"u","base64":"%%"}"#)
                .unwrap()
                .1
                .failed
        );
        for other in [r#"{"status":200}"#, "[]", "not json", r#"{"id":-1}"#] {
            assert_eq!(parse_reply(other), None, "{other}");
        }
    }

    fn run(events: &[Event]) -> (Machine, Vec<Effect>) {
        let mut machine = Machine::default();
        let mut effects = Vec::new();
        for event in events {
            effects.extend(machine.on(*event));
        }
        (machine, effects)
    }

    const ALL: [Event; 11] = [
        Verify,
        Resume,
        Probe(true),
        Probe(false),
        Loaded(200),
        Loaded(403),
        Loaded(0),
        Blocked,
        WindowClosed,
        Idle,
        Crashed,
    ];

    /// The person's way through: window with scripts, two readings, then the small page
    /// out of sight, then the word again.
    #[test]
    fn passing_by_hand() {
        let (machine, effects) = run(&[Verify]);
        assert_eq!(machine.phase, Checking);
        assert_eq!(
            effects,
            [
                Start {
                    visible: true,
                    scripts: true
                },
                Home
            ]
        );
        let (machine, effects) = run(&[Verify, Probe(true)]);
        assert_eq!(
            (machine.phase, effects.len()),
            (Checking, 2),
            "one reading is not enough"
        );
        // Through: the window's browser (430+ MB on the home page) makes way for a quiet
        // one on the small page, the setup measured in the premise check.
        let (machine, effects) = run(&[Verify, Probe(true), Probe(true)]);
        assert_eq!(machine.phase, Settling);
        assert_eq!(
            effects[2..],
            [
                Hide,
                Close,
                Start {
                    visible: false,
                    scripts: false
                },
                Light
            ]
        );
        let (machine, effects) = run(&[Verify, Probe(true), Probe(true), Loaded(200)]);
        assert_eq!(machine.phase, Ready);
        assert_eq!(effects[6..], [Remember, Go, Passed]);
    }

    #[test]
    fn readings_must_follow_each_other() {
        let (machine, _) = run(&[Verify, Probe(true), Probe(false), Probe(true)]);
        assert_eq!(machine.phase, Checking);
    }

    #[test]
    fn closing_the_window_gives_up() {
        let (machine, effects) = run(&[Verify, Probe(false), WindowClosed]);
        assert_eq!(machine.phase, Closed);
        assert_eq!(effects[2..], [Close, Fail]);
        // Pressing the button again while the window is open brings it forward.
        let (machine, effects) = run(&[Verify, Verify]);
        assert_eq!((machine.phase, &effects[2..]), (Checking, &[Show][..]));
    }

    #[test]
    fn the_small_page_failing_after_a_pass_gives_up() {
        for status in [403, 0, 500] {
            let (machine, effects) = run(&[Verify, Probe(true), Probe(true), Loaded(status)]);
            assert_eq!(machine.phase, Closed);
            assert_eq!(effects[6..], [Close, Fail]);
        }
    }

    /// An earlier pass, out of sight: never scripts, never the window.
    #[test]
    fn resuming_an_earlier_pass() {
        let (machine, effects) = run(&[Resume]);
        assert_eq!(machine.phase, Resuming);
        assert_eq!(
            effects,
            [
                Start {
                    visible: false,
                    scripts: false
                },
                Light
            ]
        );
        let (machine, effects) = run(&[Resume, Loaded(200)]);
        assert_eq!((machine.phase, &effects[2..]), (Ready, &[Go][..]));
        // The pass ran out: close and forget; no window, no second try.
        let (machine, effects) = run(&[Resume, Loaded(403)]);
        assert_eq!(
            (machine.phase, &effects[2..]),
            (Closed, &[Close, Forget, Fail][..])
        );
    }

    #[test]
    fn a_pass_running_out_while_ready_closes_and_forgets() {
        let (machine, effects) = run(&[Resume, Loaded(200), Blocked]);
        assert_eq!(
            (machine.phase, &effects[3..]),
            (Closed, &[Close, Forget, Fail][..])
        );
    }

    #[test]
    fn idle_closes_but_keeps_the_pass() {
        let (machine, effects) = run(&[Resume, Loaded(200), Idle]);
        assert_eq!((machine.phase, &effects[3..]), (Closed, &[Close][..]));
    }

    #[test]
    fn verifying_when_already_through_looks_up_again() {
        let (machine, effects) = run(&[Resume, Loaded(200), Verify]);
        assert_eq!((machine.phase, &effects[3..]), (Ready, &[Passed][..]));
    }

    #[test]
    fn a_crash_anywhere_ends_up_closed() {
        for start in [
            &[Verify][..],
            &[Verify, Probe(true), Probe(true)],
            &[Resume],
            &[Resume, Loaded(200)],
        ] {
            let mut events = start.to_vec();
            events.push(Crashed);
            let (machine, effects) = run(&events);
            assert_eq!(machine.phase, Closed, "{start:?}");
            assert_eq!(effects[effects.len() - 2..], [Close, Fail], "{start:?}");
        }
    }

    #[test]
    fn closed_ignores_what_only_a_browser_could_say() {
        for event in [
            Probe(true),
            Probe(false),
            Loaded(200),
            Blocked,
            WindowClosed,
            Idle,
            Crashed,
        ] {
            let (machine, effects) = run(&[event]);
            assert_eq!((machine.phase, effects), (Closed, Vec::new()), "{event:?}");
        }
    }

    /// The rule the whole design rests on, over every sequence of up to five events:
    /// a browser out of sight never runs Cambridge's scripts, and the window is shown only
    /// in answer to the person's own click.
    #[test]
    fn scripts_only_ever_run_in_the_window_the_person_opened() {
        fn walk(machine: Machine, depth: usize, clicked: bool) {
            if depth == 0 {
                return;
            }
            for event in ALL {
                let mut next = machine;
                let clicked = clicked || event == Verify;
                for effect in next.on(event) {
                    if let Start { visible, scripts } = effect {
                        assert_eq!(visible, scripts, "after {event:?} from {machine:?}");
                        assert!(!visible || event == Verify, "window without a click");
                    }
                    if matches!(effect, Show | Home) {
                        assert!(event == Verify && clicked, "{effect:?} after {event:?}");
                    }
                }
                // Out of sight and not Checking means the small page, scripts off.
                walk(next, depth - 1, clicked);
            }
        }
        walk(Machine::default(), 5, false);
    }
}
