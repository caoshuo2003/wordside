//! Hover lookup on the screen (PRD 2.4 “悬空取词”, the 2026-11-28 final design): the pointer
//! that stands in for the pointer, the highlight and the line under a word, the low-level
//! hooks that exist only while hovering, the hidden system pointer, and the thread that
//! reads the screen. What to do is decided in `hover`; this file only carries it out.
//!
//! The pointer and the highlight are small layered windows that let the mouse through and
//! keep themselves out of screen captures, so the reading never sees them. The system
//! pointer is swapped for a blank one while hovering and put back on the way out, on a
//! panic, and at every start (a hover cut short by a killed process would leave it blank).
use crate::{
    capture::copy_policy::own_input,
    capture::ScreenRect,
    hover::{Do, Found, Hover, Key, Mark, Reading},
    ocr::{self, Tone},
    panel::{Curve, Tween},
};
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering},
        mpsc::{channel, Receiver, Sender},
        Mutex,
    },
    time::Instant,
};
use windows::{
    core::{w, Interface, Result},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Direct2D::{Common::*, *},
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::*,
        },
        System::{
            Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
            LibraryLoader::GetModuleHandleW,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Accessibility::{CUIAutomation, IUIAutomation},
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
};
use windows_numerics::{Matrix3x2, Vector2};

/// Posted to the app's window when hover lookup has something for it (`take`).
pub const WM_HOVER: u32 = WM_APP + 14;
const WM_H_MOVE: u32 = WM_APP + 15;
const WM_H_PRESS: u32 = WM_APP + 16;
const WM_H_KEY: u32 = WM_APP + 17;
const WM_H_WHEEL: u32 = WM_APP + 18;
const WM_H_READ: u32 = WM_APP + 19;
const WM_H_OURS: u32 = WM_APP + 20;
const WM_H_RELEASE: u32 = WM_APP + 21;
const ANIM_TIMER: usize = 1;
const RULE_TIMER: usize = 2;

/// The pointer, in DIPs from the point it points at (round 3, 2026-11-30: the ring was
/// hard to tell apart and to drag with): an I-beam, its stem from y −8 to 8 and its bars 6
/// across, with a small loop of radius 2.5 at (7.5, −7.5) for hover lookup. Lines of 1.5
/// in ink, over the same lines 4.5 wide in paper, with round ends.
const BEAM: f32 = 8.0;
const BAR: f32 = 3.0;
const LOOP_AT: f32 = 7.5;
const LOOP_R: f32 = 2.5;
const STROKE: f32 = 1.5;
const EDGE: f32 = 4.5;
/// The window around it, centred on the point.
const ICON_BOX: f32 = 28.0;
/// Its ink while still looking (grey) and while on a word read or dragging (black, `INK`),
/// crossing over in 0.2 s.
const GREY: u32 = 0x6b6b67;
const INK_TIME: f32 = 0.2;
const FAINT_SCALE: f32 = 0.77;
const FAINT_ALPHA: f32 = 0.3;
/// The highlight grows the word by this, with rounded corners of 4; the line sits 2 below
/// it, 2 high.
const MARGIN: f32 = 3.0;
const LINE_GAP: f32 = 2.0;
const LINE_H: f32 = 2.0;
/// A drag's selection is drawn like selected text: not grown across, 3 above and below,
/// corners of 2.
const SELECT_RADIUS: f32 = 2.0;
/// Round 2: the deep part slides to another part of the word in 0.2 s; leaving hover
/// lookup for a selection's card, the pointer fades in 0.12 s and the highlight in 0.2 s.
const SLIDE: f32 = 0.2;
const ICON_OUT: f32 = 0.12;
const MARK_OUT: f32 = 0.2;
/// The shortcut's keys still down after the press are left alone at most this long.
const SETTLE_MS: u64 = 2000;
/// The part of the screen read around the pointer, in DIPs.
const READ_W: f32 = 640.0;
const READ_H: f32 = 160.0;

const INK: u32 = 0x1c1c1b;
const PAPER: u32 = 0xfbfbfa;
const LIGHT_INK: u32 = 0xededeb;

/// What the app has to do; taken after `WM_HOVER`.
#[derive(Debug)]
pub enum Act {
    Open(Found),
    CloseCard,
    Type(char),
    /// Hover lookup ended; the card, if open, stays.
    Exited,
}

/// A small window drawn with per-pixel alpha.
struct Layer {
    hwnd: HWND,
    dc: HDC,
    bitmap: Option<HBITMAP>,
    target: Option<ID2D1DCRenderTarget>,
    size: (i32, i32),
}

