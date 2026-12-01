//! The dot (PRD 2.4 A1, the 2026-11-28 final design; its place by the 12-01 补稿定稿): with
//! automatic lookup off, a word that was read shows a small paper button under its end
//! instead of the card; hovering it for 0.22 s or pressing it opens the card. Where it goes
//! is pure logic, tested here.
use crate::{
    capture::{copy_policy::own_input, ScreenRect},
    panel::{Curve, Tween},
    settings::Appearance,
};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering},
    time::Instant,
};
use windows::{
    core::{w, Result},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Direct2D::{Common::*, *},
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::*,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::*,
        },
    },
};
use windows_numerics::{Matrix3x2, Vector2};

/// The dot's diameter in DIPs; it follows the monitor's scale, not the card's size.
pub const DIAMETER: f32 = 12.0;
/// Space between the word and the dot, and the least distance from the work area's edge.
const GAP: f32 = 3.0;
/// Where the dot goes from the release point when the word's place is unknown.
const OFFSET: f32 = 12.0;
/// The circle that hovers and presses, centred on the dot.
pub const HIT: f32 = 24.0;
/// The square read for the backdrop's brightness, centred on the dot.
const SAMPLE: f32 = 48.0;

fn px(dips: f32, scale: f32) -> i32 {
    (dips * scale).round() as i32
}

/// The dot's top-left corner in screen pixels.
///
/// With the word's rectangle (2026-12-01 补稿定稿): under the word's end by 3, right edges
/// level, whatever follows the word (after it, the dot sat on the rest of a path); when that
/// would come within 3 of the work area's bottom, above the word's end by 3 instead.
/// Without it: 12 right of and below where the mouse let go. Either way inside the work
/// area, at least 3 from its edges.
pub fn place(
    word: Option<ScreenRect>,
    release: (i32, i32),
    work: ScreenRect,
    scale: f32,
) -> (i32, i32) {
    let (size, gap) = (px(DIAMETER, scale), px(GAP, scale));
    let (left, top) = match word {
        Some(word) if word.bottom + gap + size + gap <= work.bottom => {
            (word.right - size, word.bottom + gap)
        }
        Some(word) => (word.right - size, word.top - gap - size),
        None => {
            let offset = px(OFFSET, scale);
            (release.0 + offset, release.1 + offset)
        }
    };
    // Pushed in from the far edge first, so a work area too small still keeps the near one.
    let inside = |at: i32, low: i32, high: i32| at.min(high - gap - size).max(low + gap);
    (
        inside(left, work.left, work.right),
        inside(top, work.top, work.bottom),
    )
}

/// Whether `point` is within the hit circle of the dot whose top-left is `at`.
pub fn hits(at: (i32, i32), point: (i32, i32), scale: f32) -> bool {
    let half = px(DIAMETER, scale) as f32 / 2.0;
    let dx = point.0 as f32 - (at.0 as f32 + half);
    let dy = point.1 as f32 - (at.1 as f32 + half);
    let radius = HIT / 2.0 * scale;
    dx * dx + dy * dy <= radius * radius
}

/// The screen square (left, top, right, bottom) read to tell how light it is behind the dot.
pub fn sample(at: (i32, i32), scale: f32) -> (i32, i32, i32, i32) {
    let half = px(DIAMETER, scale) / 2;
    let (x, y) = (at.0 + half, at.1 + half);
    let reach = px(SAMPLE / 2.0, scale);
    (x - reach, y - reach, x + reach, y + reach)
}

/// Dark or light: as chosen, or for Auto by what is behind (the system's when that can't
/// tell), the same rule as the card.
pub fn dark(choice: Appearance, behind: Option<bool>, system_dark: bool) -> bool {
    match choice {
        Appearance::Light => false,
        Appearance::Dark => true,
        Appearance::Auto => behind.unwrap_or(system_dark),
    }
}

// ---- The window -------------------------------------------------------------------------
//
// Two small layered windows take turns, so the old dot can fade while the new one appears.
// They let the mouse through (`WS_EX_TRANSPARENT`): what is under the shadow stays
// clickable. Hover and presses are judged by low-level hooks that exist only while a dot
// shows, on a thread of their own; while the pointer is inside the hit circle the window
// stops letting it through, only so the pointer can be a hand.

