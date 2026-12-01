//! The settings page as its own small window (PRD 6.1 `panel.rs`, the 2026-11-27 final
//! design): 280 × 184 in the tray's corner, four controls, no title. It opens from the tray
//! or the blocked-shortcut notification, takes the keyboard, and hides on Esc or when it
//! loses focus. Its rules are in `settings_page`; this file only draws and listens.
//!
//! The page keeps its own state, apart from the card's: window calls made here can send
//! messages straight back (activation, focus), so nothing here runs while the card's
//! app is borrowed, and changes the app must make go to `app::panel_change` after this
//! window's state is let go.
use crate::{
    settings::Appearance,
    settings_page::{
        self, corner, fits, taskbar_edge, Control, Edge, Page, PageChange, PageKey, Reason,
        TrayClick, TrayToggle,
    },
};
use std::{cell::RefCell, time::Instant};
use windows::{
    core::{w, Result},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Dwm::{
                DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
                DWMWCP_ROUND,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromPoint,
                MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            Input::{
                Ime::{ImmAssociateContext, HIMC},
                KeyboardAndMouse::*,
            },
            Shell::{
                SHAppBarMessage, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETTASKBARPOS,
                APPBARDATA,
            },
            WindowsAndMessaging::*,
        },
    },
};
use windows_numerics::Vector2;

/// The page in DIPs (SetValues: 10 + three rows of 40 + 6 + a 38 bottom row + 10).
const WIDTH: f32 = 280.0;
const HEIGHT: f32 = 184.0;
const PAD: f32 = 10.0;
const ROW_H: f32 = 40.0;
const ROW_R: f32 = 8.0;
/// Text inside a row starts and the values end 12 in.
const INSET: f32 = 12.0;
const VALUE_RIGHT: f32 = WIDTH - PAD - INSET;
const BOTTOM_TOP: f32 = PAD + 3.0 * ROW_H + 6.0;
const BOTTOM_H: f32 = 38.0;
/// The three dots: 28 wide each, 4 apart, ending 6 in from the row's right.
const DOT_HIT: f32 = 14.0;
const DOT_R: f32 = 9.0;
const RING_R: f32 = 12.0;
const DOTS_RIGHT: f32 = WIDTH - PAD - 6.0;
const DOTS_W: f32 = 92.0;
const ANIM_TIMER: usize = 1;
const FRAME_MS: u32 = 16;
/// Recording's cursor blinks every 1.06 s, like the card's.
const BLINK_MS: u128 = 1060;

/// What the app knows that the page shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub enabled: bool,
    pub hotkey: String,
    /// The saved shortcut couldn't be registered at start.
    pub blocked: bool,
    pub appearance: Appearance,
    /// Dark or light when chosen (or forced with `--dark`, `--light`); None follows what is
    /// behind the page.
    pub shade: Option<bool>,
}

#[derive(Clone, Copy)]
pub(crate) enum Curve {
    /// CSS ease-out: cubic-bezier(0, 0, .58, 1).
    EaseOut,
    /// The switch: cubic-bezier(.25, .8, .25, 1).
    Swift,
}

/// y of a CSS cubic-bezier at progress `x`, found by halving.
fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let at = |a: f32, b: f32, t: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let (mut low, mut high) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (low + high) / 2.0;
        if at(x1, x2, mid) < x {
            low = mid;
        } else {
            high = mid;
        }
    }
    at(y1, y2, (low + high) / 2.0)
}

impl Curve {
    fn ease(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Curve::EaseOut => bezier(0.0, 0.0, 0.58, 1.0, t),
            Curve::Swift => bezier(0.25, 0.8, 0.25, 1.0, t),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    secs: f32,
    curve: Curve,
}

impl Tween {
    pub(crate) fn at(value: f32, secs: f32, curve: Curve) -> Self {
        Self {
            from: value,
            to: value,
            start: Instant::now(),
            secs,
            curve,
        }
    }

    fn progress(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.start).as_secs_f32() / self.secs
    }

    pub(crate) fn value(&self, now: Instant) -> f32 {
        self.from + (self.to - self.from) * self.curve.ease(self.progress(now))
    }