impl Layer {
    unsafe fn new(class: windows::core::PCWSTR) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // Out of screen captures, so the reading never sees the pointer or the highlight.
            // `--hover-visible` (development) leaves them in, to photograph them.
            if !crate::app::flag("--hover-visible") {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            Ok(Self {
                hwnd,
                dc,
                bitmap: None,
                target: None,
                size: (0, 0),
            })
        }
    }

    /// Draws `paint` (in DIPs, scaled by `scale`) into a `size` window at `origin`.
    fn show(
        &mut self,
        factory: &ID2D1Factory,
        origin: POINT,
        size: (i32, i32),
        scale: f32,
        alpha: f32,
        paint: impl FnOnce(&ID2D1RenderTarget) -> Result<()>,
    ) {
        unsafe {
            if size != self.size || self.bitmap.is_none() {
                if let Some(old) = self.bitmap.take() {
                    let _ = DeleteObject(old.into());
                }
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: size.0.max(1),
                        biHeight: -size.1.max(1),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                if let Ok(bitmap) =
                    CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                {
                    SelectObject(self.dc, bitmap.into());
                    self.bitmap = Some(bitmap);
                }
                self.size = size;
                self.target = None;
            }
            if self.bitmap.is_none() {
                return;
            }
            if self.target.is_none() {
                self.target = factory
                    .CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        ..Default::default()
                    })
                    .ok();
            }
            let Some(target) = self.target.as_ref() else {
                return;
            };
            let area = RECT {
                left: 0,
                top: 0,
                right: size.0,
                bottom: size.1,
            };
            let drawn = (|| -> Result<()> {
                target.BindDC(self.dc, &area)?;
                target.BeginDraw();
                target.Clear(Some(&colour(0, 0.0)));
                target.SetTransform(&Matrix3x2::scale(scale, scale));
                let painted = paint(&target.cast::<ID2D1RenderTarget>()?);
                target.EndDraw(None, None)?;
                painted
            })();
            if drawn.is_err() {
                self.target = None;
                return;
            }
            let _ = GdiFlush();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&origin),
                Some(&SIZE {
                    cx: size.0,
                    cy: size.1,
                }),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if !IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if let Some(bitmap) = self.bitmap.take() {
                let _ = DeleteObject(bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The highlight as drawn: the deep part (sliding from `from` when it moved within the
/// word), the pad of the whole word, or a drag's selection.
struct Shown {
    mark: Mark,
    /// Fades in and out.
    shown: Tween,
    /// When the line started running.
    line: Option<Instant>,
    /// Where the deep part slides from, 0 → 1.
    from: Option<(ScreenRect, Tween)>,
    /// A drag's selection, shaped like selected text.
    select: bool,
}

impl Shown {
    /// The deep part now, partway through a slide.
    fn deep(&self, now: Instant) -> ScreenRect {
        let to = self.mark.deep;
        let Some((from, slide)) = &self.from else {
            return to;
        };
        let k = slide.value(now);
        let mix = |a: i32, b: i32| a + ((b - a) as f32 * k).round() as i32;
        ScreenRect {
            left: mix(from.left, to.left),
            top: to.top,
            right: mix(from.right, to.right),
            bottom: to.bottom,
        }
    }

    fn moving(&self, now: Instant) -> bool {
        self.shown.moving(now)
            || self.line.is_some()
            || self
                .from
                .as_ref()
                .is_some_and(|(_, slide)| slide.moving(now))
    }
}

/// One stay in hover lookup.
struct Session {
    rules: Hover,
    at: (i32, i32),
    scale: f32,
    faint: Tween,
    /// The pointer's ink: 0 grey, 1 black.
    ink: Tween,
    mark: Option<Shown>,
    /// A highlight on its way out.
    fading: Option<Shown>,
    over_ours: bool,
    guard: Option<Hooks>,
    reader: Option<Sender<Job>>,
    /// Left for a selection's card: the pointer and the highlight fade out, then it goes.
    ending: Option<(Instant, Tween)>,
}

struct View {
    owner: HWND,
    factory: ID2D1Factory,
    ring: Layer,
    mark: Layer,
    session: Option<Session>,
    out: Vec<Act>,
}

thread_local! { static VIEW: RefCell<Option<View>> = const { RefCell::new(None) }; }

fn with<T>(run: impl FnOnce(&mut View) -> T) -> Option<T> {
    VIEW.with(|cell| {
        cell.try_borrow_mut()
            .ok()
            .and_then(|mut view| view.as_mut().map(run))
    })
}

/// Makes the (hidden) windows; `owner` hears `WM_HOVER`.
pub fn create(owner: HWND) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("WordSideHover"),
            ..Default::default()
        });
        let view = View {
            owner,
            factory: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
            ring: Layer::new(w!("WordSideHover"))?,
            mark: Layer::new(w!("WordSideHover"))?,
            session: None,
            out: Vec::new(),
        };
        VIEW.with(|cell| *cell.borrow_mut() = Some(view));
    }
    Ok(())
}

pub fn destroy() {
    exit();
    VIEW.with(|cell| {
        if let Ok(mut view) = cell.try_borrow_mut() {
            view.take();
        }
    });
}

pub fn active() -> bool {
    with(|view| view.session.as_ref().is_some_and(|s| s.ending.is_none())).unwrap_or(false)
}

/// What the app has to do now.
pub fn take() -> Vec<Act> {
    with(|view| std::mem::take(&mut view.out)).unwrap_or_default()
}

/// Puts the user's own pointers back (the blank one from a hover goes).
pub fn restore_cursors() {
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
}

const CURSORS: [u32; 14] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
    32651,
];

/// Every system pointer becomes blank, so only the pointer shows.
fn blank_cursors() {
    unsafe {
        let and = [0xffu8; 32 * 32 / 8];
        let xor = [0u8; 32 * 32 / 8];
        let Ok(instance) = GetModuleHandleW(None) else {
            return;
        };
        let Ok(blank) = CreateCursor(
            Some(instance.into()),
            0,
            0,
            32,
            32,
            and.as_ptr() as _,
            xor.as_ptr() as _,
        ) else {
            return;
        };
        for id in CURSORS {
            // `SetSystemCursor` takes the cursor it is given, so each gets its own copy.
            if let Ok(copy) = CopyIcon(HICON(blank.0)) {
                let _ = SetSystemCursor(HCURSOR(copy.0), SYSTEM_CURSOR_ID(id));
            }
        }
        let _ = DestroyCursor(blank);
    }
}