/// Posted to the app's window: the dot was hovered or pressed, open the card for its word.
pub const WM_DOT: u32 = WM_APP + 10;
/// From the hooks to the dot's window: the pointer came into (wParam 1) or left the circle.
const WM_DOT_HOVER: u32 = WM_APP + 11;
const WM_DOT_PRESS: u32 = WM_APP + 12;
/// A key, a wheel turn or a press elsewhere.
const WM_DOT_AWAY: u32 = WM_APP + 13;
const ANIM_TIMER: usize = 1;
const OPEN_TIMER: usize = 2;
/// Hovering this long opens the card.
const HOVER_OPENS_MS: u32 = 220;
const APPEAR_SECS: f32 = 0.2;
const APPEAR_FROM: f32 = 0.6;
const HOVER_SECS: f32 = 0.2;
const HOVER_SCALE: f32 = 1.25;
const LEAVE_SECS: f32 = 0.15;
/// The window's side in DIPs: the hovered dot (15) and its deepest shadow, which grows with
/// it (5 down, 15 blur): 7.5 + 5 + 15 = 27.5 each way from the centre.
const BOX: f32 = 56.0;
const INK: f32 = 4.0;

struct Look {
    fill: u32,
    edge: (u32, f32),
    ink: u32,
    /// (y offset, blur, alpha) in DIPs, black.
    shadows: &'static [(f32, f32, f32)],
}
const LIGHT: Look = Look {
    fill: 0xfbfbfa,
    edge: (0x000000, 0.07),
    ink: 0x1c1c1b,
    shadows: &[(1.0, 2.0, 0.06), (4.0, 10.0, 0.12)],
};
const DARK: Look = Look {
    fill: 0x232323,
    edge: (0xffffff, 0.06),
    ink: 0xededeb,
    shadows: &[(4.0, 12.0, 0.45)],
};

struct Slot {
    hwnd: HWND,
    dc: HDC,
    bitmap: Option<HBITMAP>,
    target: Option<ID2D1DCRenderTarget>,
    /// The window's side in pixels.
    side: i32,
    /// The window's top-left on the screen.
    origin: POINT,
    dark: bool,
    appear: Tween,
    hover: Tween,
    fade: Tween,
    leaving: bool,
    hovering: bool,
    visible: bool,
}

struct Dots {
    owner: HWND,
    factory: ID2D1Factory,
    slots: Vec<Slot>,
    active: Option<usize>,
    guard: Option<Guard>,
}

thread_local! { static DOTS: RefCell<Option<Dots>> = const { RefCell::new(None) }; }

/// Runs `run` on the dots unless they are already being worked on further up the stack.
fn with<T>(run: impl FnOnce(&mut Dots) -> T) -> Option<T> {
    DOTS.with(|cell| {
        cell.try_borrow_mut()
            .ok()
            .and_then(|mut dots| dots.as_mut().map(run))
    })
}

/// Makes the two windows, hidden; `owner` hears `WM_DOT`.
pub fn create(owner: HWND) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("WordSideDot"),
            ..Default::default()
        });
        let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let mut slots = Vec::new();
        for _ in 0..2 {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                w!("WordSideDot"),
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
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let tween = |v: f32, secs: f32| Tween::at(v, secs, Curve::EaseOut);
            slots.push(Slot {
                hwnd,
                dc,
                bitmap: None,
                target: None,
                side: 0,
                origin: POINT::default(),
                dark: false,
                appear: tween(0.0, APPEAR_SECS),
                hover: tween(1.0, HOVER_SECS),
                fade: tween(1.0, LEAVE_SECS),
                leaving: false,
                hovering: false,
                visible: false,
            });
        }
        DOTS.with(|cell| {
            *cell.borrow_mut() = Some(Dots {
                owner,
                factory,
                slots,
                active: None,
                guard: None,
            })
        });
    }
    Ok(())
}

pub fn destroy() {
    let taken = DOTS.with(|cell| cell.try_borrow_mut().ok().and_then(|mut d| d.take()));
    if let Some(dots) = taken {
        LIVE.store(false, Ordering::SeqCst);
        drop(dots.guard);
        for slot in dots.slots {
            unsafe {
                let _ = DestroyWindow(slot.hwnd);
                if let Some(bitmap) = slot.bitmap {
                    let _ = DeleteObject(bitmap.into());
                }
                let _ = DeleteDC(slot.dc);
            }
        }
    }
}