    pub(crate) fn go(&mut self, to: f32, now: Instant) {
        if to != self.to {
            self.from = self.value(now);
            self.to = to;
            self.start = now;
        }
    }

    pub(crate) fn jump(&mut self, to: f32) {
        self.from = to;
        self.to = to;
    }

    pub(crate) fn moving(&self, now: Instant) -> bool {
        self.from != self.to && self.progress(now) < 1.0
    }
}

const fn rgb(value: u32) -> [f32; 3] {
    [
        ((value >> 16) & 0xff) as f32 / 255.0,
        ((value >> 8) & 0xff) as f32 / 255.0,
        (value & 0xff) as f32 / 255.0,
    ]
}

#[derive(Clone, Copy)]
struct Palette {
    bg: [f32; 3],
    ink: [f32; 3],
    faint: [f32; 3],
    hover: [f32; 3],
    rec: [f32; 3],
}

/// SetValues: 页底、主文字、弱字、悬停底、录制中整行的底.
const LIGHT: Palette = Palette {
    bg: rgb(0xfbfbfa),
    ink: rgb(0x1c1c1b),
    faint: rgb(0x6b6b67),
    hover: rgb(0xf1f1ef),
    rec: rgb(0xebebe9),
};
const DARK: Palette = Palette {
    bg: rgb(0x232323),
    ink: rgb(0xededeb),
    faint: rgb(0xa2a29e),
    hover: rgb(0x2d2d2d),
    rec: rgb(0x3d3d3c),
};
const DOT_LIGHT: [f32; 3] = rgb(0xfbfbfa);
const DOT_DARK: [f32; 3] = rgb(0x232323);

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

fn palette(dark: f32) -> Palette {
    Palette {
        bg: mix(LIGHT.bg, DARK.bg, dark),
        ink: mix(LIGHT.ink, DARK.ink, dark),
        faint: mix(LIGHT.faint, DARK.faint, dark),
        hover: mix(LIGHT.hover, DARK.hover, dark),
        rec: mix(LIGHT.rec, DARK.rec, dark),
    }
}

fn color(c: [f32; 3], a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c[0],
        g: c[1],
        b: c[2],
        a,
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn rounded(r: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    let radius = radius
        .min((r.right - r.left) / 2.0)
        .min((r.bottom - r.top) / 2.0)
        .max(0.0);
    D2D1_ROUNDED_RECT {
        rect: r,
        radiusX: radius,
        radiusY: radius,
    }
}

fn row_rect(row: usize) -> D2D_RECT_F {
    rect(PAD, PAD + ROW_H * row as f32, WIDTH - 2.0 * PAD, ROW_H)
}

fn row_middle(row: usize) -> f32 {
    PAD + ROW_H * (row as f32 + 0.5)
}

fn dot_centre(i: usize) -> (f32, f32) {
    (
        DOTS_RIGHT - DOTS_W + DOT_HIT + 32.0 * i as f32,
        row_middle(2),
    )
}

fn dots_rect() -> D2D_RECT_F {
    rect(
        DOTS_RIGHT - DOTS_W,
        row_middle(2) - DOT_HIT,
        DOTS_W,
        2.0 * DOT_HIT,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Row(usize),
    Dot(usize),
    Licenses,
}

impl Hit {
    fn slot(self) -> usize {
        match self {
            Hit::Row(i) => i,
            Hit::Licenses => 2,
            Hit::Dot(i) => 3 + i,
        }
    }
}

/// Drawing resources: made when the page opens, let go when it hides.
struct Res {
    target: ID2D1HwndRenderTarget,
    brush: ID2D1SolidColorBrush,
    label: IDWriteTextFormat,
    word: IDWriteTextFormat,
    combo: IDWriteTextFormat,
    small: IDWriteTextFormat,
    version: IDWriteTextFormat,
}

struct Panel {
    hwnd: HWND,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    res: Option<Res>,
    page: Page,
    snap: Snapshot,
    open: bool,
    /// Pixels per DIP on the screen the page opened on.
    scale: f32,
    /// What was behind the page when it opened, for 自动.
    behind_dark: Option<bool>,
    tray: TrayToggle,
    hover: Option<Hit>,
    press: Option<Hit>,
    tracking: bool,
    /// 0 light, 1 dark.
    shade: Tween,
    switch: Tween,
    hovers: [Tween; 6],
    rec: Tween,
    rings: [Tween; 3],
    rec_since: Instant,
    licenses: D2D_RECT_F,
    born: Instant,
    border: Option<bool>,
}

thread_local! { static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) }; }