fn screen_scale(at: (i32, i32)) -> f32 {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
        x.max(96) as f32 / 96.0
    }
}

fn cursor() -> (i32, i32) {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    (point.x, point.y)
}

/// Starts hover lookup at the pointer; `card` says whether a card is open. `held` is the
/// shortcut's own key: until it and the modifiers are up, keys are left alone. Returns when
/// the pointer was drawn.
pub fn enter(card: bool, held: Option<u32>) -> Option<Instant> {
    // A hover still fading out goes at once.
    finish();
    HELD_KEY.store(held.unwrap_or(0), Ordering::SeqCst);
    SETTLE_UNTIL.store(now_ms() + SETTLE_MS, Ordering::SeqCst);
    let at = cursor();
    let scale = screen_scale(at);
    let target = with(|view| view.ring.hwnd);
    let target = target?;
    let reader = start_reader(target);
    // The pointer first: installing the hooks waits for their thread, and swapping the 14
    // system pointers takes a moment more; neither should hold the pointer back.
    with(|view| {
        let now = Instant::now();
        view.session = Some(Session {
            rules: Hover::new(at, scale, card, now),
            at,
            scale,
            faint: Tween::at(0.0, 0.2, Curve::EaseOut),
            ink: Tween::at(0.0, INK_TIME, Curve::EaseOut),
            mark: None,
            fading: None,
            over_ours: false,
            guard: None,
            reader: Some(reader),
            ending: None,
        });
        view.draw();
        view.schedule();
    });
    let drawn = Instant::now();
    let guard = Hooks::start(target);
    blank_cursors();
    with(|view| {
        if let Some(session) = view.session.as_mut() {
            session.guard = guard;
        }
    });
    Some(drawn)
}

/// `--hover` (development): the pointer at (600, 400) and whatever word the reader finds
/// there, highlighted with its line running. No hooks, no hidden pointer, no card: it only
/// shows what hover lookup draws and reads.
pub fn demo() {
    let at = (600, 400);
    let scale = screen_scale(at);
    // Read as the reader thread does, off the window's thread (see `ocr::off_window`).
    let reading = ocr::off_window(move || {
        let engine = ocr::engine();
        let automation: Option<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
        read_at(
            engine.as_ref(),
            automation.as_ref(),
            &Job {
                at,
                scale,
                serial: 0,
            },
        )
    })
    .unwrap_or(Reading::Nothing);
    with(|view| {
        let now = Instant::now();
        let mut rules = Hover::new(at, scale, false, now - crate::hover::STILL);
        let serial = rules
            .tick(now)
            .iter()
            .find_map(|act| match act {
                Do::Read { serial, .. } => Some(*serial),
                _ => None,
            })
            .unwrap_or(0);
        let acts = rules.read(serial, reading, now);
        view.session = Some(Session {
            rules,
            at,
            scale,
            faint: Tween::at(0.0, 0.2, Curve::EaseOut),
            ink: Tween::at(0.0, INK_TIME, Curve::EaseOut),
            mark: None,
            fading: None,
            over_ours: false,
            guard: None,
            reader: None,
            ending: None,
        });
        // Drawn as the rules said. Without a reader their timer never runs, so the line
        // runs out and no card opens.
        view.apply(acts);
    });
}

/// Ends hover lookup: the pointer comes back, the hooks and windows go, and the reader
/// stops (its OCR engine with it). The card, if open, stays.
pub fn exit() {
    let ended = with(|view| {
        let ended = view.session.take();
        view.ring.hide();
        view.mark.hide();
        unsafe {
            let _ = KillTimer(Some(view.ring.hwnd), ANIM_TIMER);
            let _ = KillTimer(Some(view.ring.hwnd), RULE_TIMER);
        }
        ended
    })
    .flatten();
    if let Some(session) = ended {
        drop(session.guard);
        drop(session.reader);
        restore_cursors();
    }
}

/// Ends hover lookup for a selection's card (round 2): the arrow comes back and the hooks
/// go at once; the pointer fades in 0.12 s and the highlight in 0.2 s.
pub fn exit_fading() {
    let now = Instant::now();
    let ended = with(|view| {
        let session = view.session.as_mut()?;
        if session.ending.is_some() {
            return None;
        }
        let mut ring = Tween::at(1.0, ICON_OUT, Curve::EaseOut);
        ring.go(0.0, now);
        session.ending = Some((now, ring));
        if let Some(mut mark) = session.mark.take() {
            mark.shown = Tween::at(mark.shown.value(now), MARK_OUT, Curve::EaseOut);
            mark.shown.go(0.0, now);
            mark.line = None;
            session.fading = Some(mark);
        }
        unsafe {
            let _ = KillTimer(Some(view.ring.hwnd), RULE_TIMER);
            SetTimer(Some(view.ring.hwnd), ANIM_TIMER, 16, None);
        }
        Some((session.guard.take(), session.reader.take()))
    })
    .flatten();
    if let Some((guard, reader)) = ended {
        drop(guard);
        drop(reader);
        restore_cursors();
    }
}

/// A fading end is over: the windows go.
fn finish() {
    let done = with(|view| {
        if view.session.as_ref().is_some_and(|s| s.ending.is_some()) {
            view.session = None;
            view.ring.hide();
            view.mark.hide();
            unsafe {
                let _ = KillTimer(Some(view.ring.hwnd), ANIM_TIMER);
            }
        }
    });
    let _ = done;
}