/// Shows the dot for a word just read: at the end of `word` when the source said where it
/// is, else beside `release`, where the mouse let go. A dot already showing fades out.
pub fn show(word: Option<ScreenRect>, release: (i32, i32), choice: Appearance) {
    let probe = word.map_or(
        POINT {
            x: release.0,
            y: release.1,
        },
        |word| POINT {
            x: word.right,
            y: word.bottom,
        },
    );
    let (work, scale) = unsafe {
        let monitor = MonitorFromPoint(probe, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut x, mut y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
        let w = info.rcWork;
        (
            ScreenRect {
                left: w.left,
                top: w.top,
                right: w.right,
                bottom: w.bottom,
            },
            x.max(96) as f32 / 96.0,
        )
    };
    let at = place(word, release, work, scale);
    let behind = (choice == Appearance::Auto)
        .then(|| {
            let region = sample(at, scale);
            unsafe { crate::app::grab(region, region.2 - region.0) }
        })
        .flatten()
        .and_then(|backdrop| crate::backdrop::dark(&backdrop.cells));
    let system_dark = crate::app::personalize(w!("AppsUseLightTheme")) == Some(0);
    let dark = dark(choice, behind, system_dark);
    with(|dots| {
        let now = Instant::now();
        let next = match dots.active {
            Some(old) => {
                dots.slots[old].leave(now);
                1 - old
            }
            None => 0,
        };
        dots.active = Some(next);
        let factory = dots.factory.clone();
        let slot = &mut dots.slots[next];
        slot.begin(at, scale, dark, now);
        slot.draw(&factory, now);
        unsafe {
            let _ = ShowWindow(slot.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                slot.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            SetTimer(Some(slot.hwnd), ANIM_TIMER, 16, None);
        }
        aim(slot.hwnd, at, scale);
        if dots.guard.is_none() {
            dots.guard = Guard::start();
        }
    });
}

/// Fades the dot out, if one shows. Its hooks go once it has faded.
pub fn hide() {
    LIVE.store(false, Ordering::SeqCst);
    with(|dots| {
        if let Some(old) = dots.active.take() {
            dots.slots[old].leave(Instant::now());
        }
    });
}

/// Tells the hooks which dot they judge.
fn aim(hwnd: HWND, at: (i32, i32), scale: f32) {
    TARGET.store(hwnd.0 as isize, Ordering::SeqCst);
    AT[0].store(at.0, Ordering::SeqCst);
    AT[1].store(at.1, Ordering::SeqCst);
    SCALE.store(scale.to_bits(), Ordering::SeqCst);
    HOVER.store(false, Ordering::SeqCst);
    LIVE.store(true, Ordering::SeqCst);
}

impl Slot {
    fn begin(&mut self, at: (i32, i32), scale: f32, dark: bool, now: Instant) {
        let side = px(BOX, scale);
        if side != self.side || self.bitmap.is_none() {
            unsafe {
                if let Some(old) = self.bitmap.take() {
                    let _ = DeleteObject(old.into());
                }
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: side,
                        biHeight: -side,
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
            }
            self.side = side;
            self.target = None;
        }
        let half = px(DIAMETER, scale) / 2;
        self.origin = POINT {
            x: at.0 + half - side / 2,
            y: at.1 + half - side / 2,
        };
        self.dark = dark;
        self.appear.jump(0.0);
        self.appear.go(1.0, now);
        self.hover.jump(1.0);
        self.fade.jump(1.0);
        self.leaving = false;
        self.visible = true;
        self.point(false);
    }

    fn leave(&mut self, now: Instant) {
        if !self.visible || self.leaving {
            return;
        }
        self.leaving = true;
        self.fade.go(0.0, now);
        self.point(false);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), OPEN_TIMER);
            SetTimer(Some(self.hwnd), ANIM_TIMER, 16, None);
        }
    }

    /// Whether the window takes the pointer (to show a hand) or lets it through.
    fn point(&mut self, hovering: bool) {
        self.hovering = hovering;
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let through = WS_EX_TRANSPARENT.0 as isize;
            let want = if hovering {
                style & !through
            } else {
                style | through
            };
            if want != style {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, want);
            }
        }
    }

    fn moving(&self, now: Instant) -> bool {
        self.appear.moving(now) || self.hover.moving(now) || self.fade.moving(now)
    }

    fn draw(&mut self, factory: &ID2D1Factory, now: Instant) {
        if self.bitmap.is_none() {
            return;
        }
        let appear = self.appear.value(now);
        let grow = (APPEAR_FROM + (1.0 - APPEAR_FROM) * appear) * self.hover.value(now);
        let alpha = (appear * self.fade.value(now)).clamp(0.0, 1.0);
        let drawn = unsafe { self.paint(factory, grow) };
        if drawn.is_err() {
            self.target = None;
            return;
        }
        let size = SIZE {
            cx: self.side,
            cy: self.side,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&self.origin),
                Some(&size),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    unsafe fn paint(&mut self, factory: &ID2D1Factory, grow: f32) -> Result<()> {
        unsafe {
            if self.target.is_none() {
                self.target = Some(factory.CreateDCRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        ..Default::default()
                    },
                )?);
            }
            let Some(target) = self.target.as_ref() else {
                return Ok(());
            };
            let area = RECT {
                left: 0,
                top: 0,
                right: self.side,
                bottom: self.side,
            };
            target.BindDC(self.dc, &area)?;
            target.BeginDraw();
            target.Clear(Some(&colour(0, 0.0)));
            // Drawn in DIPs about the window's centre.
            let s = self.side as f32 / BOX;
            target.SetTransform(&Matrix3x2::scale(s, s));
            let c = BOX / 2.0;
            let r = DIAMETER / 2.0 * grow;
            let look = if self.dark { &DARK } else { &LIGHT };
            for &(down, blur, alpha) in look.shadows {
                let (down, blur) = (down * grow, blur * grow);
                let reach = r + blur;
                let stops = [
                    stop(0.0, alpha),
                    stop(((r - blur / 2.0) / reach).max(0.0), alpha),
                    stop(r / reach, alpha * 0.5),
                    stop((r + blur / 2.0) / reach, alpha * 0.12),
                    stop(1.0, 0.0),
                ];
                let collection = target.CreateGradientStopCollection(
                    &stops,
                    D2D1_GAMMA_2_2,
                    D2D1_EXTEND_MODE_CLAMP,
                )?;
                let centre = Vector2 { X: c, Y: c + down };
                let brush = target.CreateRadialGradientBrush(
                    &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: centre,
                        gradientOriginOffset: Vector2::default(),
                        radiusX: reach,
                        radiusY: reach,
                    },
                    None,
                    &collection,
                )?;
                target.FillEllipse(&round(centre, reach), &brush);
            }
            let centre = Vector2 { X: c, Y: c };
            let brush = target.CreateSolidColorBrush(&colour(look.fill, 1.0), None)?;
            target.FillEllipse(&round(centre, r), &brush);
            brush.SetColor(&colour(look.edge.0, look.edge.1));
            target.DrawEllipse(&round(centre, r + 0.5), &brush, 1.0, None);
            brush.SetColor(&colour(look.ink, 1.0));
            target.FillEllipse(&round(centre, INK / 2.0 * grow), &brush);
            target.EndDraw(None, None)?;
            let _ = GdiFlush();
            Ok(())
        }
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