/// Runs `run` on the page unless it is already being worked on further up the stack.
fn with<T>(run: impl FnOnce(&mut Panel) -> T) -> Option<T> {
    PANEL.with(|cell| {
        let mut panel = cell.try_borrow_mut().ok()?;
        panel.as_mut().map(run)
    })
}

fn system_dark() -> bool {
    crate::app::personalize(w!("AppsUseLightTheme")) == Some(0)
}

fn index_of(appearance: Appearance) -> usize {
    Appearance::ALL
        .iter()
        .position(|&a| a == appearance)
        .unwrap_or(2)
}

impl Panel {
    fn dark(&self) -> bool {
        self.snap
            .shade
            .unwrap_or_else(|| self.behind_dark.unwrap_or_else(system_dark))
    }

    fn now_ms(&self) -> u64 {
        self.born.elapsed().as_millis() as u64
    }

    /// Moves every animation toward what the page now shows; `jump` skips the motion
    /// (opening has none).
    fn settle(&mut self, jump: bool) {
        let now = Instant::now();
        let dark = if self.dark() { 1.0 } else { 0.0 };
        let on = if self.snap.enabled { 1.0 } else { 0.0 };
        let rec = if self.page.recording() { 1.0 } else { 0.0 };
        let chosen = index_of(self.snap.appearance);
        let hovered = self.hover.map(Hit::slot);
        let set = |tween: &mut Tween, to: f32| {
            if jump {
                tween.jump(to)
            } else {
                tween.go(to, now)
            }
        };
        set(&mut self.shade, dark);
        set(&mut self.switch, on);
        set(&mut self.rec, rec);
        for (i, ring) in self.rings.iter_mut().enumerate() {
            set(ring, if i == chosen { 1.0 } else { 0.0 });
        }
        for (i, hover) in self.hovers.iter_mut().enumerate() {
            set(hover, if hovered == Some(i) { 1.0 } else { 0.0 });
        }
        if self.border != Some(dark > 0.5) {
            self.border = Some(dark > 0.5);
            // 1 px of rgba(0,0,0,.07) over the light page, rgba(255,255,255,.06) over the dark.
            let edge: u32 = if dark > 0.5 { 0x303030 } else { 0xe8e9e9 };
            unsafe {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_BORDER_COLOR,
                    &COLORREF(edge) as *const _ as _,
                    size_of::<COLORREF>() as u32,
                );
            }
        }
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn animating(&self, now: Instant) -> bool {
        self.shade.moving(now)
            || self.switch.moving(now)
            || self.rec.moving(now)
            || self.rings.iter().any(|t| t.moving(now))
            || self.hovers.iter().any(|t| t.moving(now))
    }