/// The card opened or went away.
pub fn card(open: bool) {
    with(|view| {
        if let Some(session) = view.session.as_mut() {
            let acts = session.rules.card(open);
            view.apply(acts);
        }
    });
    CARD_OPEN.store(open, Ordering::SeqCst);
}

impl View {
    /// Carries out what the rules said.
    fn apply(&mut self, acts: Vec<Do>) {
        let now = Instant::now();
        let mut exit = false;
        for act in acts {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            match act {
                Do::Read { at, serial } => {
                    // Never WordSide's own windows (the card): the pointer is an arrow there.
                    if !session.over_ours {
                        if let Some(reader) = &session.reader {
                            let _ = reader.send(Job {
                                at,
                                scale: session.scale,
                                serial,
                            });
                        }
                    }
                }
                Do::Highlight { mark, line, slide } => {
                    let line = line.then_some(now);
                    match session.mark.as_mut() {
                        // The same word: the deep part slides over, the pad stays.
                        Some(old) if slide && !old.select => {
                            let mut go = Tween::at(0.0, SLIDE, Curve::EaseOut);
                            go.go(1.0, now);
                            old.from = Some((old.deep(now), go));
                            old.mark = mark;
                            old.line = line;
                        }
                        _ => {
                            if let Some(mut old) = session.mark.take() {
                                if !old.select && old.mark.deep != mark.deep {
                                    old.shown.go(0.0, now);
                                    old.line = None;
                                    session.fading = Some(old);
                                }
                            }
                            let mut shown = Tween::at(0.0, 0.2, Curve::EaseOut);
                            shown.go(1.0, now);
                            session.mark = Some(Shown {
                                mark,
                                shown,
                                line,
                                from: None,
                                select: false,
                            });
                        }
                    }
                    session.faint.go(0.0, now);
                }
                Do::Select { rect, tone } => {
                    // Follows the pointer as selected text does: no fading in.
                    session.fading = None;
                    session.mark = Some(Shown {
                        mark: Mark {
                            deep: rect,
                            pad: None,
                            tone,
                        },
                        shown: Tween::at(1.0, 0.2, Curve::EaseOut),
                        line: None,
                        from: None,
                        select: true,
                    });
                }
                Do::StopLine => {
                    if let Some(mark) = session.mark.as_mut() {
                        mark.line = None;
                    }
                }
                Do::Unhighlight => {
                    if let Some(mut old) = session.mark.take() {
                        old.shown.go(0.0, now);
                        old.line = None;
                        session.fading = Some(old);
                    }
                }
                Do::Faint(on) => session.faint.go(if on { 1.0 } else { 0.0 }, now),
                Do::Ink(black) => session.ink.go(if black { 1.0 } else { 0.0 }, now),
                Do::Open(found) => {
                    if let Some(mark) = session.mark.as_mut() {
                        mark.line = None;
                    }
                    self.out.push(Act::Open(found));
                }
                Do::CloseCard => self.out.push(Act::CloseCard),
                Do::Type(letter) => self.out.push(Act::Type(letter)),
                Do::Exit => exit = true,
            }
        }
        if !self.out.is_empty() || exit {
            if exit {
                self.out.push(Act::Exited);
            }
            unsafe {
                let _ = PostMessageW(Some(self.owner), WM_HOVER, WPARAM(0), LPARAM(0));
            }
        }
        self.draw();
        self.schedule();
    }

    /// Sets the rules' timer for their next deadline, and the frame timer while anything
    /// moves.
    fn schedule(&self) {
        let Some(session) = &self.session else {
            return;
        };
        let now = Instant::now();
        unsafe {
            // No reader: the `--hover` demo, which only draws, or a hover on its way out.
            let deciding = session.reader.is_some();
            if let Some(next) = session.rules.next().filter(|_| deciding) {
                let wait = next.saturating_duration_since(now).as_millis().max(1) as u32;
                SetTimer(Some(self.ring.hwnd), RULE_TIMER, wait, None);
            } else {
                let _ = KillTimer(Some(self.ring.hwnd), RULE_TIMER);
            }
            let moving = session.faint.moving(now)
                || session.ink.moving(now)
                || session.mark.as_ref().is_some_and(|m| m.moving(now))
                || session.fading.is_some()
                || session.ending.is_some();
            if moving {
                SetTimer(Some(self.ring.hwnd), ANIM_TIMER, 16, None);
            } else {
                let _ = KillTimer(Some(self.ring.hwnd), ANIM_TIMER);
            }
        }
    }