fn stop(position: f32, alpha: f32) -> D2D1_GRADIENT_STOP {
    D2D1_GRADIENT_STOP {
        position,
        color: colour(0, alpha),
    }
}

fn round(centre: Vector2, radius: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE {
        point: centre,
        radiusX: radius,
        radiusY: radius,
    }
}

/// The card opens for the dot's word; the dot goes.
fn open() {
    let owner = with(|dots| dots.owner);
    hide();
    if let Some(owner) = owner {
        unsafe {
            let _ = PostMessageW(Some(owner), WM_DOT, WPARAM(0), LPARAM(0));
        }
    }
}

/// One animation frame for the window `hwnd`; stops its timer once nothing moves.
fn tick(hwnd: HWND) {
    with(|dots| {
        let now = Instant::now();
        let factory = dots.factory.clone();
        let Some(index) = dots.slots.iter().position(|slot| slot.hwnd == hwnd) else {
            return;
        };
        let slot = &mut dots.slots[index];
        if slot.visible {
            slot.draw(&factory, now);
        }
        let moving = slot.visible && slot.moving(now);
        if slot.visible && slot.leaving && !moving {
            slot.visible = false;
            slot.leaving = false;
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        if !moving {
            unsafe {
                let _ = KillTimer(Some(hwnd), ANIM_TIMER);
            }
        }
        settle(dots);
    });
}

/// Takes the hooks down once no dot shows. A press on the dot swallows its release too, so
/// they stay until it comes (the hook says so with `WM_DOT_AWAY`).
fn settle(dots: &mut Dots) {
    if dots.active.is_none()
        && !dots.slots.iter().any(|slot| slot.visible)
        && !SWALLOW_UP.load(Ordering::SeqCst)
    {
        dots.guard = None;
    }
}

fn hover(hwnd: HWND, on: bool) {
    with(|dots| {
        let Some(index) = dots.active.filter(|&i| dots.slots[i].hwnd == hwnd) else {
            return;
        };
        let slot = &mut dots.slots[index];
        if slot.leaving {
            return;
        }
        slot.hover
            .go(if on { HOVER_SCALE } else { 1.0 }, Instant::now());
        slot.point(on);
        unsafe {
            if on {
                SetTimer(Some(hwnd), OPEN_TIMER, HOVER_OPENS_MS, None);
            } else {
                let _ = KillTimer(Some(hwnd), OPEN_TIMER);
            }
            SetTimer(Some(hwnd), ANIM_TIMER, 16, None);
        }
    });
}

fn hovering(hwnd: HWND) -> bool {
    with(|dots| {
        dots.active
            .is_some_and(|i| dots.slots[i].hwnd == hwnd && dots.slots[i].hovering)
    })
    .unwrap_or(false)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_SETCURSOR => {
                if let Ok(hand) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(Some(hand));
                }
                LRESULT(1)
            }
            // Pressed while the hooks are missing: the window itself still opens the card, but
            // only inside the circle, not on the shadow.
            WM_LBUTTONDOWN => {
                let mut point = POINT::default();
                let _ = GetCursorPos(&mut point);
                let at = (AT[0].load(Ordering::SeqCst), AT[1].load(Ordering::SeqCst));
                let scale = f32::from_bits(SCALE.load(Ordering::SeqCst));
                if hits(at, (point.x, point.y), scale) {
                    open();
                } else {
                    hide();
                }
                LRESULT(0)
            }
            WM_TIMER => {
                match wparam.0 {
                    ANIM_TIMER => tick(hwnd),
                    OPEN_TIMER => {
                        let _ = KillTimer(Some(hwnd), OPEN_TIMER);
                        if hovering(hwnd) {
                            open();
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DOT_HOVER => {
                hover(hwnd, wparam.0 != 0);
                LRESULT(0)
            }
            WM_DOT_PRESS => {
                open();
                LRESULT(0)
            }
            WM_DOT_AWAY => {
                hide();
                with(settle);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---- The hooks --------------------------------------------------------------------------

/// Which guard is current; a hook acts only for its own.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The dot window the hooks talk to.
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// A dot shows and nothing has put it away yet.
static LIVE: AtomicBool = AtomicBool::new(false);
static AT: [AtomicI32; 2] = [const { AtomicI32::new(0) }; 2];
static SCALE: AtomicU32 = AtomicU32::new(0x3f80_0000);
static HOVER: AtomicBool = AtomicBool::new(false);
/// A press on the dot was swallowed; its release goes too, so the source sees neither.
static SWALLOW_UP: AtomicBool = AtomicBool::new(false);
thread_local! {
    static MINE: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

/// The hooks of a showing dot; dropping it takes them down.
struct Guard {
    thread: u32,
    generation: u64,
}

/// A guard going away stops its hooks, unless a newer one has taken over already.
fn retire(generation: u64) {
    let _ = GENERATION.compare_exchange(
        generation,
        generation + 1,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

impl Guard {
    fn start() -> Option<Guard> {
        let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        let (sent, thread) = std::sync::mpsc::channel();
        std::thread::spawn(move || run(generation, sent));
        match thread.recv_timeout(std::time::Duration::from_secs(1)) {
            Ok(thread) => Some(Guard { thread, generation }),
            Err(_) => {
                retire(generation);
                None
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        retire(self.generation);
        SWALLOW_UP.store(false, Ordering::SeqCst);
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn run(generation: u64, sent: std::sync::mpsc::Sender<u32>) {
    MINE.with(|mine| mine.set(generation));
    unsafe {
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0).ok();
        let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), None, 0).ok();
        // Nobody waiting any more (it took too long), or retired meanwhile: quit at once.
        let wanted = sent.send(GetCurrentThreadId()).is_ok()
            && GENERATION.load(Ordering::SeqCst) == generation;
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
    }
}

fn current() -> bool {
    MINE.with(|mine| mine.get()) == GENERATION.load(Ordering::SeqCst)
}

fn tell(message: u32, wparam: usize) {
    unsafe {
        let target = HWND(TARGET.load(Ordering::SeqCst) as *mut _);
        let _ = PostMessageW(Some(target), message, WPARAM(wparam), LPARAM(0));
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && current() {
            let message = wparam.0 as u32;
            if message == WM_LBUTTONUP && SWALLOW_UP.swap(false, Ordering::SeqCst) {
                tell(WM_DOT_AWAY, 0);
                return LRESULT(1);
            }
            if LIVE.load(Ordering::SeqCst) {
                let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                let at = (AT[0].load(Ordering::SeqCst), AT[1].load(Ordering::SeqCst));
                let scale = f32::from_bits(SCALE.load(Ordering::SeqCst));
                let over = hits(at, (info.pt.x, info.pt.y), scale);
                match message {
                    WM_MOUSEMOVE => {
                        if HOVER.swap(over, Ordering::SeqCst) != over {
                            tell(WM_DOT_HOVER, over as usize);
                        }
                    }
                    // The source keeps its focus and its selection: it never sees the press.
                    WM_LBUTTONDOWN if over => {
                        LIVE.store(false, Ordering::SeqCst);
                        SWALLOW_UP.store(true, Ordering::SeqCst);
                        tell(WM_DOT_PRESS, 0);
                        return LRESULT(1);
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                    | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                        LIVE.store(false, Ordering::SeqCst);
                        tell(WM_DOT_AWAY, 0);
                    }
                    _ => {}
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

unsafe extern "system" fn key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0
            && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN)
            && current()
            && LIVE.load(Ordering::SeqCst)
        {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            // WordSide's own Ctrl+C from the copy check is not the reader pressing a key.
            if !own_input(info.flags.0, info.dwExtraInfo) {
                LIVE.store(false, Ordering::SeqCst);
                tell(WM_DOT_AWAY, 0);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }
    const WORK: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    // Catches: the dot still after the word (the 11-28 rule: on what follows a word in a
    // path), its left rather than its right edge level with the word's, or the gap left out.
    #[test]
    fn the_dot_sits_under_the_word_end_right_edges_level() {
        // 160 − 12; 220 + 3 (12-01 补稿定稿).
        assert_eq!(
            place(Some(r(100, 200, 160, 220)), (0, 0), WORK, 1.0),
            (148, 223)
        );
    }

    // Catches: the old “after the word when there is room” branch left in: near the right
    // edge the two words below went to different sides.
    #[test]
    fn near_the_right_edge_it_is_under_the_word_all_the_same() {
        // Once there was just room on the right (1905, 208); now under it: 1902 − 12.
        assert_eq!(
            place(Some(r(1800, 200, 1902, 220)), (0, 0), WORK, 1.0),
            (1890, 223)
        );
        assert_eq!(
            place(Some(r(1800, 200, 1903, 220)), (0, 0), WORK, 1.0),
            (1891, 223)
        );
    }

    // Catches: the release point used without the offset, or the offset only one way.
    #[test]
    fn without_the_word_it_goes_below_right_of_the_release() {
        assert_eq!(place(None, (500, 300), WORK, 1.0), (512, 312));
    }

    // Catches: a dot past the work area's edge (behind the taskbar, off the screen), or
    // clamped flush with the edge instead of 3 in.
    #[test]
    fn it_stays_inside_the_work_area() {
        // 1927 → 1920 − 3 − 12; 1047 → 1040 − 3 − 12.
        assert_eq!(place(None, (1915, 1035), WORK, 1.0), (1905, 1025));
    }

    // Catches: a word on the work area's last line whose dot is pushed up onto the word
    // (1898, 1025 before) rather than put above it; the test for room off by the gap.
    #[test]
    fn on_the_bottom_line_it_goes_above_the_word_end() {
        // 1038 + 3 + 12 + 3 > 1040: 1020 − 3 − 12.
        assert_eq!(
            place(Some(r(1850, 1020, 1910, 1038)), (0, 0), WORK, 1.0),
            (1898, 1005)
        );
        // 1025 + 3 + 12 + 3 = 1043 > 1040: 1010 − 15.
        assert_eq!(
            place(Some(r(100, 1010, 160, 1025)), (0, 0), WORK, 1.0),
            (148, 995)
        );
    }

    // Catches: a word narrower than the dot at the left edge leaving it past the edge.
    #[test]
    fn a_narrow_word_at_the_left_edge_keeps_it_in() {
        // 8 − 12 = −4, pushed to 3.
        assert_eq!(place(Some(r(0, 200, 8, 220)), (0, 0), WORK, 1.0), (3, 223));
    }

    // Catches: the case reported on 12-01 (developer in a path in Claude's code block, 200 %):
    // a 24 dot with a gap of 6, under the word's end, not on the `\Projects` after it.
    #[test]
    fn developer_in_a_path_at_200_percent() {
        let screen = r(0, 0, 3840, 2080);
        assert_eq!(
            place(Some(r(400, 300, 530, 332)), (0, 0), screen, 2.0),
            (506, 338)
        );
    }

    // Catches: clamping that assumes the screen starts at 0, which breaks on a monitor left
    // of or above the main one.
    #[test]
    fn negative_coordinates_on_a_second_monitor() {
        let left = r(-1920, -200, 0, 880);
        assert_eq!(
            place(Some(r(-300, 100, -250, 120)), (0, 0), left, 1.0),
            (-262, 123)
        );
        // −1913 is fine; −198 is within 3 of −200, so −197.
        assert_eq!(place(None, (-1925, -210), left, 1.0), (-1913, -197));
    }

    // Catches: sizes left in DIPs on a scaled monitor.
    #[test]
    fn sizes_follow_the_monitor_scale() {
        // At 150 %: 18 across, a gap of 5 (4.5 rounded), 18 from the release. 160 − 18, 235.
        assert_eq!(
            place(Some(r(100, 200, 160, 230)), (0, 0), WORK, 1.5),
            (142, 235)
        );
        let wide = r(0, 0, 2560, 1400);
        // Under the word at the right edge too: 2540 − 18, 230 + 5.
        assert_eq!(
            place(Some(r(2400, 200, 2540, 230)), (0, 0), wide, 1.5),
            (2522, 235)
        );
        assert_eq!(place(None, (500, 300), WORK, 1.5), (518, 318));
    }

    // Catches: a square hit area, or one the size of the visible dot (12) rather than 24.
    #[test]
    fn the_hit_area_is_a_circle_of_24() {
        // The dot at (163, 204) has its centre at (169, 210).
        assert!(hits((163, 204), (169, 210), 1.0));
        assert!(hits((163, 204), (181, 210), 1.0));
        assert!(!hits((163, 204), (182, 210), 1.0));
        // Diagonally: 8, 8 is 11.3 away; 9, 9 is 12.7.
        assert!(hits((163, 204), (177, 218), 1.0));
        assert!(!hits((163, 204), (178, 219), 1.0));
        // At 200 % the radius is 24 and the centre (12, 12) from the corner.
        assert!(hits((0, 0), (36, 12), 2.0));
        assert!(!hits((0, 0), (37, 12), 2.0));
    }

    // Catches: the backdrop read off-centre or at the wrong size.
    #[test]
    fn the_backdrop_is_read_48_around_the_dot() {
        assert_eq!(sample((163, 204), 1.0), (145, 186, 193, 234));
        assert_eq!(sample((0, 0), 2.0), (-36, -36, 60, 60));
    }

    // Catches: Light or Dark not fixed, or Auto ignoring what is behind.
    #[test]
    fn shade_follows_the_choice_then_the_backdrop_then_the_system() {
        assert!(!dark(Appearance::Light, Some(true), true));
        assert!(dark(Appearance::Dark, Some(false), false));
        assert!(dark(Appearance::Auto, Some(true), false));
        assert!(!dark(Appearance::Auto, Some(false), true));
        assert!(dark(Appearance::Auto, None, true));
        assert!(!dark(Appearance::Auto, None, false));
    }
}