    /// The next frame: every 16 ms while something moves, at the cursor's next blink while
    /// recording, otherwise none.
    fn schedule(&self) {
        let now = Instant::now();
        let wait = if !self.open {
            None
        } else if self.animating(now) {
            Some(FRAME_MS)
        } else if self.page.recording() {
            let phase = now.duration_since(self.rec_since).as_millis() % (BLINK_MS / 2);
            Some((BLINK_MS / 2 - phase) as u32 + 1)
        } else {
            None
        };
        unsafe {
            match wait {
                Some(ms) => {
                    SetTimer(Some(self.hwnd), ANIM_TIMER, ms, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), ANIM_TIMER);
                }
            }
        }
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        for i in 0..3 {
            let (cx, cy) = dot_centre(i);
            if (x - cx).powi(2) + (y - cy).powi(2) <= DOT_HIT * DOT_HIT {
                return Some(Hit::Dot(i));
            }
        }
        let inside = |r: D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if inside(row_rect(0)) {
            Some(Hit::Row(0))
        } else if inside(row_rect(1)) {
            Some(Hit::Row(1))
        } else if inside(self.licenses) {
            Some(Hit::Licenses)
        } else {
            None
        }
    }

    fn change_for(&mut self, hit: Hit) -> PageChange {
        let (hotkey, blocked) = (self.snap.hotkey.clone(), self.snap.blocked);
        match hit {
            Hit::Row(0) => self.page.click(Control::Auto, &hotkey, blocked),
            Hit::Row(_) => {
                let change = self.page.click(Control::Hotkey, &hotkey, blocked);
                self.rec_since = Instant::now();
                change
            }
            Hit::Dot(i) => self.page.pick(Appearance::ALL[i]),
            Hit::Licenses => self.page.click(Control::Licenses, &hotkey, blocked),
        }
    }

    fn ensure(&mut self) -> Result<()> {
        if self.res.is_some() {
            return Ok(());
        }
        let mut client = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut client)?;
        }
        let dpi = self.scale * 96.0;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: dpi,
            dpiY: dpi,
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd: self.hwnd,
            pixelSize: D2D_SIZE_U {
                width: client.right.max(1) as u32,
                height: client.bottom.max(1) as u32,
            },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let format = |family, size| unsafe {
            self.dwrite.CreateTextFormat(
                family,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-cn"),
            )
        };
        unsafe {
            let target = self.d2d.CreateHwndRenderTarget(&props, &hwnd_props)?;
            let brush = target.CreateSolidColorBrush(&color([0.0; 3], 1.0), None)?;
            self.res = Some(Res {
                target,
                brush,
                label: format(w!("Microsoft YaHei UI"), 15.0)?,
                word: format(w!("Georgia"), 15.0)?,
                combo: format(w!("Segoe UI"), 15.0)?,
                small: format(w!("Microsoft YaHei UI"), 13.0)?,
                version: format(w!("Segoe UI"), 13.0)?,
            });
        }
        Ok(())
    }

    fn paint(&mut self) -> Result<()> {
        if !self.open {
            return Ok(());
        }
        self.ensure()?;
        let now = Instant::now();
        let res = self.res.as_ref().unwrap();
        let t = &res.target;
        let brush = &res.brush;
        let pal = palette(self.shade.value(now));
        let layout =
            |text: &str, format: &IDWriteTextFormat| -> Result<(IDWriteTextLayout, f32, f32)> {
                let wide: Vec<u16> = text.encode_utf16().collect();
                unsafe {
                    let layout = self.dwrite.CreateTextLayout(&wide, format, 1000.0, 100.0)?;
                    let mut m = DWRITE_TEXT_METRICS::default();
                    layout.GetMetrics(&mut m)?;
                    Ok((layout, m.widthIncludingTrailingWhitespace, m.height))
                }
            };
        let fill = |r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F| unsafe {
            brush.SetColor(&c);
            t.FillRoundedRectangle(&rounded(r, radius), brush);
        };
        let text_at = |l: &IDWriteTextLayout, x: f32, y: f32, c: D2D1_COLOR_F| unsafe {
            brush.SetColor(&c);
            t.DrawTextLayout(
                Vector2 { X: x, Y: y },
                l,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        };
        let ellipse = |cx: f32, cy: f32, r: f32| D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: r,
            radiusY: r,
        };
        unsafe {
            t.BeginDraw();
            t.Clear(Some(&color(pal.bg, 1.0)));

            // Rows: hover, and the shortcut row's recording ground (hover doesn't change it).
            let rec = self.rec.value(now);
            for (row, hover) in self.hovers[..2].iter().enumerate() {
                let hover = hover.value(now);
                let rec = if row == 1 { rec } else { 0.0 };
                if rec > 0.0 {
                    fill(row_rect(row), ROW_R, color(pal.rec, rec));
                }
                if hover * (1.0 - rec) > 0.0 {
                    fill(row_rect(row), ROW_R, color(pal.hover, hover * (1.0 - rec)));
                }
            }

            // Labels.
            for (row, name) in ["自动划词", "快捷键", "外观"].iter().enumerate() {
                let (l, _, h) = layout(name, &res.label)?;
                text_at(
                    &l,
                    PAD + INSET,
                    row_middle(row) - h / 2.0,
                    color(pal.ink, 1.0),
                );
            }

            // 自动划词: “word”, selected while on. The selection sweeps in from the left and
            // back out to the left.
            let (word, ww, wh) = layout("word", &res.word)?;
            let pill = rect(
                VALUE_RIGHT - ww - 10.0,
                row_middle(0) - 11.0,
                ww + 10.0,
                22.0,
            );
            let swept = (pill.right - pill.left) * self.switch.value(now).clamp(0.0, 1.0);
            let wy = row_middle(0) - wh / 2.0;
            text_at(&word, pill.left + 5.0, wy, color(pal.faint, 1.0));
            if swept > 0.0 {
                let selection = rect(pill.left, pill.top, swept, 22.0);
                fill(selection, 4.0, color(pal.ink, 1.0));
                t.PushAxisAlignedClip(&selection, D2D1_ANTIALIAS_MODE_ALIASED);
                text_at(&word, pill.left + 5.0, wy, color(pal.bg, 1.0));
                t.PopAxisAlignedClip();
            }

            // 快捷键: [combination][6][reason][4][cursor], right-aligned, at most 179 wide.
            let shown = self.page.shown(&self.snap.hotkey);
            let middle = row_middle(1);
            let mut right = VALUE_RIGHT;
            if shown.cursor {
                let blink = now.duration_since(self.rec_since).as_millis() % BLINK_MS;
                if blink < BLINK_MS / 2 {
                    fill(
                        rect(right - 1.5, middle - 8.5, 1.5, 17.0),
                        0.0,
                        color(pal.ink, 1.0),
                    );
                }
                right -= 1.5 + 4.0;
            }
            let mut reason_w = 0.0;
            if let Some(reason) = shown.reason {
                let (l, w, h) = layout(reason.text(), &res.small)?;
                text_at(&l, right - w, middle - h / 2.0, color(pal.faint, 1.0));
                reason_w = w;
                right -= w + settings_page::REASON_GAP;
            }
            if !shown.combo.is_empty() {
                let plain_faint = shown.faint && !shown.struck;
                let format = if plain_faint { &res.label } else { &res.combo };
                let (l, w, h) = layout(&shown.combo, format)?;
                if shown.struck {
                    let _ = l.SetStrikethrough(
                        true,
                        DWRITE_TEXT_RANGE {
                            startPosition: 0,
                            length: shown.combo.encode_utf16().count() as u32,
                        },
                    );
                }
                let ink = if shown.faint { pal.faint } else { pal.ink };
                if shown.reason.is_none() || fits(w, reason_w) {
                    text_at(&l, right - w, middle - h / 2.0, color(ink, 1.0));
                }
            }

            // 外观: three dots, 浅、深、自动; a ring around the chosen one, a ground under a
            // hovered one.
            let stroke = D2D1_COLOR_F {
                r: 127.0 / 255.0,
                g: 127.0 / 255.0,
                b: 127.0 / 255.0,
                a: 0.55,
            };
            for i in 0..3 {
                let (cx, cy) = dot_centre(i);
                let ring = self.rings[i].value(now);
                let hover = self.hovers[3 + i].value(now) * (1.0 - ring);
                if hover > 0.0 {
                    brush.SetColor(&color(pal.hover, hover));
                    t.FillEllipse(&ellipse(cx, cy, DOT_HIT), brush);
                }
                brush.SetColor(&color(if i == 1 { DOT_DARK } else { DOT_LIGHT }, 1.0));
                t.FillEllipse(&ellipse(cx, cy, DOT_R), brush);
                if i == 2 {
                    let half = rect(cx, cy - DOT_R, DOT_R, 2.0 * DOT_R);
                    t.PushAxisAlignedClip(&half, D2D1_ANTIALIAS_MODE_ALIASED);
                    brush.SetColor(&color(DOT_DARK, 1.0));
                    t.FillEllipse(&ellipse(cx, cy, DOT_R), brush);
                    t.PopAxisAlignedClip();
                }
                brush.SetColor(&stroke);
                t.DrawEllipse(&ellipse(cx, cy, DOT_R - 0.5), brush, 1.0, None);
                if ring > 0.0 {
                    brush.SetColor(&color(pal.ink, ring));
                    t.DrawEllipse(&ellipse(cx, cy, RING_R), brush, 2.0, None);
                }
            }

            // Bottom row: the version, and 第三方许可 as a quiet button.
            let bottom_mid = BOTTOM_TOP + BOTTOM_H / 2.0;
            let (l, _, h) = layout(
                &format!("WordSide {}", env!("CARGO_PKG_VERSION")),
                &res.version,
            )?;
            text_at(&l, PAD + INSET, bottom_mid - h / 2.0, color(pal.faint, 1.0));
            let (l, w, h) = layout("第三方许可", &res.label)?;
            let button = rect(WIDTH - PAD - w - 44.0, BOTTOM_TOP, w + 44.0, BOTTOM_H);
            let hover = self.hovers[2].value(now);
            if hover > 0.0 {
                fill(button, BOTTOM_H / 2.0, color(pal.hover, hover));
            }
            text_at(
                &l,
                button.left + 22.0,
                bottom_mid - h / 2.0,
                color(pal.ink, 1.0),
            );

            // The keyboard's focus frame: 2 px, 2 in.
            if self.page.keyboard {
                let (r, radius) = match self.page.focus {
                    Control::Auto => (row_rect(0), ROW_R),
                    Control::Hotkey => (row_rect(1), ROW_R),
                    Control::Appearance => (dots_rect(), DOT_HIT),
                    Control::Licenses => (button, BOTTOM_H / 2.0),
                };
                let inner = D2D_RECT_F {
                    left: r.left + 3.0,
                    top: r.top + 3.0,
                    right: r.right - 3.0,
                    bottom: r.bottom - 3.0,
                };
                brush.SetColor(&color(pal.ink, 1.0));
                t.DrawRoundedRectangle(&rounded(inner, radius - 3.0), brush, 2.0, None);
            }
            let ended = t.EndDraw(None, None);
            // The button's width is known once its words are laid out.
            self.licenses = button;
            if ended.is_err() {
                // The device went away; draw afresh next time.
                self.res = None;
            }
        }
        self.schedule();
        Ok(())
    }
}