    fn draw(&mut self) {
        let now = Instant::now();
        let factory = self.factory.clone();
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let scale = session.scale;
        let leaving = session.ending.as_ref().map(|(_, ring)| ring.value(now));
        if let Some((since, _)) = session.ending {
            if now.saturating_duration_since(since).as_secs_f32() >= MARK_OUT {
                self.session = None;
                self.ring.hide();
                self.mark.hide();
                unsafe {
                    let _ = KillTimer(Some(self.ring.hwnd), ANIM_TIMER);
                }
                return;
            }
        }
        // The pointer: hidden over WordSide's own windows, where the arrow is back.
        if session.over_ours || leaving.is_some_and(|alpha| alpha <= 0.0) {
            self.ring.hide();
        } else {
            let faint = session.faint.value(now);
            let black = session.ink.value(now);
            let grow = 1.0 + (FAINT_SCALE - 1.0) * faint;
            let alpha = (1.0 + (FAINT_ALPHA - 1.0) * faint) * leaving.unwrap_or(1.0);
            let side = (ICON_BOX * scale).round() as i32;
            let origin = POINT {
                x: session.at.0 - side / 2,
                y: session.at.1 - side / 2,
            };
            self.ring
                .show(&factory, origin, (side, side), scale, alpha, |t| unsafe {
                    let at = |x: f32, y: f32| Vector2 {
                        X: ICON_BOX / 2.0 + x * grow,
                        Y: ICON_BOX / 2.0 + y * grow,
                    };
                    let ends = t.GetFactory()?.CreateStrokeStyle(
                        &D2D1_STROKE_STYLE_PROPERTIES {
                            startCap: D2D1_CAP_STYLE_ROUND,
                            endCap: D2D1_CAP_STYLE_ROUND,
                            lineJoin: D2D1_LINE_JOIN_ROUND,
                            ..Default::default()
                        },
                        None,
                    )?;
                    let lines = [
                        (at(0.0, -BEAM), at(0.0, BEAM)),
                        (at(-BAR, -BEAM), at(BAR, -BEAM)),
                        (at(-BAR, BEAM), at(BAR, BEAM)),
                    ];
                    let ring = round(at(LOOP_AT, -LOOP_AT), LOOP_R * grow);
                    // Paper under the ink, so it shows on any background.
                    let paper = t.CreateSolidColorBrush(&colour(PAPER, 0.9), None)?;
                    let ink = t.CreateSolidColorBrush(&blend(GREY, INK, black), None)?;
                    for (brush, width) in [(&paper, EDGE), (&ink, STROKE)] {
                        for (from, to) in lines {
                            t.DrawLine(from, to, brush, width * grow, &ends);
                        }
                        t.DrawEllipse(&ring, brush, width * grow, &ends);
                    }
                    Ok(())
                });
        }
        // The highlight and its line; a fading one is drawn until it is gone.
        if session
            .fading
            .as_ref()
            .is_some_and(|m| !m.shown.moving(now))
        {
            session.fading = None;
        }
        let mark = session.mark.as_ref().or(session.fading.as_ref());
        let Some(mark) = mark else {
            self.mark.hide();
            return;
        };
        let alpha = mark.shown.value(now);
        let line = mark.line.map(|since| {
            (now.saturating_duration_since(since).as_secs_f32() / crate::hover::LINE.as_secs_f32())
                .min(1.0)
        });
        let deep = mark.deep(now);
        if mark.select && deep.right <= deep.left {
            self.mark.hide();
            return;
        }
        let px = |dips: f32| (dips * scale).round() as i32;
        // The window holds the pad and the deep part, grown by 3, and the line below.
        let outer = mark.mark.pad.map_or(deep, |pad| ScreenRect {
            left: pad.left.min(deep.left),
            top: pad.top.min(deep.top),
            right: pad.right.max(deep.right),
            bottom: pad.bottom.max(deep.bottom),
        });
        let origin = POINT {
            x: outer.left - px(MARGIN) - 1,
            y: outer.top - px(MARGIN) - 1,
        };
        let size = (
            outer.right - outer.left + 2 * px(MARGIN) + 2,
            outer.bottom - outer.top + 2 * px(MARGIN) + px(LINE_GAP + LINE_H) + 2,
        );
        // A screen rectangle in the window's DIPs, grown by `across` and `down`.
        let place = |r: ScreenRect, across: f32, down: f32| D2D_RECT_F {
            left: (r.left - origin.x) as f32 / scale - across,
            top: (r.top - origin.y) as f32 / scale - down,
            right: (r.right - origin.x) as f32 / scale + across,
            bottom: (r.bottom - origin.y) as f32 / scale + down,
        };
        let tone = mark.mark.tone;
        let (select, pad) = (mark.select, mark.mark.pad);
        self.mark
            .show(&factory, origin, size, scale, alpha, |t| unsafe {
                let (fill, rim, ink) = match tone {
                    Tone::Light => ((INK, 0.12), None, INK),
                    Tone::Dark => ((LIGHT_INK, 0.24), None, LIGHT_INK),
                    Tone::Middle => ((INK, 0.14), Some((PAPER, 0.75)), INK),
                };
                let brush = t.CreateSolidColorBrush(&colour(fill.0, fill.1), None)?;
                // The pad under the whole word, about half as deep, without a rim.
                if let Some(pad) = pad {
                    let under = match tone {
                        Tone::Light => (INK, 0.06),
                        Tone::Dark => (LIGHT_INK, 0.10),
                        Tone::Middle => (INK, 0.07),
                    };
                    brush.SetColor(&colour(under.0, under.1));
                    t.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: place(pad, MARGIN, MARGIN),
                            radiusX: 4.0,
                            radiusY: 4.0,
                        },
                        &brush,
                    );
                    brush.SetColor(&colour(fill.0, fill.1));
                }
                let area = if select {
                    D2D1_ROUNDED_RECT {
                        rect: place(deep, 0.0, MARGIN),
                        radiusX: SELECT_RADIUS,
                        radiusY: SELECT_RADIUS,
                    }
                } else {
                    D2D1_ROUNDED_RECT {
                        rect: place(deep, MARGIN, MARGIN),
                        radiusX: 4.0,
                        radiusY: 4.0,
                    }
                };
                t.FillRoundedRectangle(&area, &brush);
                if let Some((rim, a)) = rim.filter(|_| !select) {
                    brush.SetColor(&colour(rim, a));
                    t.DrawRoundedRectangle(&area, &brush, 1.0, None);
                }
                if let Some(progress) = line {
                    let r = area.rect;
                    let bar = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: r.left,
                            top: r.bottom + LINE_GAP,
                            right: r.left + (r.right - r.left) * progress,
                            bottom: r.bottom + LINE_GAP + LINE_H,
                        },
                        radiusX: 1.0,
                        radiusY: 1.0,
                    };
                    if tone == Tone::Middle {
                        brush.SetColor(&colour(PAPER, 1.0));
                        t.DrawRoundedRectangle(&bar, &brush, 1.0, None);
                    }
                    brush.SetColor(&colour(ink, 1.0));
                    t.FillRoundedRectangle(&bar, &brush);
                }
                Ok(())
            });
    }
}

fn colour(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 0xff) as f32 / 255.0,
        g: ((rgb >> 8) & 0xff) as f32 / 255.0,
        b: (rgb & 0xff) as f32 / 255.0,
        a: alpha,
    }
}

/// `from` turning into `to` by `amount` (0 to 1), opaque.
fn blend(from: u32, to: u32, amount: f32) -> D2D1_COLOR_F {
    let (a, b) = (colour(from, 1.0), colour(to, 1.0));
    let mix = |x: f32, y: f32| x + (y - x) * amount.clamp(0.0, 1.0);
    D2D1_COLOR_F {
        r: mix(a.r, b.r),
        g: mix(a.g, b.g),
        b: mix(a.b, b.b),
        a: 1.0,
    }
}

fn round(centre: Vector2, radius: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE {
        point: centre,
        radiusX: radius,
        radiusY: radius,
    }
}

/// Runs `step` on the session's rules and carries out the answer.
fn step(run: impl FnOnce(&mut Session, Instant) -> Vec<Do>) {
    with(|view| {
        if let Some(session) = view.session.as_mut().filter(|s| s.ending.is_none()) {
            let acts = run(session, Instant::now());
            view.apply(acts);
        }
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_H_MOVE => {
                MOVE_PENDING.store(false, Ordering::SeqCst);
                let at = (
                    LAST[0].load(Ordering::SeqCst),
                    LAST[1].load(Ordering::SeqCst),
                );
                step(|session, now| {
                    session.at = at;
                    let scale = screen_scale(at);
                    if scale != session.scale {
                        session.scale = scale;
                        session.rules.set_scale(scale);
                    }
                    session.rules.moved(at, now)
                });
                with(|view| view.draw());
                LRESULT(0)
            }
            WM_H_OURS => {
                let ours = wparam.0 != 0;
                crate::app::note_timing(|| format!("over WordSide: {ours}"));
                with(|view| {
                    if let Some(session) = view.session.as_mut() {
                        session.over_ours = ours;
                    }
                    view.draw();
                });
                // The arrow over the card; blank again off it.
                if ours {
                    restore_cursors();
                } else {
                    blank_cursors();
                }
                LRESULT(0)
            }
            WM_H_PRESS => {
                let at = ((lparam.0 & 0xffff_ffff) as i32, (lparam.0 >> 32) as i32);
                step(|session, _| session.rules.press(at));
                LRESULT(0)
            }
            WM_H_RELEASE => {
                let at = ((lparam.0 & 0xffff_ffff) as i32, (lparam.0 >> 32) as i32);
                step(|session, _| session.rules.release(at));
                LRESULT(0)
            }
            WM_H_WHEEL => {
                if wparam.0 != 0 {
                    // Outside an open card: the card goes, as its own rule says.
                    with(|view| {
                        view.out.push(Act::CloseCard);
                        let _ = PostMessageW(Some(view.owner), WM_HOVER, WPARAM(0), LPARAM(0));
                    });
                }
                step(|session, now| session.rules.wheel(now));
                LRESULT(0)
            }
            WM_H_KEY => {
                let key = match wparam.0 {
                    1 => Key::Esc,
                    2 => Key::Letter(char::from_u32(lparam.0 as u32).unwrap_or('a')),
                    _ => Key::Other,
                };
                step(|session, now| session.rules.key(key, now).1);
                LRESULT(0)
            }
            WM_H_READ => {
                let answer = READ.lock().ok().and_then(|mut slot| slot.take());
                if let Some((serial, reading)) = answer {
                    step(|session, now| {
                        let acts = session.rules.read(serial, reading, now);
                        // What the rules made of it, by kind only.
                        crate::app::note_timing(|| {
                            let kinds: Vec<&str> = acts
                                .iter()
                                .map(|act| match act {
                                    Do::Highlight { .. } => "highlight",
                                    Do::Faint(true) => "faint",
                                    Do::Ink(true) => "black",
                                    Do::Ink(false) => "grey",
                                    _ => "other",
                                })
                                .collect();
                            format!("rules: serial {serial} -> {kinds:?}")
                        });
                        acts
                    });
                }
                LRESULT(0)
            }
            WM_TIMER => {
                match wparam.0 {
                    RULE_TIMER => {
                        let _ = KillTimer(Some(hwnd), RULE_TIMER);
                        step(|session, now| session.rules.tick(now));
                    }
                    ANIM_TIMER => {
                        with(|view| {
                            view.draw();
                            view.schedule();
                        });
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---- The reader --------------------------------------------------------------------------

struct Job {
    at: (i32, i32),
    scale: f32,
    serial: u64,
}

/// The latest answer, picked up on `WM_H_READ`.
static READ: Mutex<Option<(u64, Reading)>> = Mutex::new(None);

/// A thread that reads the screen around the pointer, off the window's thread (OCR and
/// UI Automation both block). It ends, and lets its OCR engine go, when the sender drops.
fn start_reader(target: HWND) -> Sender<Job> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = channel();
    let target = target.0 as isize;
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let engine = ocr::engine();
        let automation: Option<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
        while let Ok(mut job) = rx.recv() {
            // Only the latest place matters.
            while let Ok(newer) = rx.try_recv() {
                job = newer;
            }
            let reading = read_at(engine.as_ref(), automation.as_ref(), &job);
            if let Ok(mut slot) = READ.lock() {
                *slot = Some((job.serial, reading));
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(target as *mut _)),
                    WM_H_READ,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    });
    tx
}

fn read_at(
    engine: Option<&windows::Media::Ocr::OcrEngine>,
    automation: Option<&IUIAutomation>,
    job: &Job,
) -> Reading {
    let point = POINT {
        x: job.at.0,
        y: job.at.1,
    };
    // R-08: a password box right under the pointer is never photographed.
    let protected = automation.is_some_and(|automation| unsafe {
        automation
            .ElementFromPoint(point)
            .and_then(|element| element.CurrentIsPassword())
            .is_ok_and(|password| password.as_bool())
    });
    if protected {
        crate::app::note_timing(|| "read: password box".into());
        return Reading::Nothing;
    }
    let Some(engine) = engine else {
        crate::app::note_timing(|| "read: no engine".into());
        return Reading::Nothing;
    };
    let started = Instant::now();
    let (half_w, half_h) = (
        (READ_W * job.scale / 2.0).round() as i32,
        (READ_H * job.scale / 2.0).round() as i32,
    );
    let Some(grab) = ocr::grab((
        job.at.0 - half_w,
        job.at.1 - half_h,
        job.at.0 + half_w,
        job.at.1 + half_h,
    )) else {
        crate::app::note_timing(|| "read: no grab".into());
        return Reading::Nothing;
    };
    // The line of the word under the pointer, with its letter edges worked out now: the
    // grab goes right after, read or not.
    let mut words = ocr::read(engine, &grab).ok();
    // Round 5: nothing read at the pointer: a strip around it, enlarged, read once more.
    let mut again: Option<(bool, f64)> = None;
    if let Some(first) = words.take_if(|first| ocr::nearest(first, job.at, job.scale).is_none()) {
        let since = Instant::now();
        let grabbed = ScreenRect {
            left: grab.left,
            top: grab.top,
            right: grab.left + grab.width,
            bottom: grab.top + grab.height,
        };
        let strip = ocr::strip(job.at, job.scale, grabbed);
        let factor = ocr::zoom(
            (strip.right - strip.left, strip.bottom - strip.top),
            ocr::largest(),
        );
        let more = ocr::reread(engine, &grab, strip, factor).unwrap_or_default();
        let merged = ocr::merge(first, more, strip);
        let found = ocr::nearest(&merged, job.at, job.scale).is_some();
        again = Some((found, since.elapsed().as_secs_f64() * 1000.0));
        words = Some(merged);
    }
    let seen = words
        .as_ref()
        .and_then(|words| ocr::seen(words, Some(&grab), job.at, job.scale));
    // Counts and yes/no only, never the text.
    crate::app::note_timing(|| {
        let near = words
            .as_ref()
            .and_then(|words| ocr::nearest(words, job.at, job.scale));
        format!(
            "read: at ({}, {}) scale {:.2}, {} words, near {}, picked {}, again {}, {:.0} ms",
            job.at.0,
            job.at.1,
            job.scale,
            words.as_ref().map_or(-1, |words| words.len() as i64),
            near.is_some(),
            seen.is_some(),
            again.map_or("no".to_string(), |(found, ms)| format!(
                "{} in {ms:.0} ms",
                if found { "found" } else { "nothing" }
            )),
            started.elapsed().as_secs_f64() * 1000.0
        )
    });
    drop(grab);
    seen.map_or(Reading::Nothing, Reading::Word)
}

// ---- The hooks ---------------------------------------------------------------------------

static LAST: [AtomicI32; 2] = [const { AtomicI32::new(0) }; 2];
static MOVE_PENDING: AtomicBool = AtomicBool::new(false);
static TARGET: AtomicIsize = AtomicIsize::new(0);
static LIVE: AtomicBool = AtomicBool::new(false);
static OVER_OURS: AtomicBool = AtomicBool::new(false);
static CARD_OPEN: AtomicBool = AtomicBool::new(false);
/// A press hover lookup took: its release goes too.
static SWALLOW_UP: AtomicBool = AtomicBool::new(false);
/// Keys hover lookup took (Esc, letters): their releases go too.
static SWALLOWED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// The shortcut's own key, and until when (ms, `now_ms`) its keys still down are left alone.
static HELD_KEY: AtomicU32 = AtomicU32::new(0);
static SETTLE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Milliseconds since hover lookup first asked (never 0 once a wait is set).
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Whether the shortcut's keys are all up (`up` is coming up with this event).
fn settled(up: Option<u32>) -> bool {
    if now_ms() >= SETTLE_UNTIL.load(Ordering::SeqCst) {
        return true;
    }
    let generic = |vk: u32| match vk {
        0xa0 | 0xa1 => VK_SHIFT.0 as u32,
        0xa2 | 0xa3 => VK_CONTROL.0 as u32,
        0xa4 | 0xa5 => VK_MENU.0 as u32,
        other => other,
    };
    let up = up.map(generic);
    let main = HELD_KEY.load(Ordering::SeqCst);
    let keys = [
        VK_CONTROL.0 as u32,
        VK_MENU.0 as u32,
        VK_SHIFT.0 as u32,
        VK_LWIN.0 as u32,
        VK_RWIN.0 as u32,
        main,
    ];
    let all_up = keys
        .iter()
        .filter(|&&vk| vk != 0 && Some(vk) != up)
        .all(|&vk| unsafe { GetAsyncKeyState(vk as i32) } >= 0);
    if all_up {
        SETTLE_UNTIL.store(0, Ordering::SeqCst);
    }
    all_up
}

struct Hooks {
    thread: u32,
}

impl Hooks {
    fn start(target: HWND) -> Option<Hooks> {
        TARGET.store(target.0 as isize, Ordering::SeqCst);
        LIVE.store(true, Ordering::SeqCst);
        OVER_OURS.store(false, Ordering::SeqCst);
        let (sent, thread) = channel();
        std::thread::spawn(move || unsafe {
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0).ok();
            let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), None, 0).ok();
            let wanted = sent.send(GetCurrentThreadId()).is_ok();
            let mut message = MSG::default();
            while wanted && GetMessageW(&mut message, None, 0, 0).as_bool() {
                DispatchMessageW(&message);
            }
            if let Some(hook) = keys {
                let _ = UnhookWindowsHookEx(hook);
            }
            if let Some(hook) = mouse {
                let _ = UnhookWindowsHookEx(hook);
            }
        });
        thread
            .recv_timeout(std::time::Duration::from_secs(1))
            .ok()
            .map(|thread| Hooks { thread })
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        LIVE.store(false, Ordering::SeqCst);
        SWALLOW_UP.store(false, Ordering::SeqCst);
        if let Ok(mut keys) = SWALLOWED.lock() {
            keys.clear();
        }
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn post(message: u32, wparam: usize, lparam: isize) {
    unsafe {
        let target = HWND(TARGET.load(Ordering::SeqCst) as *mut _);
        let _ = PostMessageW(Some(target), message, WPARAM(wparam), LPARAM(lparam));
    }
}

/// Over one of WordSide's own windows (the card, its menus, the settings page).
fn ours(point: POINT) -> bool {
    unsafe {
        let window = WindowFromPoint(point);
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        process == std::process::id()
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && LIVE.load(Ordering::SeqCst) {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let message = wparam.0 as u32;
            if message == WM_LBUTTONUP && SWALLOW_UP.swap(false, Ordering::SeqCst) {
                let packed = (info.pt.x as u32 as isize) | ((info.pt.y as isize) << 32);
                post(WM_H_RELEASE, 0, packed);
                return LRESULT(1);
            }
            let over = ours(info.pt);
            if OVER_OURS.swap(over, Ordering::SeqCst) != over {
                post(WM_H_OURS, over as usize, 0);
            }
            match message {
                WM_MOUSEMOVE => {
                    LAST[0].store(info.pt.x, Ordering::SeqCst);
                    LAST[1].store(info.pt.y, Ordering::SeqCst);
                    if !MOVE_PENDING.swap(true, Ordering::SeqCst) {
                        post(WM_H_MOVE, 0, 0);
                    }
                }
                // The program under the pointer never gets the press (nor its release).
                WM_LBUTTONDOWN if !over => {
                    SWALLOW_UP.store(true, Ordering::SeqCst);
                    let packed = (info.pt.x as u32 as isize) | ((info.pt.y as isize) << 32);
                    post(WM_H_PRESS, 0, packed);
                    return LRESULT(1);
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL if !over => {
                    let card = CARD_OPEN.load(Ordering::SeqCst);
                    post(WM_H_WHEEL, card as usize, 0);
                    // Outside an open card the turn only puts the card away, as the card's
                    // own guard does; otherwise the page scrolls.
                    if card {
                        return LRESULT(1);
                    }
                }
                _ => {}
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

unsafe extern "system" fn key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && LIVE.load(Ordering::SeqCst) {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let message = wparam.0 as u32;
            let key = info.vkCode;
            let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
            // Keys a program sent (the capture's Ctrl+C among them) are not the user's.
            if info.flags.0 & LLKHF_INJECTED.0 != 0 {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            // The shortcut's keys still down from the press: theirs, not hover lookup's.
            if SETTLE_UNTIL.load(Ordering::SeqCst) != 0 && !settled(None) {
                settled(up.then_some(key));
                return CallNextHookEx(None, code, wparam, lparam);
            }
            if up {
                let taken = SWALLOWED.lock().ok().is_some_and(|mut keys| {
                    let found = keys.iter().position(|&k| k == key);
                    found.map(|at| keys.remove(at)).is_some()
                });
                if taken {
                    return LRESULT(1);
                }
            } else if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN)
                && !own_input(info.flags.0, info.dwExtraInfo)
            {
                // The card has the keyboard (typing): it handles its own keys.
                let mut process = 0;
                GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process));
                if process != std::process::id() {
                    let held = |k: u16| GetAsyncKeyState(k as i32) < 0;
                    let chord =
                        held(VK_CONTROL.0) || held(VK_MENU.0) || held(VK_LWIN.0) || held(VK_RWIN.0);
                    let take = |kind: usize, value: isize| {
                        if let Ok(mut keys) = SWALLOWED.lock() {
                            keys.push(key);
                        }
                        post(WM_H_KEY, kind, value);
                        LRESULT(1)
                    };
                    if key == VK_ESCAPE.0 as u32 && !chord {
                        return take(1, 0);
                    }
                    if (0x41..=0x5a).contains(&key) && !chord {
                        let upper = held(VK_SHIFT.0);
                        let letter = if upper { key } else { key + 32 };
                        return take(2, letter as isize);
                    }
                    post(WM_H_KEY, 0, 0);
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}