/// Makes the hidden window once, at start.
pub fn create() -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("WordSideSettings"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            w!("WordSideSettings"),
            w!("WordSide 设置"),
            WS_POPUP,
            0,
            0,
            WIDTH as i32,
            HEIGHT as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Recording reads raw keys; an IME would turn them into VK_PROCESSKEY.
        let _ = ImmAssociateContext(hwnd, HIMC::default());
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const _ as _,
            size_of_val(&round) as u32,
        );
        let tween = |v: f32| Tween::at(v, 0.2, Curve::EaseOut);
        let panel = Panel {
            hwnd,
            d2d: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
            dwrite: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
            res: None,
            page: Page::open("", false),
            snap: Snapshot {
                enabled: true,
                hotkey: String::new(),
                blocked: false,
                appearance: Appearance::Auto,
                shade: None,
            },
            open: false,
            scale: 1.0,
            behind_dark: None,
            tray: TrayToggle::default(),
            hover: None,
            press: None,
            tracking: false,
            shade: tween(0.0),
            switch: Tween::at(0.0, 0.3, Curve::Swift),
            hovers: [tween(0.0); 6],
            rec: tween(0.0),
            rings: [tween(0.0); 3],
            rec_since: Instant::now(),
            licenses: rect(0.0, 0.0, 0.0, 0.0),
            born: Instant::now(),
            border: None,
        };
        PANEL.with(|cell| *cell.borrow_mut() = Some(panel));
    }
    Ok(())
}

pub fn destroy() {
    if let Some(hwnd) = with(|p| p.hwnd) {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// The edge the taskbar is on when it hides itself, as the shell reports it.
fn reported_edge() -> Option<Edge> {
    let mut data = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut data) } == 0 {
        return None;
    }
    match data.uEdge {
        ABE_LEFT => Some(Edge::Left),
        ABE_TOP => Some(Edge::Top),
        ABE_RIGHT => Some(Edge::Right),
        ABE_BOTTOM => Some(Edge::Bottom),
        _ => None,
    }
}

/// Opens the page in the tray's corner of the screen holding `at` (the tray icon, or the
/// mouse), straight into recording when it comes from the notification.
pub fn open(snap: Snapshot, recording: bool, at: POINT) {
    let placed = unsafe {
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dpi_x, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x as f32 / 96.0;
        let r = |r: RECT| (r.left, r.top, r.right, r.bottom);
        let edge = taskbar_edge(r(info.rcWork), r(info.rcMonitor), reported_edge());
        let size = (
            (WIDTH * scale).round() as i32,
            (HEIGHT * scale).round() as i32,
        );
        let (x, y) = corner(edge, r(info.rcWork), size, scale);
        // Read behind the page while it is still hidden, for 自动 (as the card does).
        let behind = crate::app::grab((x, y, x + size.0, y + size.1), (16.0 * scale) as i32)
            .and_then(|backdrop| crate::backdrop::dark(&backdrop.cells));
        (scale, behind, x, y, size)
    };
    let (scale, behind, x, y, size) = placed;
    let Some(hwnd) = with(|p| {
        p.scale = scale;
        p.behind_dark = behind;
        p.page = if recording {
            Page::open_recording(&snap.hotkey, snap.blocked)
        } else {
            Page::open(&snap.hotkey, snap.blocked)
        };
        p.snap = snap;
        p.rec_since = Instant::now();
        p.hover = None;
        p.press = None;
        p.res = None;
        p.open = true;
        p.settle(true);
        p.hwnd
    }) else {
        return;
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            size.0,
            size.1,
            SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
}

/// Hides the page; recording and any failure shown go with it.
pub fn close() {
    let Some(hwnd) = with(|p| {
        let was = p.open;
        p.open = false;
        p.res = None;
        was.then_some(p.hwnd)
    })
    .flatten() else {
        return;
    };
    unsafe {
        let _ = KillTimer(Some(hwnd), ANIM_TIMER);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// A tray click (or Enter on the icon): opens or closes the page.
pub fn tray_click(snap: Snapshot, at: POINT) {
    let click = with(|p| {
        let now = p.now_ms();
        p.tray.click(p.open, now)
    });
    match click {
        Some(TrayClick::Open) => open(snap, false, at),
        Some(TrayClick::Close) => close(),
        _ => {}
    }
}

/// The app changed something the page shows.
pub fn sync(snap: Snapshot) {
    with(|p| {
        if p.snap != snap {
            p.snap = snap;
            p.settle(false);
        }
    });
}

/// The answer to `PageChange::Apply`.
pub fn applied(tried: &str, result: std::result::Result<(), Reason>, snap: Snapshot) {
    with(|p| {
        p.page.applied(tried, result, &snap.hotkey);
        p.snap = snap;
        p.settle(false);
    });
}

/// Hands a change to the app, or handles it here when it is the page's own.
fn dispatch(change: Option<PageChange>) {
    match change {
        None | Some(PageChange::Nothing) => {}
        Some(PageChange::Close) => close(),
        Some(change) => crate::app::panel_change(change),
    }
    with(|p| p.settle(false));
}

fn point(hwnd: HWND, lparam: LPARAM) -> (f32, f32) {
    let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
    let x = (lparam.0 & 0xffff) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
    (x / scale, y / scale)
}

fn page_key(vk: VIRTUAL_KEY, shift: bool) -> Option<PageKey> {
    Some(match vk {
        VK_UP => PageKey::Up,
        VK_DOWN => PageKey::Down,
        VK_TAB if shift => PageKey::BackTab,
        VK_TAB => PageKey::Tab,
        VK_LEFT => PageKey::Left,
        VK_RIGHT => PageKey::Right,
        VK_RETURN => PageKey::Enter,
        VK_SPACE => PageKey::Space,
        VK_ESCAPE => PageKey::Escape,
        _ => return None,
    })
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                with(|p| p.paint());
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if wparam.0 == ANIM_TIMER => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            // Sized for its screen when it opens; a later change only needs a new target.
            WM_DPICHANGED => {
                with(|p| {
                    p.scale = (wparam.0 & 0xffff) as f32 / 96.0;
                    p.res = None;
                });
                LRESULT(0)
            }
            WM_ACTIVATE => {
                // `--stay` (development) keeps it open for checking, as it does the card.
                if wparam.0 & 0xffff == WA_INACTIVE as usize && !crate::app::flag("--stay") {
                    let hid = with(|p| {
                        let now = p.now_ms();
                        if p.open {
                            p.tray.hid(now);
                        }
                        p.open
                    });
                    if hid == Some(true) {
                        close();
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                close();
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = point(hwnd, lparam);
                with(|p| {
                    if !p.tracking {
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        p.tracking = TrackMouseEvent(&mut track).is_ok();
                    }
                    let hover = p.hit(x, y);
                    if hover != p.hover {
                        p.hover = hover;
                        p.settle(false);
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with(|p| {
                    p.tracking = false;
                    p.hover = None;
                    p.settle(false);
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point(hwnd, lparam);
                with(|p| p.press = p.hit(x, y));
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = point(hwnd, lparam);
                let change = with(|p| {
                    let hit = p.hit(x, y);
                    let pressed = p.press.take();
                    (hit.is_some() && hit == pressed).then(|| p.change_for(hit.unwrap()))
                })
                .flatten();
                dispatch(change);
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let down = |vk: VIRTUAL_KEY| GetKeyState(vk.0 as i32) < 0;
                let (ctrl, alt, shift) = (down(VK_CONTROL), down(VK_MENU), down(VK_SHIFT));
                let vk = wparam.0 as u16;
                let handled = with(|p| {
                    let (hotkey, blocked) = (p.snap.hotkey.clone(), p.snap.blocked);
                    if p.page.recording() {
                        let press = settings_page::press(ctrl, alt, shift, vk);
                        return Some(p.page.record(press, &hotkey, blocked));
                    }
                    if msg == WM_SYSKEYDOWN {
                        return None;
                    }
                    let key = page_key(VIRTUAL_KEY(vk), shift)?;
                    let change = p.page.key(key, p.snap.appearance, blocked);
                    if p.page.recording() {
                        p.rec_since = Instant::now();
                    }
                    Some(change)
                })
                .flatten();
                match handled {
                    Some(change) => {
                        dispatch(Some(change));
                        LRESULT(0)
                    }
                    None => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
            }
            // Recording takes Alt combinations; nothing on the page has a menu to open.
            WM_SYSKEYUP if is_recording() => LRESULT(0),
            WM_CHAR | WM_SYSCHAR => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn is_recording() -> bool {
    with(|p| p.page.recording()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: a curve that doesn't start at 0 and end at 1, or the switch's curve not
    // ahead of the plain ease-out early on (its .8 control point).
    #[test]
    fn the_curves_run_from_zero_to_one() {
        for curve in [Curve::EaseOut, Curve::Swift] {
            assert!(curve.ease(0.0).abs() < 1e-3);
            assert!((curve.ease(1.0) - 1.0).abs() < 1e-3);
            assert!(curve.ease(0.5) > 0.5);
        }
        assert!(Curve::Swift.ease(0.2) > Curve::EaseOut.ease(0.2));
        // cubic-bezier(0, 0, .58, 1) at 0.5 is about 0.69 (hand-worked by halving).
        assert!((Curve::EaseOut.ease(0.5) - 0.69).abs() < 0.02);
    }

    // Catches: the dots not 28 wide with 4 between, or the group not ending 6 in.
    #[test]
    fn the_dots_sit_where_the_final_design_puts_them() {
        assert_eq!(dot_centre(0).0, 186.0);
        assert_eq!(dot_centre(2).0, 250.0);
        assert_eq!(dot_centre(2).0 + DOT_HIT, DOTS_RIGHT);
        assert_eq!(DOTS_RIGHT, 264.0);
        assert_eq!(BOTTOM_TOP + BOTTOM_H + PAD, HEIGHT);
        assert_eq!(row_middle(2), 110.0);
    }
}
