//! The window, the message loop and everything that reacts to input.
use crate::{
    audio::{self, Speaker},
    backdrop::{self, Backdrop, Rgb},
    capture::{self, shortcut, Anchor, Bridge, Card, SourceApp},
    card::{
        allowed_link, allowed_settings, sense_text, Content, EntryView, FailureView, Sound, Verify,
        LANGUAGE_SETTINGS,
    },
    dictionary, dismiss_guard, dot,
    entry::{read_api_entry, Entry, LookupError},
    hover, hover_view, menu,
    motion::{Fade, Resize, Scene, RESIZE_TIME},
    ocr, panel, placement,
    render::{self, Action, Frame, Strip, TextParams, Theme, DARK, LIGHT, WIDTH},
    selection_input::{fallback_words, selected_word},
    service::Service,
    settings::{self, Appearance, Settings},
    settings_page::{PageChange, Reason},
    size,
    tray::{self, WM_TRAY},
    verify,
};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};
use windows::{
    core::{s, w, Interface, Result, BOOL, HSTRING},
    Win32::{
        Foundation::*,
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Dwm::*,
            Dxgi::Common::*,
            Gdi::*,
        },
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
            },
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
            Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
            Threading::*,
        },
        UI::{
            Controls::{MARGINS, WM_MOUSELEAVE},
            HiDpi::*,
            Input::{
                Ime::{ImmAssociateContext, HIMC},
                KeyboardAndMouse::*,
            },
            Shell::ShellExecuteW,
            WindowsAndMessaging::*,
        },
    },
};

/// Whether Windows has English OCR, asked once at start (off the window's thread) so the
/// shortcut's press never waits on it; asked again when the typing card would say it is
/// missing (round 2).
static OCR_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn ms(from: Instant, to: Instant) -> f64 {
    to.saturating_duration_since(from).as_secs_f64() * 1000.0
}

/// With `WORDSIDE_HOVER_TIMING` set, appends a line to `hover-timing.log` beside the exe: how
/// long from the hook seeing the shortcut to the app hearing it and on to the pointer drawn, or
/// to a selection's card. Times only, never a word (round 2 handoff, “速度”). Hover lookup
/// also notes what each reading found (counts and yes/no, never the text).
pub(crate) fn note_timing(line: impl FnOnce() -> String) {
    if std::env::var_os("WORDSIDE_HOVER_TIMING").is_none() {
        return;
    }
    let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("hover-timing.log")))
    else {
        return;
    };
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 64 * 1024) {
        return;
    }
    let line = line() + "\n";
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The typing card's line when Windows has no English OCR (hover lookup, M6).
const OCR_HINT: &str = "没有英文文字识别，点这里添加。";
const WM_RESULT: u32 = WM_APP + 1;
/// A pronunciation finished downloading.
const WM_CLIP: u32 = WM_APP + 2;
/// Another launch asks the running copy to show the card.
const WM_SHOW: u32 = WM_APP + 5;
/// The capture thread queued work for the card.
const WM_CAPTURE: u32 = WM_APP + 6;
const CF_UNICODETEXT: u32 = 13;
/// A moment after start, says so if the saved shortcut could not be registered.
const HOTKEY_CHECK_TIMER: usize = 3;
const CLASS: windows::core::PCWSTR = w!("WordSideCard");
/// Per session, named after the app identifier so it never collides with other apps.
/// Its existence marks the running copy; signalling it asks that copy to show the card.
const INSTANCE: windows::core::PCWSTR = w!("Local\\WordSide-local.wordside.dictionary.api-preview");
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// One animation frame: the card moves on a step. See `pace`.
const WM_FRAME: u32 = WM_APP + 7;
/// Something on the card is moving (scrolling, rows fading, examples opening).
static ANIMATING: AtomicBool = AtomicBool::new(false);
/// The pacing thread is running.
static PACING: AtomicBool = AtomicBool::new(false);
/// A frame is waiting in the queue, so a busy window doesn't pile them up.
static FRAME_QUEUED: AtomicBool = AtomicBool::new(false);
/// How far one wheel notch scrolls the senses, as a browser does.
const NOTCH: f32 = 100.0;
/// The loading bars brighten and dim once in this long.
const PULSE: f32 = 1.2;
/// The card's size in percent (PRD 2.4 “卡片大小”). Everything about the card is laid out in
/// device-independent pixels; drawing at the window's DPI times this scales all of it.
static CARD_PERCENT: AtomicU32 = AtomicU32::new(100);
/// The size badge stays this long after the last change, then fades out over `BADGE_FADE`.
const BADGE_HOLD: f32 = 0.9;
const BADGE_FADE: f32 = 0.3;
/// How close to the right edge, and to the bottom-right corner, a press resizes the card.
const EDGE: f32 = 7.0;
const CORNER: f32 = 16.0;
/// While the audio stream is open: notices when a sound ends, and closes the stream once
/// none has played for `SPEAKER_IDLE`.
const SOUND_TIMER: usize = 4;
const SOUND_POLL_MS: u32 = 50;
/// Readings clicked in quick succession share one stream; after this it closes, so the card
/// costs nothing while it is only being read.
const SPEAKER_IDLE: std::time::Duration = std::time::Duration::from_secs(8);
/// Grayscale contrast for text on glass; Windows' default is 1.0. See `glass_text_params`.
const GLASS_TEXT_CONTRAST: f32 = 1.6;
const GLASS_TEXT_CONTRAST_LOW_DPI: f32 = 1.3;

type Answer = (u64, String, Result2);
type Result2 = std::result::Result<Entry, LookupError>;
type Clip = (u64, String, std::result::Result<Vec<u8>, ()>);

thread_local! { static APP: RefCell<Option<App>> = const { RefCell::new(None) }; }
static ANSWER: Mutex<Option<Answer>> = Mutex::new(None);
static CLIP: Mutex<Option<Clip>> = Mutex::new(None);
static RUNTIME: OnceLock<(tokio::runtime::Runtime, Arc<Service>)> = OnceLock::new();

/// Created on first use, so a card that was never used costs nothing here.
fn runtime() -> &'static (tokio::runtime::Runtime, Arc<Service>) {
    RUNTIME.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        (runtime, Arc::new(Service::default()))
    })
}

struct App {
    hwnd: HWND,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    target: Option<ID2D1HwndRenderTarget>,
    /// How glass text renders on this target; None when the card is opaque (ClearType).
    text_params: Option<TextParams>,
    frame: Frame,
    content: Content,
    query: String,
    /// What the user is typing in place of the word; Enter looks it up.
    typing: Option<String>,
    /// The senses' scroll and everything else on the card that moves.
    scene: Scene,
    /// When the animation last advanced; None while nothing moves.
    clock: Option<Instant>,
    /// The window's height easing to the layout's after a change while the card shows.
    resize: Option<Resize>,
    /// Puts the card away when the reader moves on; only while it shows unpinned.
    guard: Option<dismiss_guard::Guard>,
    /// When the current lookup started, for the loading bars' pulse.
    loading_since: Instant,
    /// Where the mouse is over the card, for the row tint; None once it leaves.
    mouse: Option<(f32, f32)>,
    /// The mouse is over a sense, so moving off it clears the highlight.
    over_sense: bool,
    /// The arrow keys moved the highlight last. A mouse resting on the card leaves it
    /// there, even as the rows move under it, until the mouse itself moves.
    keyboard: bool,
    /// The button went down on a strip that scrolls: which, where, its scroll then, and
    /// whether it has moved far enough to be a drag rather than a click.
    strip_press: Option<(Strip, f32, f32, bool)>,
    pinned: bool,
    /// What chooses the shade: 外观 on the settings page, or `--light` / `--dark`.
    choice: Appearance,
    /// `--light` or `--dark` was given: the setting is saved but doesn't apply.
    forced: bool,
    /// With automatic lookup off, the word read and where, while its dot shows (A1).
    dot: Option<(String, Anchor)>,
    /// The typing card from the shortcut says English OCR is missing (hover lookup, M6).
    ocr_hint: bool,
    /// The shortcut's press and the capture it starts (round 2: hover lookup at the press).
    shortcut: hover::Shortcut,
    /// What hover lookup's last card asked for, so Retry asks the same (`hover::queries`).
    hover_words: Option<Vec<String>>,
    /// When the hook saw the last press (for `WORDSIDE_HOVER_TIMING`).
    pressed_at: Option<Instant>,
    dark: bool,
    glass: bool,
    serial: u64,
    last_word: String,
    task: Option<tokio::task::JoinHandle<()>>,
    /// The sound being loaded or played: its serial and chip.
    sound: Option<(u64, usize)>,
    sound_serial: u64,
    sound_task: Option<tokio::task::JoinHandle<()>>,
    /// The audio stream, open while readings are being played; see `audio`.
    speaker: Option<Speaker>,
    /// When a sound last stopped, to close the stream once it has been idle a while.
    last_heard: Option<Instant>,
    /// Sounds of the current entry, so replaying doesn't download again.
    clips: HashMap<String, Vec<u8>>,
    settings: Settings,
    settings_path: Option<PathBuf>,
    /// The settings page, while it is open in place of the card.
    /// The capture thread's side of the state; None in development runs, which don't capture.
    bridge: Option<Arc<Bridge>>,
    /// The input hooks could not be installed, so automatic lookup can't work.
    capture_down: bool,
    /// The bottom edge (screen pixels) of a card that opened above a selection: it grows
    /// upwards from there, so it stays beside the word as the entry comes in.
    rise: Option<i32>,
    report_paint: Option<Instant>,
    /// Resizing by the right edge or the corner, while the button is down.
    size_drag: Option<SizeDrag>,
    /// The last press on the edge or corner, to tell a double-click (back to 100%).
    grip_press: Option<(Grip, Instant)>,
    /// Wheel notches with Ctrl held, not yet a whole step (touchpads send fractions).
    zoom_notches: f32,
    /// The size badge's text and when the size last changed.
    badge: Option<(IDWriteTextLayout, Instant)>,
    /// How far down (screen pixels) a card above the word may grow once its top edge is pinned
    /// (see `pin_top`): the bottom of the work area, past the word's line.
    floor: Option<i32>,
    /// How tall a card above the word stays at least (DIP), so that under its pinned top there
    /// is room for its longest part of speech with its examples open (see `reserve`).
    reserve: Option<f32>,
    /// What was behind the card when it last opened (`grab`), averaged in cells; None until
    /// then, when the screen couldn't be read, and once the card is put away.
    backdrop: Option<Backdrop>,
    /// The cells under the card as it opened, which choose its tone and its glow's colour.
    beneath: Vec<Rgb>,
    /// The tone `beneath` calls for; None when it can't tell, so the system's.
    backdrop_dark: Option<bool>,
    /// `backdrop`'s cells as the glass lays them over itself (`backdrop::layer`).
    behind: Vec<u8>,
    /// The scroll glow's colour, from the scene; None for the theme's own.
    glow_colour: Option<u32>,
    /// How strongly `behind` shows: it fades out once the card is dragged off it.
    behind_fade: Fade,
}

/// Jobs the capture thread hands to the window's thread; `WM_CAPTURE` runs them.
static JOBS: Mutex<Vec<capture::Job>> = Mutex::new(Vec::new());

fn bridge_for(hwnd: HWND, settings: &Settings, status_file: PathBuf) -> Arc<Bridge> {
    let window = hwnd.0 as isize;
    Arc::new(Bridge {
        enabled: AtomicBool::new(settings.enabled),
        pinned: AtomicBool::new(false),
        capture_epoch: AtomicU64::new(0),
        capture_serial: AtomicU64::new(0),
        card: AtomicIsize::new(window),
        hotkeys: Arc::new(capture::hotkey::Control::default()),
        status_file,
        post: Box::new(move |job| {
            JOBS.lock().unwrap().push(job);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(window as *mut _)),
                    WM_CAPTURE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }),
    })
}

pub(crate) fn flag(name: &str) -> bool {
    std::env::args().any(|arg| arg == name)
}

/// The lowest a card's bottom edge goes on the window's screen: the work area's bottom, less
/// the margin the card keeps from its edges.
/// The card at its largest (140%) and tallest, in screen pixels at `dpi` / 96.
fn largest(dpi: f32) -> (i32, i32) {
    (
        (WIDTH * dpi * size::MAX).ceil() as i32,
        (render::MAX_CARD * dpi * size::MAX).ceil() as i32,
    )
}

/// Reads the screen in `region` (left, top, right, bottom) and averages it in cells of
/// `cell` pixels, before the card shows there. Only the averages are kept, in memory; the
/// pixels are let go here. None when the screen can't be read (a secure desktop).
pub(crate) unsafe fn grab(region: (i32, i32, i32, i32), cell: i32) -> Option<Backdrop> {
    let (left, top, right, bottom) = region;
    let (width, height) = (right - left, bottom - top);
    if width <= 0 || height <= 0 || cell <= 0 {
        return None;
    }
    let screen = GetDC(None);
    if screen.is_invalid() {
        return None;
    }
    let memory = CreateCompatibleDC(Some(screen));
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Negative: rows from the top.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let averaged = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        .ok()
        .and_then(|bitmap| {
            let old = SelectObject(memory, bitmap.into());
            let copied = BitBlt(
                memory,
                0,
                0,
                width,
                height,
                Some(screen),
                left,
                top,
                SRCCOPY,
            );
            let averaged = (copied.is_ok() && !bits.is_null()).then(|| {
                let pixels = std::slice::from_raw_parts(
                    bits as *const u32,
                    width as usize * height as usize,
                );
                Backdrop::average(pixels, width as usize, height as usize, left, top, cell)
            });
            SelectObject(memory, old);
            let _ = DeleteObject(bitmap.into());
            averaged
        });
    let _ = DeleteDC(memory);
    ReleaseDC(None, screen);
    averaged
}

fn work_bottom(hwnd: HWND) -> Option<i32> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then(|| info.rcWork.bottom - (placement::MARGIN * card_px(hwnd)).round() as i32)
    }
}

fn option(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

/// Glass rules out ClearType, so its text is grayscale, set up by pixel density:
/// - From 150% up, strokes have pixels to spare: smooth both ways, with extra contrast
///   so grayscale text doesn't come out thin.
/// - Below that (1080p at 100% or 125%) a stem is one or two pixels. Unaligned and with
///   that much contrast it smeared and looked bold, so the contrast comes down to near
///   Windows' own, and Latin lines snap to the pixel grid. Chinese doesn't: snapping
///   moves each character's strokes on its own, and a line comes out uneven.
fn glass_text_params(dwrite: &IDWriteFactory, dpi: f32) -> Option<TextParams> {
    unsafe {
        let defaults = dwrite.CreateRenderingParams().ok()?;
        let factory = dwrite.cast::<IDWriteFactory2>().ok()?;
        let params = |contrast, mode, grid| {
            factory
                .CreateCustomRenderingParams(
                    defaults.GetGamma(),
                    defaults.GetEnhancedContrast(),
                    contrast,
                    0.0,
                    DWRITE_PIXEL_GEOMETRY_FLAT,
                    mode,
                    grid,
                )
                .ok()
                .and_then(|params| params.cast::<IDWriteRenderingParams>().ok())
        };
        if dpi >= 144.0 {
            let smooth = params(
                GLASS_TEXT_CONTRAST,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_GRID_FIT_MODE_DEFAULT,
            )?;
            return Some(TextParams {
                latin: smooth.clone(),
                han: smooth,
            });
        }
        Some(TextParams {
            latin: params(
                GLASS_TEXT_CONTRAST_LOW_DPI,
                DWRITE_RENDERING_MODE_NATURAL,
                DWRITE_GRID_FIT_MODE_ENABLED,
            )?,
            han: params(
                GLASS_TEXT_CONTRAST_LOW_DPI,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_GRID_FIT_MODE_DISABLED,
            )?,
        })
    }
}

/// The window's DPI. `--dpi 96` draws as on a 100% display whatever this one is, to
/// check small-screen text on a high-DPI development machine.
fn window_dpi(hwnd: HWND) -> u32 {
    static FORCED: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    FORCED
        .get_or_init(|| option("--dpi").and_then(|value| value.parse().ok()))
        .unwrap_or_else(|| unsafe { GetDpiForWindow(hwnd) })
}

fn card_scale() -> f32 {
    CARD_PERCENT.load(Ordering::Relaxed) as f32 / 100.0
}

/// The DPI the card is drawn at: the window's, times the card's size.
fn card_dpi(hwnd: HWND) -> f32 {
    window_dpi(hwnd) as f32 * card_scale()
}

/// Card pixels per layout unit.
fn card_px(hwnd: HWND) -> f32 {
    card_dpi(hwnd) / 96.0
}

/// Where a press on the card resizes it, in layout units: the bottom-right corner, the right
/// edge, or neither.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Grip {
    Edge,
    Corner,
}

fn grip_at(x: f32, y: f32, height: f32) -> Option<Grip> {
    let right = |from: f32| (WIDTH - from..=WIDTH + 1.0).contains(&x);
    if right(CORNER) && y >= height - CORNER {
        Some(Grip::Corner)
    } else if right(EDGE) {
        Some(Grip::Edge)
    } else {
        None
    }
}

/// A resize in progress: where the pointer went down (screen pixels), the size then, and the
/// card's size in pixels then.
#[derive(Clone, Copy)]
struct SizeDrag {
    grip: Grip,
    from: (i32, i32),
    scale: f32,
    card: (f32, f32),
}

/// The taskbar has its own light or dark setting, apart from the apps'.
pub fn light_taskbar() -> bool {
    personalize(w!("SystemUsesLightTheme")) == Some(1)
}

pub(crate) fn personalize(value: windows::core::PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            value,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(data)
}

/// Uses the undocumented composition attribute because it keeps the blur while the card
/// doesn't have focus. Anything short of a successful call leaves the card opaque.
unsafe fn enable_glass(hwnd: HWND) -> bool {
    if flag("--opaque") || personalize(w!("EnableTransparency")) == Some(0) {
        return false;
    }
    #[repr(C)]
    struct Accent {
        state: u32,
        flags: u32,
        gradient: u32,
        animation: u32,
    }
    #[repr(C)]
    struct Data {
        attribute: u32,
        data: *mut Accent,
        size: usize,
    }
    type SetAttribute = unsafe extern "system" fn(HWND, *mut Data) -> BOOL;
    let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
        return false;
    };
    let Some(address) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) else {
        return false;
    };
    let set: SetAttribute = std::mem::transmute(address);
    // 4 = ACCENT_ENABLE_ACRYLICBLURBEHIND, 19 = WCA_ACCENT_POLICY.
    let mut accent = Accent {
        state: 4,
        flags: 0,
        gradient: 0x0100_0000,
        animation: 0,
    };
    let mut data = Data {
        attribute: 19,
        data: &mut accent,
        size: size_of::<Accent>(),
    };
    if !set(hwnd, &mut data).as_bool() {
        return false;
    }
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    true
}

impl App {
    fn theme(&self) -> &'static Theme {
        if self.dark {
            &DARK
        } else {
            &LIGHT
        }
    }

    /// Dark over a dark background, light over a light one, the system's when the
    /// background can't tell (PRD 2.4 “外观”); `--dark` and `--light` force one.
    fn refresh_theme(&mut self) {
        self.dark = match self.choice {
            Appearance::Dark => true,
            Appearance::Light => false,
            Appearance::Auto => self
                .backdrop_dark
                .unwrap_or_else(|| personalize(w!("AppsUseLightTheme")) == Some(0)),
        };
        self.glow_colour = backdrop::scene_glow(&self.beneath, self.dark);
        let fill = self.theme().fill();
        self.behind = self.backdrop.as_ref().map_or_else(Vec::new, |backdrop| {
            backdrop
                .cells
                .iter()
                .flat_map(|&rgb| {
                    let [r, g, b, a] = backdrop::layer(rgb, self.dark, fill);
                    [b, g, r, a].map(|value| (value * 255.0).round() as u8)
                })
                .collect()
        });
        let dark = BOOL::from(self.dark);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as _,
                size_of::<BOOL>() as u32,
            );
        }
    }

    /// Rebuilds the layout. The window follows on the next `fit`, outside this borrow.
    fn rebuild(&mut self) {
        let before = self.frame.height();
        let shown = self.resize.map_or(before, |resize| resize.at(before));
        let frame = render::build(
            &self.dwrite,
            &self.content,
            render::Head {
                typing: self.typing.as_deref(),
                query: &self.query,
                hint: self.ocr_hint.then_some(OCR_HINT),
            },
        );
        if let Ok(frame) = frame {
            self.frame = frame;
        }
        self.reserve();
        self.apply_floor();
        if self.scene.opening.len() != self.frame.senses() {
            self.restart();
        }
        self.frame.set_opening(self.scene.opening());
        self.scene.glide.clamp(self.frame.max_scroll());
        // Another part of speech, the result arriving, another word: the card eases to its
        // new height instead of jumping. A card that isn't showing yet opens at its size.
        if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            self.resize = None;
        } else if (self.frame.height() - before).abs() > 0.5 {
            self.resize = Some(Resize::from(shown));
            self.animate();
        }
    }

    /// New content, another part of speech or another page: the list starts at the top,
    /// with nothing moving.
    fn restart(&mut self) {
        let (count, open) = match &self.content {
            Content::Entry(view) => (view.visible().len(), view.open.clone()),
            _ => (0, BTreeSet::new()),
        };
        self.scene.reset(count, &open);
        self.over_sense = false;
        self.keyboard = false;
    }

    /// Sense `index` glides into view, all of its examples if they are opening.
    fn reveal(&mut self, index: usize) {
        let Content::Entry(view) = &self.content else {
            return;
        };
        let open = view.open.contains(&index);
        let glide = self.scene.glide;
        let to = self.frame.reveal_sense(index, glide.target, open);
        if to != glide.target {
            self.scene.glide.glide_to(to, self.frame.max_scroll());
            self.scene.scrolled();
        }
    }

    /// Something started to move: advance it frame by frame until it settles.
    fn animate(&mut self) {
        if self.clock.is_none() {
            self.clock = Some(Instant::now());
            ANIMATING.store(true, Ordering::SeqCst);
            pace(self.hwnd);
            // The first frame goes now: the pacing thread waits for the screen to be
            // composed, and on a still screen that may not happen until something is drawn.
            if !FRAME_QUEUED.swap(true, Ordering::SeqCst) {
                unsafe {
                    let _ = PostMessageW(Some(self.hwnd), WM_FRAME, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn stop_animating(&mut self) {
        self.clock = None;
        ANIMATING.store(false, Ordering::SeqCst);
    }

    /// One animation frame. False once nothing moves.
    fn tick(&mut self) -> bool {
        let now = Instant::now();
        // A late timer (the window was busy) doesn't make anything jump.
        let dt = self
            .clock
            .map_or(0.0, |last| (now - last).as_secs_f32())
            .min(0.1);
        self.clock = Some(now);
        if let Content::Entry(view) = &self.content {
            self.scene.aim(view.active, &view.open);
        }
        let mut moving = self.scene.step(dt);
        if self.behind_fade.step(dt, RESIZE_TIME) {
            moving = true;
        }
        if let Some(resize) = &mut self.resize {
            if resize.step(dt) {
                moving = true;
            } else {
                self.resize = None;
            }
        }
        self.frame.set_opening(self.scene.opening());
        self.scene.glide.clamp(self.frame.max_scroll());
        if moving && !self.keyboard {
            self.follow_mouse();
        }
        let badge = self.badge.as_ref().is_some_and(|(_, since)| {
            self.size_drag.is_some() || since.elapsed().as_secs_f32() < BADGE_HOLD + BADGE_FADE
        });
        if !badge {
            self.badge = None;
        }
        moving || self.frame.loading || badge
    }

    /// A card above the word opens growing upwards from the word's line, so the entry fits
    /// there as it comes in. Once the entry shows and the reader turns to it (the pointer on
    /// it, a key), its top edge stays put, as below the word: another part of speech or
    /// examples change it at the bottom, shrinking upwards (maintainer, 2026-11-26: the head
    /// and the tabs moved down from under the pointer when it shrank from the top). Growing,
    /// it goes down over the word's line as far as the work area lets it, as a card below the
    /// word does; only what doesn't fit there scrolls (the same day: kept above the line it
    /// stayed as flat as the part of speech it opened on, “太扁了”, and had to be dragged).
    fn pin_top(&mut self) {
        if !matches!(self.content, Content::Entry(_)) {
            return;
        }
        if let Some(bottom) = self.rise.take() {
            self.floor = Some(work_bottom(self.hwnd).unwrap_or(bottom).max(bottom));
            self.apply_floor();
        }
    }

    /// How tall the card would be on its longest part of speech, as far as `MAX_CARD`.
    /// With every example open (capped there too), so that opening them fits as well.
    fn tallest(&self) -> Option<f32> {
        let Content::Entry(view) = &self.content else {
            return None;
        };
        let head = || render::Head {
            typing: self.typing.as_deref(),
            query: &self.query,
            hint: self.ocr_hint.then_some(OCR_HINT),
        };
        (0..view.groups.len())
            .filter_map(|tab| {
                let mut other = (**view).clone();
                other.select_tab(tab);
                other.open_all();
                render::build(&self.dwrite, &Content::Entry(Box::new(other)), head())
                    .ok()
                    .map(|frame| frame.height())
            })
            .reduce(f32::max)
    }

    /// Pinned, a card above the word grows down past the word's line (see `pin_top`), but a
    /// word near the bottom of the screen leaves little room there. So a card above the word
    /// opens tall enough that its top sits where its longest part of speech, examples open,
    /// still fits above the work area's bottom: room left below what it shows only when there
    /// is no other way (maintainer, 2026-11-26: “太扁了”, but “也不能说最小高度”; then, shown
    /// that opening examples near the bottom still scrolled, chose to keep room for them
    /// too: “也预留展开高度”). It keeps that room once
    /// pinned, until the reader picks another part of speech: from there on it follows what it
    /// shows, shrinking upwards, the room below its top kept.
    fn reserve(&mut self) {
        if let Some(rise) = self.rise {
            let below = work_bottom(self.hwnd).map_or(0, |bottom| (bottom - rise).max(0));
            let below = below as f32 / card_px(self.hwnd);
            self.reserve = self
                .tallest()
                .and_then(|tallest| placement::least_above(tallest, below));
        } else if self.floor.is_none() {
            self.reserve = None;
        }
        self.frame.set_least(self.reserve);
    }

    /// Tells the layout how tall the card may be under a pinned top edge.
    fn apply_floor(&mut self) {
        let limit = self.floor.map(|floor| {
            let mut bounds = RECT::default();
            unsafe {
                let _ = GetWindowRect(self.hwnd, &mut bounds);
            }
            (floor - bounds.top).max(0) as f32 / card_px(self.hwnd)
        });
        self.frame.set_limit(limit);
        self.scene.glide.clamp(self.frame.max_scroll());
    }

    /// Draws the card at `scale` from now on; `save` also keeps it for the next start (not
    /// while dragging, only when the drag ends). The edge by the word stays where it is.
    fn set_scale(&mut self, scale: f32, save: bool) {
        let scale = size::settle(scale);
        let percent = (scale * 100.0).round() as u32;
        let changed = CARD_PERCENT.swap(percent, Ordering::Relaxed) != percent;
        if changed {
            if let Some(target) = &self.target {
                let dpi = card_dpi(self.hwnd);
                unsafe { target.SetDpi(dpi, dpi) };
            }
            // The room below the word, counted in the card's own pixels, changes with it.
            self.reserve();
            self.apply_floor();
        }
        if let Ok(layout) = render::badge_layout(&self.dwrite, &size::percent(scale)) {
            self.badge = Some((layout, Instant::now()));
        }
        self.animate();
        if save && (self.settings.card_scale - scale).abs() > 1e-4 {
            let mut next = self.settings.clone();
            next.card_scale = scale;
            self.save(next);
        }
    }

    /// The highlight follows the mouse: the sense under it, none once it moves off them.
    /// Also when the rows move under a still mouse.
    fn follow_mouse(&mut self) {
        let Some((x, y)) = self.mouse else {
            return;
        };
        let sense = self.frame.sense_at(x, y, self.scene.glide.pos);
        let Content::Entry(view) = &mut self.content else {
            return;
        };
        match sense {
            Some(index) => {
                let changed = view.active != Some(index);
                view.hover(index);
                self.over_sense = true;
                if changed {
                    self.animate();
                }
            }
            None if self.over_sense => {
                view.leave();
                self.over_sense = false;
                self.animate();
            }
            None => {}
        }
    }

    /// Scrolls a strip sideways to `to`, as far as it goes.
    fn scroll_strip(&mut self, strip: Strip, to: f32) {
        let to = to.clamp(0.0, self.frame.max_strip_scroll(strip));
        if let Content::Entry(view) = &mut self.content {
            let scroll = match strip {
                Strip::Tabs => &mut view.tab_scroll,
                Strip::Readings => &mut view.reading_scroll,
            };
            if to != *scroll {
                *scroll = to;
                self.rebuild();
            }
        }
    }

    /// Brings the selected tab fully into view.
    fn reveal_tab(&mut self) {
        if let Content::Entry(view) = &self.content {
            let to = self.frame.reveal_tab(view.tab, view.tab_scroll);
            self.scroll_strip(Strip::Tabs, to);
        }
    }

    fn strip_scroll(&self, strip: Strip) -> f32 {
        match (&self.content, strip) {
            (Content::Entry(view), Strip::Tabs) => view.tab_scroll,
            (Content::Entry(view), Strip::Readings) => view.reading_scroll,
            _ => 0.0,
        }
    }

    fn fit(&self) {
        let scale = card_px(self.hwnd);
        let width = (WIDTH * scale).ceil() as i32;
        let target = self.frame.height();
        let height = self.resize.map_or(target, |resize| resize.at(target));
        let height = (height * scale).ceil() as i32;
        unsafe {
            let mut bounds = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut bounds);
            let (x, y, flags) = match self.rise {
                Some(bottom) => (bounds.left, bottom - height, SWP_NOZORDER | SWP_NOACTIVATE),
                None => (0, 0, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE),
            };
            // Animation frames call this too; most of them change nothing.
            let same = bounds.right - bounds.left == width
                && bounds.bottom - bounds.top == height
                && (self.rise.is_none() || bounds.top == y);
            if !same {
                let _ = SetWindowPos(self.hwnd, None, x, y, width, height, flags);
            }
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn ensure_target(&mut self) -> Result<()> {
        unsafe {
            let mut client = RECT::default();
            GetClientRect(self.hwnd, &mut client)?;
            let size = D2D_SIZE_U {
                width: client.right.max(1) as u32,
                height: client.bottom.max(1) as u32,
            };
            if let Some(target) = &self.target {
                // WM_SIZE can arrive while `fit` holds the app, so match the client area here.
                return target.Resize(&size);
            }
            let dpi = card_dpi(self.hwnd);
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: if flag("--gpu") {
                    D2D1_RENDER_TARGET_TYPE_DEFAULT
                } else {
                    D2D1_RENDER_TARGET_TYPE_SOFTWARE
                },
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: if self.glass {
                        D2D1_ALPHA_MODE_PREMULTIPLIED
                    } else {
                        D2D1_ALPHA_MODE_IGNORE
                    },
                },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: size,
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let target = self.d2d.CreateHwndRenderTarget(&props, &hwnd_props)?;
            self.text_params = if self.glass {
                glass_text_params(&self.dwrite, window_dpi(self.hwnd) as f32)
            } else {
                None
            };
            self.target = Some(target);
        }
        Ok(())
    }

    /// `behind` placed on the card: the cells stay where they were on the screen while the
    /// card's top edge moves (growing, resizing).
    fn behind_params(&self) -> Option<render::Behind<'_>> {
        let backdrop = self.backdrop.as_ref()?;
        if !self.glass || self.behind.is_empty() {
            return None;
        }
        let mut origin = POINT::default();
        if !unsafe { ClientToScreen(self.hwnd, &mut origin) }.as_bool() {
            return None;
        }
        let px = card_px(self.hwnd);
        Some(render::Behind {
            cells: &self.behind,
            cols: backdrop.cols,
            at: (
                (backdrop.left - origin.x) as f32 / px,
                (backdrop.top - origin.y) as f32 / px,
            ),
            cell: backdrop.cell as f32 / px,
            strength: self.behind_fade.value,
        })
    }

    fn paint(&mut self) -> Result<()> {
        self.ensure_target()?;
        let target = self.target.clone().unwrap();
        let drawn = render::paint(render::Paint {
            target: &target,
            theme: self.theme(),
            glass: self.glass,
            text: self.text_params.as_ref(),
            frame: &self.frame,
            scroll: self.scene.glide.pos,
            mouse: self.mouse,
            tints: &self
                .scene
                .tint
                .iter()
                .map(|fade| fade.value)
                .collect::<Vec<_>>(),
            dims: &self
                .scene
                .dim
                .iter()
                .map(|fade| fade.value)
                .collect::<Vec<_>>(),
            glow: self.scene.glow.value,
            edge: self.scene.edge.map(|(edge, fade, _)| (edge, fade.value)),
            pulse: if self.frame.loading {
                let turns = self.loading_since.elapsed().as_secs_f32() / PULSE;
                0.5 + 0.5 * (turns * std::f32::consts::TAU).cos()
            } else {
                1.0
            },
            badge: self.badge.as_ref().map(|(layout, since)| {
                let held = since.elapsed().as_secs_f32() - BADGE_HOLD;
                let strength = if self.size_drag.is_some() {
                    1.0
                } else {
                    (1.0 - held.max(0.0) / BADGE_FADE).clamp(0.0, 1.0)
                };
                (
                    layout,
                    strength,
                    CARD_PERCENT.load(Ordering::Relaxed) == 100,
                )
            }),
            behind: self.behind_params(),
            glow_colour: self.glow_colour,
        });
        if let Err(error) = drawn {
            if error.code() != D2DERR_RECREATE_TARGET {
                return Err(error);
            }
            self.target = None;
        }
        if let Some(start) = self.report_paint.take() {
            println!(
                "first_paint_ms={:.1}",
                start.elapsed().as_secs_f64() * 1000.0
            );
            unsafe { PostQuitMessage(0) };
        }
        Ok(())
    }

    fn show_failure(&mut self, failure: FailureView) {
        self.content = Content::Failure(failure);
        self.restart();
        self.rebuild();
    }

    fn submit(&mut self, refresh: bool) {
        // A word hover lookup read (`macOS/Windows`, `e.g.`) is asked for again as it is.
        if self
            .hover_words
            .as_ref()
            .is_some_and(|words| words.contains(&self.query))
        {
            self.fetch(refresh, vec![self.query.clone()]);
            return;
        }
        self.look_up(refresh, false);
    }

    /// `selected`: the word came from a selection, which may have caught some of its
    /// neighbours; if the dictionary lacks it, its fallbacks are tried. Typed words are
    /// looked up as typed.
    fn look_up(&mut self, refresh: bool, selected: bool) {
        self.ocr_hint = false;
        self.hover_words = None;
        let Some(word) = selected_word(&self.query) else {
            // What was typed stays in place to be corrected.
            self.typing = Some(self.query.clone());
            self.show_failure(FailureView::invalid_input());
            return;
        };
        let mut words = vec![word.clone()];
        if selected {
            words.extend(fallback_words(&word));
        }
        self.fetch(refresh, words);
    }

    /// Asks the dictionary for `words` in turn; the card shows the first it has.
    fn fetch(&mut self, refresh: bool, words: Vec<String>) {
        self.ocr_hint = false;
        let Some(word) = words.first().cloned() else {
            return;
        };
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.stop_sound();
        self.clips.clear();
        self.serial += 1;
        let serial = self.serial;
        self.last_word = word.clone();
        self.content = Content::Loading;
        self.loading_since = Instant::now();
        self.restart();
        self.rebuild();
        self.animate();
        let (runtime, service) = runtime();
        let service = service.clone();
        let hwnd = self.hwnd.0 as isize;
        self.task = Some(runtime.spawn(async move {
            let (word, result) = service.lookup_selection(words, refresh).await;
            *ANSWER.lock().unwrap() = Some((serial, word, result));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_RESULT, WPARAM(0), LPARAM(0));
            }
        }));
    }

    fn receive(&mut self) {
        let Some((serial, word, result)) = ANSWER.lock().unwrap().take() else {
            return;
        };
        if serial != self.serial {
            return;
        }
        self.task = None;
        // A fallback was found: the box shows what was looked up, and Retry asks for it.
        if word != self.last_word {
            self.query = word.clone();
            self.last_word = word.clone();
        }
        self.content = match result {
            Ok(entry) => Content::Entry(Box::new(EntryView::new(entry))),
            Err(error) => Content::Failure(failure_view(&error, &word)),
        };
        self.restart();
        self.rebuild();
    }

    /// The person got through Cambridge's check: the word they were stopped on comes back,
    /// looked up again, where the card was. Nothing if they have moved on to another word.
    fn verified(&mut self) {
        let Content::Failure(failure) = &self.content else {
            return;
        };
        if failure.verify == Verify::Off || failure.word != self.last_word {
            return;
        }
        self.query = self.last_word.clone();
        self.show();
        self.submit(true);
    }

    /// Verification ended without a pass: the button is offered again as it was.
    fn verify_ended(&mut self) {
        if let Content::Failure(failure) = &mut self.content {
            if failure.verify == Verify::Waiting {
                failure.verify = Verify::Offer;
            }
        }
    }

    /// Stops loading or playing. The views keep any failure so it stays visible.
    fn stop_sound(&mut self) {
        if let Some(task) = self.sound_task.take() {
            task.abort();
        }
        if let Some(speaker) = &mut self.speaker {
            speaker.stop();
            self.last_heard = Some(Instant::now());
        }
        self.sound = None;
        if let Content::Entry(view) = &mut self.content {
            view.stop_sounds();
        }
    }

    /// Clicking the chip that is loading or playing stops it; any other chip starts.
    fn toggle_sound(&mut self, index: usize) {
        let Content::Entry(view) = &self.content else {
            return;
        };
        let Some(url) = view.sound_url(index).map(str::to_owned) else {
            return;
        };
        let active = self.sound.is_some_and(|(_, chip)| chip == index);
        self.stop_sound();
        if !active {
            self.start_sound(index, url);
        }
        self.rebuild();
    }

    fn start_sound(&mut self, index: usize, url: String) {
        self.sound_serial += 1;
        let serial = self.sound_serial;
        self.sound = Some((serial, index));
        if let Content::Entry(view) = &mut self.content {
            view.set_sound(index, Sound::Loading);
        }
        // `--sound <file>` plays a local file in place of every pronunciation.
        let local = option("--sound").map(|path| std::fs::read(path).map_err(|_| ()));
        if let Some(clip) = local.or_else(|| self.clips.get(&url).cloned().map(Ok)) {
            *CLIP.lock().unwrap() = Some((serial, url, clip));
            self.receive_clip();
            return;
        }
        let hwnd = self.hwnd.0 as isize;
        self.sound_task = Some(runtime().0.spawn(async move {
            let clip = audio::fetch(&url).await;
            *CLIP.lock().unwrap() = Some((serial, url, clip));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLIP, WPARAM(0), LPARAM(0));
            }
        }));
    }

    fn receive_clip(&mut self) {
        let Some((serial, url, clip)) = CLIP.lock().unwrap().take() else {
            return;
        };
        let Some((_, index)) = self.sound.filter(|(current, _)| *current == serial) else {
            return;
        };
        self.sound_task = None;
        let name = option("--sound").unwrap_or_else(|| audio::clip_name(&url).to_owned());
        let played = clip.ok().and_then(|clip| {
            let pcm = audio::decode(&name, &clip).ok();
            self.clips.insert(url, clip);
            let pcm = pcm?;
            if self.speaker.is_none() {
                self.speaker = Speaker::open().ok();
            }
            self.speaker.as_mut()?.play(&pcm).ok()
        });
        let sound = if played.is_some() {
            unsafe {
                let _ = SetTimer(Some(self.hwnd), SOUND_TIMER, SOUND_POLL_MS, None);
            }
            Sound::Playing
        } else {
            self.sound = None;
            Sound::Failed
        };
        if let Content::Entry(view) = &mut self.content {
            view.set_sound(index, sound);
        }
        self.rebuild();
    }

    /// The sound playing has ended; the stream closes after a while with nothing played.
    fn poll_sound(&mut self) {
        let playing = self.speaker.as_ref().is_some_and(Speaker::playing);
        if let (false, Some((_, index)), None) = (playing, self.sound, &self.sound_task) {
            if let Some(speaker) = &mut self.speaker {
                speaker.stop();
            }
            self.sound = None;
            self.last_heard = Some(Instant::now());
            if let Content::Entry(view) = &mut self.content {
                view.set_sound(index, Sound::Idle);
            }
            self.rebuild();
        }
        let idle = self.sound.is_none()
            && self
                .last_heard
                .is_none_or(|heard| heard.elapsed() > SPEAKER_IDLE);
        if idle || self.speaker.is_none() {
            self.speaker = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), SOUND_TIMER);
            }
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Sound(index) => self.toggle_sound(index),
            Action::Tab(tab) => {
                // The readings change with the tab, so whatever plays belongs to the old one.
                self.stop_sound();
                if self.floor.is_some() {
                    self.reserve = None;
                }
                if let Content::Entry(view) = &mut self.content {
                    view.select_tab(tab);
                    self.restart();
                    self.rebuild();
                    self.reveal_tab();
                }
            }
            Action::Sense(index) => {
                if let Content::Entry(view) = &mut self.content {
                    view.click_sense(index);
                    self.reveal(index);
                    self.animate();
                }
            }
            Action::Suggestion(word) => {
                self.query = word;
                self.submit(false);
            }
            Action::Retry => {
                self.query = self.last_word.clone();
                self.submit(true);
            }
            Action::Verify => {
                if let Content::Failure(failure) = &mut self.content {
                    failure.verify = Verify::Waiting;
                }
                verify::dispatch(verify::Event::Verify);
            }
            Action::AddLanguage => {
                if allowed_settings(LANGUAGE_SETTINGS) {
                    unsafe {
                        ShellExecuteW(
                            None,
                            w!("open"),
                            &HSTRING::from(LANGUAGE_SETTINGS),
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                    }
                }
                self.hide();
            }
            Action::Open(url) => {
                if allowed_link(&url) {
                    unsafe {
                        ShellExecuteW(
                            None,
                            w!("open"),
                            &HSTRING::from(url),
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                    }
                }
            }
        }
    }

    fn key(&mut self, key: u16) {
        self.pin_top();
        let down = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } < 0;
        let (ctrl, shift) = (down(VK_CONTROL), down(VK_SHIFT));
        if ctrl && (key == 0x30 || key == VK_NUMPAD0.0) {
            // Back to 100% (PRD 2.4 “卡片大小”).
            self.set_scale(size::DEFAULT, true);
        } else if key == VK_ESCAPE.0 {
            // Typing over a word gives the word back; otherwise Esc puts the card away.
            let word = match &self.content {
                Content::Entry(_) | Content::Loading => true,
                Content::Failure(failure) => !failure.word.is_empty(),
                Content::Empty => false,
            };
            if self.typing.is_some() && word {
                self.typing = None;
                self.rebuild();
            } else {
                self.hide();
            }
        } else if key == VK_RETURN.0 {
            match self.typing.take() {
                Some(typed) if !typed.trim().is_empty() => {
                    self.query = typed;
                    self.submit(false);
                }
                // Nothing typed yet: nothing to look up.
                Some(typed) => self.typing = Some(typed),
                None => match &mut self.content {
                    Content::Entry(view) => {
                        view.toggle_current();
                        if let Some(index) = view.active {
                            self.reveal(index);
                        }
                        self.animate();
                    }
                    _ => self.submit(false),
                },
            }
        } else if ctrl && key == u16::from(b'V') {
            self.paste();
        } else if ctrl && key == VK_BACK.0 {
            if let Some(typed) = &mut self.typing {
                typed.clear();
                self.rebuild();
            }
        } else if ctrl && key == u16::from(b'P') {
            let next = match &self.content {
                Content::Entry(view) => view.next_sound(),
                _ => None,
            };
            if let Some(index) = next {
                self.stop_sound();
                if let Content::Entry(view) = &self.content {
                    let url = view.sound_url(index).unwrap_or_default().to_owned();
                    self.start_sound(index, url);
                }
                self.rebuild();
            }
        } else if key == VK_TAB.0 {
            // The readings change with the tab, so whatever plays belongs to the old one.
            self.stop_sound();
            if self.floor.is_some() {
                self.reserve = None;
            }
            if let Content::Entry(view) = &mut self.content {
                view.next_tab(shift);
                self.restart();
                self.rebuild();
                self.reveal_tab();
            }
        } else if let Content::Entry(view) = &mut self.content {
            if key == VK_DOWN.0 || key == VK_UP.0 {
                view.move_selection(if key == VK_DOWN.0 { 1 } else { -1 });
            } else if key == VK_RIGHT.0 || key == VK_LEFT.0 {
                view.set_expanded(key == VK_RIGHT.0);
            } else {
                return;
            }
            self.keyboard = true;
            if let Some(index) = view.active {
                self.reveal(index);
            }
            self.animate();
        }
    }

    fn paste(&mut self) {
        let Some(text) = read_clipboard_text() else {
            return;
        };
        let line = text.lines().next().unwrap_or("").trim();
        let typed = self.typing.get_or_insert_with(String::new);
        let room = 100usize.saturating_sub(typed.chars().count());
        typed.extend(line.chars().take(room));
        self.rebuild();
    }

    /// Hiding gives everything back: no render target, no layouts, trimmed working set.
    /// The next show is the lookup card again.
    fn hide(&mut self) {
        // A capture still in flight must not bring the card back.
        if let Some(bridge) = &self.bridge {
            bridge.capture_epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.put_away();
    }

    /// The right-click menu for the point `at` (screen pixels), or for the selected row
    /// when it came from the keyboard. Settings open from the tray only (2026-11-27).
    fn context_menu(&self, at: Option<POINT>) -> Vec<(String, Option<Pick>)> {
        let mut items: Vec<(String, Option<Pick>)> = Vec::new();
        let mut source = None;
        if let Content::Entry(view) = &self.content {
            let word = view.entry.word.clone();
            items.push((format!("复制“{word}”"), Some(Pick::Copy(word))));
            let row = match at {
                None => view.active,
                Some(mut point) => unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut point);
                    let scale = card_px(self.hwnd);
                    match self.frame.hit(
                        point.x as f32 / scale,
                        point.y as f32 / scale,
                        self.scene.glide.pos,
                    ) {
                        Some(Action::Sense(index)) => Some(index),
                        _ => None,
                    }
                },
            };
            if let Some(definition) = row.and_then(|index| view.visible().get(index).copied()) {
                items.push((
                    "复制这条释义".into(),
                    Some(Pick::Copy(sense_text(definition))),
                ));
            }
            source = Some(view.entry.source_url.clone());
        } else if let Content::Failure(failure) = &self.content {
            source = failure.source_url.clone();
        }
        if let Some(url) = source.filter(|url| allowed_link(url)) {
            items.push((String::new(), None));
            items.push(("在 Cambridge 打开".into(), Some(Pick::Open(url))));
        }
        if !items.is_empty() {
            items.push((String::new(), None));
        }
        // A fixed card stays when the focus moves on or another word is selected.
        items.push((
            if self.pinned {
                "取消固定"
            } else {
                "固定卡片"
            }
            .into(),
            Some(Pick::Pin),
        ));
        // Only when it is not at 100%: back to the default size in one go.
        if CARD_PERCENT.load(Ordering::Relaxed) != 100 {
            items.push(("恢复默认大小\tCtrl+0".into(), Some(Pick::DefaultSize)));
        }
        items
    }

    fn pick(&mut self, pick: Pick) {
        match pick {
            Pick::Copy(text) => {
                write_clipboard_text(self.hwnd, &text);
            }
            Pick::Open(url) => self.act(Action::Open(url)),
            Pick::DefaultSize => self.set_scale(size::DEFAULT, true),
            Pick::Pin => {
                self.pinned = !self.pinned;
                // A pinned card stays whatever the reader does elsewhere.
                self.guard = if self.pinned {
                    None
                } else {
                    dismiss_guard::start(self.hwnd, None)
                };
                if let Some(bridge) = &self.bridge {
                    bridge.pinned.store(self.pinned, Ordering::SeqCst);
                }
            }
        }
    }

    /// Every change goes through here and only takes once the file is saved, so what the
    /// card and the tray show is always what the next start will read.
    fn save(&mut self, next: Settings) -> bool {
        let saved = self
            .settings_path
            .as_deref()
            .is_some_and(|path| settings::save(path, &next).is_ok());
        if saved {
            self.settings = next;
        }
        saved
    }

    /// As 0.2.0: whatever a capture in flight would show belongs to the old setting, and
    /// turning it off puts away an unpinned card.
    fn toggle_auto(&mut self) {
        let mut next = self.settings.clone();
        next.enabled = !next.enabled;
        if self.save(next) {
            self.forget_dot();
            if let Some(bridge) = &self.bridge {
                bridge
                    .enabled
                    .store(self.settings.enabled, Ordering::SeqCst);
                bridge.capture_epoch.fetch_add(1, Ordering::SeqCst);
            }
            tray::update(self.hwnd, self.tray_status());
        }
    }

    /// The saved shortcut works, or there is none. Development runs don't capture, so they
    /// have nothing to report either.
    fn hotkey_active(&self) -> bool {
        self.bridge.as_ref().is_none_or(|bridge| {
            let status = bridge.hotkeys.status();
            status.active || status.error.is_none()
        })
    }

    fn tray_status(&self) -> tray::Status<'_> {
        let hotkey = self.settings.lookup_hotkey.as_str();
        tray::Status {
            enabled: self.settings.enabled,
            blocked_hotkey: (!self.hotkey_active() && !hotkey.is_empty()).then_some(hotkey),
        }
    }

    /// Another program may hold the saved shortcut; say so where it can be seen.
    fn report_blocked_hotkey(&self) {
        if let Some(hotkey) = self.tray_status().blocked_hotkey {
            // Windows already names the app above the title (2026-11-27 final design).
            tray::warn(
                self.hwnd,
                self.tray_status(),
                "快捷键不可用",
                &format!(
                    "{} 已被其他程序占用。点这里换一个。",
                    crate::settings_page::spaced(hotkey)
                ),
            );
        }
    }

    /// What the settings page shows of the app.
    fn snapshot(&self) -> panel::Snapshot {
        let hotkey = self.settings.lookup_hotkey.clone();
        panel::Snapshot {
            enabled: self.settings.enabled,
            blocked: !hotkey.is_empty() && !self.hotkey_active(),
            hotkey,
            appearance: self.settings.appearance(),
            shade: match self.choice {
                Appearance::Light => Some(false),
                Appearance::Dark => Some(true),
                Appearance::Auto => None,
            },
        }
    }

    /// 外观 on the settings page: saved, and an open card changes with it.
    fn set_appearance(&mut self, appearance: Appearance) {
        let mut next = self.settings.clone();
        next.theme = appearance.setting().into();
        if self.save(next) && !self.forced {
            self.choice = appearance;
            self.refresh_theme();
            self.rebuild();
            invalidate(self.hwnd);
        }
    }

    /// Registers `text` and saves it as one transaction, as 0.2.0 does: prepared on the
    /// capture thread, saved, then committed; a failed save rolls the registration back.
    /// Empty turns the shortcut off.
    fn apply_hotkey(&mut self, text: String) -> std::result::Result<(), Reason> {
        let parsed = shortcut::parse(&text).map_err(|error| Reason::from_error(&error))?;
        let Some(bridge) = self.bridge.clone() else {
            return Err(Reason::NotSaved);
        };
        let prepared = bridge
            .hotkeys
            .prepare(parsed)
            .map_err(|error| Reason::from_error(&error))?;
        let mut next = self.settings.clone();
        next.lookup_hotkey = text;
        if !self.save(next) {
            // Dropping the prepared registration puts the old shortcut back.
            return Err(Reason::NotSaved);
        }
        let committed = prepared.commit();
        bridge.capture_epoch.fetch_add(1, Ordering::SeqCst);
        // The tooltip stops naming a blocked shortcut once a working one is saved.
        tray::update(self.hwnd, self.tray_status());
        committed.map_err(|error| Reason::from_error(&error))
    }

    /// Reads what is behind the card before it shows: `region` (screen pixels: left, top,
    /// right, bottom) is everywhere it can reach without being dragged, `card` where it opens,
    /// `scale` its pixels per unit. A card already showing would read itself, so it keeps
    /// what it read before, fading that out if it has moved.
    fn look_behind(
        &mut self,
        region: (i32, i32, i32, i32),
        card: (i32, i32, i32, i32),
        scale: f32,
    ) {
        if unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            let mut now = RECT::default();
            let _ = unsafe { GetWindowRect(self.hwnd, &mut now) };
            if (now.left, now.top) != (card.0, card.1) {
                self.behind_fade.target = 0.0;
                self.animate();
            }
            return;
        }
        let cell = (backdrop::CELL * scale).round() as i32;
        self.backdrop = unsafe { grab(region, cell) };
        self.beneath = self
            .backdrop
            .as_ref()
            .map_or_else(Vec::new, |backdrop| backdrop.under(card));
        self.backdrop_dark = backdrop::dark(&self.beneath);
        self.behind_fade = Fade::at(1.0);
        self.refresh_theme();
    }

    fn show(&mut self) {
        self.rise = None;
        self.floor = None;
        let blank = match &self.content {
            Content::Empty => true,
            Content::Failure(failure) => failure.word.is_empty(),
            _ => false,
        };
        if blank && self.typing.is_none() {
            self.typing = Some(String::new());
        }
        self.rebuild();
        self.fit();
        unsafe {
            // Where it was last: it may grow right and down to its largest size from there.
            let mut card = RECT::default();
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetWindowRect(self.hwnd, &mut card).is_ok()
                && GetMonitorInfoW(monitor, &mut info).as_bool()
            {
                let dpi = window_dpi(self.hwnd) as f32 / 96.0;
                let (wide, tall) = largest(dpi);
                let screen = info.rcMonitor;
                let region = (
                    card.left.max(screen.left),
                    card.top.max(screen.top),
                    (card.left + wide).min(screen.right),
                    (card.top + tall).min(screen.bottom),
                );
                let at = (card.left, card.top, card.right, card.bottom);
                self.look_behind(region, at, dpi * card_scale());
            }
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        // Opened from the tray or the shortcut with nothing selected: no source window.
        self.guard = None;
        self.guard = (!self.pinned)
            .then(|| dismiss_guard::start(self.hwnd, None))
            .flatten();
    }

    /// Puts the card beside a selection at `point` (screen pixels) and shows it without
    /// taking the focus, so typing and selecting go on where they were. A pinned card stays.
    fn show_near(&mut self, anchor: Anchor) {
        let point = anchor.point;
        self.rebuild();
        if !self.pinned {
            unsafe {
                // The monitor of what the card goes under: the field or the word when known
                // (the pointer may be on another monitor after a keyboard selection).
                let at = anchor.field.or(anchor.word).map_or(point, |rect| {
                    ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
                });
                let monitor =
                    MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut info).as_bool() {
                    let (mut dpi, mut unused) = (96, 96);
                    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused);
                    let scale = dpi as f32 / 96.0 * card_scale();
                    // Room for the card at its tallest, so a long entry fits where it lands.
                    let (width, height) = (
                        (WIDTH * scale).ceil() as i32,
                        (render::MAX_CARD * scale).ceil() as i32,
                    );
                    let work = info.rcWork;
                    let placed = placement::place(
                        &anchor,
                        (width, height),
                        (work.left, work.top, work.right, work.bottom),
                        scale,
                    );
                    let (x, y) = (placed.x, placed.y);
                    // Above the line, the card grows upwards from its bottom edge until the
                    // reader turns to it (`pin_top`).
                    let rise = placed.above.then_some(y + height);
                    // Everywhere the card can reach without being dragged: right and away from
                    // the word to its largest size, and above the word down to the work
                    // area's bottom too, where it grows once the reader turns to it. Read
                    // before the card moves, so a card already showing knows it has.
                    let (wide, tall) = largest(dpi as f32 / 96.0);
                    let (top, bottom) = match rise {
                        Some(rise) => (rise - tall, work.bottom),
                        None => (y, y + tall),
                    };
                    let screen = info.rcMonitor;
                    let region = (
                        x.max(screen.left),
                        top.max(screen.top),
                        (x + wide).min(screen.right),
                        bottom.min(screen.bottom),
                    );
                    self.look_behind(region, (x, y, x + width, y + height), scale);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    self.floor = None;
                    self.rise = rise;
                    self.reserve();
                }
            }
        }
        self.fit();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            // Back on top of the topmost windows, as hover lookup's windows, the dot and the
            // settings page come up: one shown since the card was made (the Snipping Tool's,
            // 12-01) would otherwise cover it, and a click on a word showed nothing.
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
        note_timing(|| format!("card: shown, on top {}", self.on_top()));
        // The word came from the window in front, which keeps the focus.
        let source = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(source, Some(&mut process)) };
        let source = (process != 0 && process != std::process::id()).then_some(source);
        self.guard = None;
        self.guard = (!self.pinned && !hover_view::active())
            .then(|| dismiss_guard::start(self.hwnd, source))
            .flatten();
    }

    /// For the timing log: no other program's window, shown and not cloaked, lies above the
    /// card and over it.
    fn on_top(&self) -> bool {
        unsafe {
            let mut card = RECT::default();
            if GetWindowRect(self.hwnd, &mut card).is_err() {
                return true;
            }
            let mut above = GetWindow(self.hwnd, GW_HWNDPREV);
            while let Ok(window) = above {
                if window.is_invalid() {
                    break;
                }
                let mut process = 0;
                GetWindowThreadProcessId(window, Some(&mut process));
                let mut cloaked = 0u32;
                let _ = DwmGetWindowAttribute(
                    window,
                    DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut _,
                    size_of::<u32>() as u32,
                );
                let mut rect = RECT::default();
                let mut over = RECT::default();
                if process != std::process::id()
                    && IsWindowVisible(window).as_bool()
                    && cloaked == 0
                    && GetWindowRect(window, &mut rect).is_ok()
                    && IntersectRect(&mut over, &rect, &card).as_bool()
                {
                    return false;
                }
                above = GetWindow(window, GW_HWNDPREV);
            }
            true
        }
    }

    /// Hides without telling the capture thread; `hide` also retires captures in flight.
    fn put_away(&mut self) {
        self.guard = None;
        self.ocr_hint = false;
        hover_view::card(false);
        self.floor = None;
        self.stop_sound();
        // A hidden card plays nothing, so its audio stream closes now.
        self.speaker = None;
        self.stop_animating();
        self.typing = None;
        self.scene = Scene::default();
        // Shown again, the card starts with nothing highlighted, as a new one does.
        if let Content::Entry(view) = &mut self.content {
            view.leave();
        }
        self.mouse = None;
        self.over_sense = false;
        self.rise = None;
        self.target = None;
        self.frame = Frame::default();
        // What was behind it goes with it; the next card reads its own.
        self.backdrop = None;
        self.beneath = Vec::new();
        self.backdrop_dark = None;
        self.behind = Vec::new();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}

impl App {
    /// The typing card at the pointer (right 14, down 22, as a card without a word's place),
    /// taking the keyboard, starting with `typed`.
    fn type_at(&mut self, typed: String) {
        let mut at = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut at);
        }
        self.query.clear();
        self.content = Content::Empty;
        self.typing = Some(typed);
        self.show_near(Anchor::new((at.x, at.y), None));
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
        }
        hover_view::card(true);
    }

    /// The shortcut's own key (without its modifiers), left alone while still down.
    fn held_key(&self) -> Option<u32> {
        shortcut::parse(&self.settings.lookup_hotkey)
            .ok()
            .flatten()
            .map(|hotkey| hotkey.key)
    }

    /// What hover lookup asked for.
    fn hover_acts(&mut self) {
        for act in hover_view::take() {
            match act {
                hover_view::Act::Open(found) => {
                    // Hover lookup acted first: what the shortcut's capture brings goes.
                    self.shortcut.void();
                    let r = found.rect;
                    self.forget_dot();
                    // As hover lookup read it, never through the selection's rule again
                    // (a bug since round 2: `macOS/Windows` said the input was invalid).
                    let words = hover::queries(&found);
                    // The first asked for: digits between letters already letters.
                    self.query = words[0].clone();
                    self.typing = None;
                    self.fetch(false, words.clone());
                    self.hover_words = Some(words);
                    let centre = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                    self.show_near(Anchor {
                        point: centre,
                        word: Some(r),
                        field: None,
                    });
                    hover_view::card(true);
                }
                hover_view::Act::CloseCard => {
                    if !self.pinned && unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
                        self.hide();
                    }
                    // A pinned card stays, but hover lookup goes on as if it had gone.
                    hover_view::card(false);
                }
                hover_view::Act::Type(letter) => {
                    self.shortcut.void();
                    self.ocr_hint = false;
                    self.type_at(letter.to_string());
                }
                hover_view::Act::Exited => {
                    self.shortcut.void();
                    hover_view::exit();
                }
            }
        }
    }

    fn forget_dot(&mut self) {
        if self.dot.take().is_some() {
            dot::hide();
        }
    }

    /// The dot was hovered or pressed: the card opens for its word, as if read with
    /// automatic lookup on (a pinned card takes the new word).
    fn open_dot(&mut self) {
        if let Some((word, anchor)) = self.dot.take() {
            self.query = word;
            self.typing = None;
            self.look_up(false, true);
            self.show_near(anchor);
        }
    }
}

/// What the capture thread asks of the card, run on the window's thread.
impl Card for App {
    /// As 0.2.0: an unpinned card makes way for the new capture. The capture itself is not
    /// retired, so this must not touch the epoch.
    fn capture_started(&mut self, manual: bool) {
        // Another selection, or the shortcut: the dot of the last word goes.
        self.forget_dot();
        // Hover lookup already acted on this press (a card, typing), or it was the press
        // that ended hover lookup: what the card shows stays.
        if !self.shortcut.started(manual) {
            return;
        }
        if !self.pinned && unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            self.put_away();
        }
    }

    fn captured(&mut self, word: &str, anchor: Anchor, _source: SourceApp, manual: bool) {
        match self.shortcut.result(manual, None) {
            hover::Answer::Drop | hover::Answer::Stay => return,
            // A selection after all: the hover pointer fades and its card comes, as ever.
            hover::Answer::ExitAndShow => hover_view::exit_fading(),
            hover::Answer::Show => {}
        }
        // Automatic lookup off (先读, A1): the word waits behind the dot.
        if !manual && !self.settings.enabled {
            // Where the dot's place came from: the word's rectangle, or only the release.
            note_timing(|| {
                match anchor.word {
                Some(r) => format!(
                    "dot: word {}x{} px, release {} from its left, {} from its right, {} below its top",
                    r.right - r.left,
                    r.bottom - r.top,
                    anchor.point.0 - r.left,
                    r.right - anchor.point.0,
                    anchor.point.1 - r.top
                ),
                None => "dot: no word place, by the release".to_string(),
            }
            });
            dot::show(anchor.word, anchor.point, self.choice);
            self.dot = Some((word.to_owned(), anchor));
            return;
        }
        self.forget_dot();
        self.query = word.to_owned();
        self.typing = None;
        self.look_up(false, true);
        self.show_near(anchor);
        if let Some(pressed) = self.pressed_at.take().filter(|_| manual) {
            note_timing(|| format!("card: press->card {:.1} ms", ms(pressed, Instant::now())));
        }
    }

    fn capture_failed(&mut self, code: &str, point: (i32, i32), manual: bool) {
        match self.shortcut.result(manual, Some(code)) {
            // Nothing selected: hover lookup, going since the press, goes on.
            hover::Answer::Drop | hover::Answer::Stay => return,
            // A protected box or an error: out of hover lookup, and its notice.
            hover::Answer::ExitAndShow => hover_view::exit_fading(),
            hover::Answer::Show => {}
        }
        // With automatic lookup off, only words get a dot; nothing read shows nothing.
        if !manual && !self.settings.enabled {
            return;
        }
        // The shortcut with nothing to read, and no hover lookup at the press (no English
        // OCR when last asked): ask again, since it may have been added since.
        if manual && hover::enters(code) && !hover_view::active() {
            self.forget_dot();
            let ready = ocr::available();
            OCR_READY.store(ready, Ordering::SeqCst);
            if ready {
                let card = unsafe { IsWindowVisible(self.hwnd) }.as_bool();
                hover_view::enter(card, self.held_key());
            } else {
                // No English OCR: the typing card at the pointer, saying why.
                self.ocr_hint = true;
                self.type_at(String::new());
            }
            return;
        }
        self.query.clear();
        // Nothing was read, so the word's place is ready for typing one.
        self.typing = Some(String::new());
        self.show_failure(FailureView::capture(code));
        self.show_near(Anchor::new(point, None));
    }

    /// The shortcut went down (round 2): hover lookup starts now, before its capture has
    /// read anything; pressed while hovering, hover lookup ends now.
    fn shortcut_pressed(&mut self, pressed: Instant) {
        let heard = Instant::now();
        match self
            .shortcut
            .pressed(hover_view::active(), OCR_READY.load(Ordering::SeqCst))
        {
            hover::Press::Exit => hover_view::exit(),
            hover::Press::Enter => {
                self.forget_dot();
                let card = unsafe { IsWindowVisible(self.hwnd) }.as_bool();
                if let Some(drawn) = hover_view::enter(card, self.held_key()) {
                    note_timing(|| {
                        format!(
                            "ring: press->app {:.1} ms, app->ring {:.1} ms, total {:.1} ms",
                            ms(pressed, heard),
                            ms(heard, drawn),
                            ms(pressed, drawn)
                        )
                    });
                }
            }
            hover::Press::Wait => {}
        }
        self.pressed_at = Some(pressed);
    }

    fn dismiss(&mut self) {
        self.pinned = false;
        if unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            self.put_away();
        }
    }

    fn capture_unavailable(&mut self) {
        self.capture_down = true;
    }
}

/// Sends the card a frame each time the screen is composed, while anything moves: a timer
/// ticks about 64 times a second whatever the screen does, which drops and doubles frames
/// against a 60 Hz screen and wastes a fast one. The thread exists only while something
/// moves, so a still card costs nothing.
fn pace(hwnd: HWND) {
    if PACING.swap(true, Ordering::SeqCst) {
        return;
    }
    let hwnd = hwnd.0 as isize;
    std::thread::spawn(move || loop {
        while ANIMATING.load(Ordering::SeqCst) {
            unsafe {
                // Without composition there is no clock to follow; 60 a second will do.
                if DwmFlush().is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
                if !FRAME_QUEUED.swap(true, Ordering::SeqCst) {
                    let _ =
                        PostMessageW(Some(HWND(hwnd as *mut _)), WM_FRAME, WPARAM(0), LPARAM(0));
                }
            }
        }
        PACING.store(false, Ordering::SeqCst);
        // Something may have started moving again just as this one stopped.
        if !ANIMATING.load(Ordering::SeqCst) || PACING.swap(true, Ordering::SeqCst) {
            break;
        }
    });
}

/// Shows the third-party notices in the default text editor. They are too long for the
/// card, so they go to a file in the temporary folder, rewritten each time.
pub(crate) fn open_licenses() {
    let path = std::env::temp_dir().join("WordSide-THIRD-PARTY-LICENSES.txt");
    if std::fs::write(&path, crate::cli::licenses()).is_ok() {
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(path.as_os_str()),
                None,
                None,
                SW_SHOWNORMAL,
            );
        }
    }
}

/// What a right-click menu item does; the text is taken when the menu opens.
#[derive(Clone)]
enum Pick {
    Copy(String),
    Open(String),
    Pin,
    DefaultSize,
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let written = (|| {
            EmptyClipboard().ok()?;
            let global = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
            let data = GlobalLock(global) as *mut u16;
            if data.is_null() {
                let _ = GlobalFree(Some(global));
                return None;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), data, wide.len());
            let _ = GlobalUnlock(global);
            // On success the clipboard owns the memory.
            if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(global.0))).is_err() {
                let _ = GlobalFree(Some(global));
                return None;
            }
            Some(())
        })();
        let _ = CloseClipboard();
        written.is_some()
    }
}

fn read_clipboard_text() -> Option<String> {
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let global = HGLOBAL(handle.0);
            let data = GlobalLock(global) as *const u16;
            if data.is_null() {
                return None;
            }
            let length = (0..4096).take_while(|&i| *data.add(i) != 0).count();
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(data, length));
            let _ = GlobalUnlock(global);
            Some(text)
        })();
        let _ = CloseClipboard();
        text
    }
}

/// Returns false when a message arrives while the app is already borrowed.
/// The settings page's copy of the app, taken and let go.
fn app_snapshot() -> Option<panel::Snapshot> {
    let mut snap = None;
    with_app(|app| snap = Some(app.snapshot()));
    snap
}

/// A change made on the settings page. Runs with the page let go; the app is borrowed only
/// while it changes, and the page hears back after.
pub(crate) fn panel_change(change: PageChange) {
    match change {
        PageChange::Nothing | PageChange::Close => {}
        PageChange::Licenses => open_licenses(),
        PageChange::ToggleAuto => {
            update_and_fit(|app| app.toggle_auto());
        }
        PageChange::Appearance(appearance) => {
            update_and_fit(|app| app.set_appearance(appearance));
        }
        PageChange::Apply(text) => {
            let mut result = Err(Reason::NotSaved);
            with_app(|app| result = app.apply_hotkey(text.clone()));
            if let Some(snap) = app_snapshot() {
                panel::applied(&text, result, snap);
            }
            return;
        }
    }
    if let Some(snap) = app_snapshot() {
        panel::sync(snap);
    }
}

fn with_app(run: impl FnOnce(&mut App)) -> bool {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut app) => {
            if let Some(app) = app.as_mut() {
                run(app);
            }
            true
        }
        Err(_) => false,
    })
}

fn scaled_point(hwnd: HWND, lparam: LPARAM) -> (f32, f32) {
    let scale = card_px(hwnd);
    let x = (lparam.0 & 0xffff) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
    (x / scale, y / scale)
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Layout changes may resize the window, and resizing re-enters this procedure, so the
/// resize runs after the state update has released the app.
fn update_and_fit(run: impl FnOnce(&mut App)) {
    with_app(run);
    with_app(|app| app.fit());
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                with_app(|app| {
                    let _ = app.paint();
                });
                LRESULT(0)
            }
            WM_SIZE => {
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let bounds = &*(lparam.0 as *const RECT);
                with_app(|app| {
                    let dpi = (wparam.0 & 0xffff) as f32 * card_scale();
                    if let Some(target) = &app.target {
                        target.SetDpi(dpi, dpi);
                    }
                });
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                with_app(|app| app.fit());
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            // Dragged by its search bar: it stays where it is put.
            // Dragged off what it was measured on, the fill evens out. Not on entering the move
            // loop: a plain click on the head enters it too, without moving the card.
            WM_MOVING => {
                with_app(|app| {
                    if app.behind_fade.target != 0.0 {
                        app.behind_fade.target = 0.0;
                        app.animate();
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_ENTERSIZEMOVE => {
                with_app(|app| {
                    app.rise = None;
                    app.floor = None;
                    app.reserve();
                    app.apply_floor();
                });
                LRESULT(0)
            }
            WM_NCHITTEST => {
                let mut point = POINT {
                    x: (lparam.0 & 0xffff) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut point);
                let scale = card_px(hwnd);
                let (x, y) = (point.x as f32 / scale, point.y as f32 / scale);
                let mut over_action = false;
                let mut head = 0.0;
                with_app(|app| {
                    over_action = app.frame.hit(x, y, app.scene.glide.pos).is_some()
                        || grip_at(x, y, app.frame.height()).is_some();
                    head = app.frame.head_height();
                });
                // Dragged by its head, around the word: it stays where it is put.
                let drag = y < head && !over_action;
                LRESULT(if drag {
                    HTCAPTION as isize
                } else {
                    HTCLIENT as isize
                })
            }
            WM_SETCURSOR => {
                let mut point = POINT::default();
                let _ = GetCursorPos(&mut point);
                let _ = ScreenToClient(hwnd, &mut point);
                let scale = card_px(hwnd);
                let (x, y) = (point.x as f32 / scale, point.y as f32 / scale);
                let mut over_action = false;
                let mut grip = None;
                with_app(|app| {
                    over_action = app.frame.clickable(x, y, app.scene.glide.pos);
                    grip = app
                        .size_drag
                        .map(|drag| drag.grip)
                        .or_else(|| grip_at(x, y, app.frame.height()));
                    // A card that grows upwards only resizes sideways.
                    if app.rise.is_some() {
                        grip = grip.map(|_| Grip::Edge);
                    }
                });
                let cursor = match grip {
                    Some(Grip::Corner) => IDC_SIZENWSE,
                    Some(Grip::Edge) => IDC_SIZEWE,
                    None if over_action => IDC_HAND,
                    None => IDC_ARROW,
                };
                if let Ok(cursor) = LoadCursorW(None, cursor) {
                    SetCursor(Some(cursor));
                }
                LRESULT(1)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = scaled_point(hwnd, lparam);
                // The right edge and the bottom-right corner resize the card; a double-click
                // there puts it back to 100% (PRD 2.4 “卡片大小”).
                let mut resizing = false;
                update_and_fit(|app| {
                    let Some(grip) = grip_at(x, y, app.frame.height()) else {
                        return;
                    };
                    resizing = true;
                    let quick = std::time::Duration::from_millis(GetDoubleClickTime() as u64);
                    if app
                        .grip_press
                        .take()
                        .is_some_and(|(_, at)| at.elapsed() <= quick)
                    {
                        app.set_scale(size::DEFAULT, true);
                        return;
                    }
                    app.grip_press = Some((grip, Instant::now()));
                    let mut at = POINT::default();
                    let _ = GetCursorPos(&mut at);
                    let mut bounds = RECT::default();
                    let _ = GetWindowRect(app.hwnd, &mut bounds);
                    app.size_drag = Some(SizeDrag {
                        grip,
                        from: (at.x, at.y),
                        scale: card_scale(),
                        card: (
                            (bounds.right - bounds.left) as f32,
                            (bounds.bottom - bounds.top) as f32,
                        ),
                    });
                    app.set_scale(card_scale(), false);
                });
                if resizing {
                    SetCapture(hwnd);
                    return LRESULT(0);
                }
                // On a strip that scrolls, a drag scrolls it and only a click picks a tab
                // or plays a reading.
                let mut pressed = false;
                with_app(|app| {
                    if let Some(strip) = app.frame.scrolling_strip_at(x, y) {
                        app.strip_press = Some((strip, x, app.strip_scroll(strip), false));
                        pressed = true;
                    }
                });
                if pressed {
                    SetCapture(hwnd);
                    return LRESULT(0);
                }
                update_and_fit(|app| {
                    if let Some(action) = app.frame.hit(x, y, app.scene.glide.pos) {
                        app.act(action);
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let mut resized = false;
                update_and_fit(|app| {
                    if app.size_drag.take().is_some() {
                        resized = true;
                        app.set_scale(card_scale(), true);
                    }
                });
                if resized {
                    let _ = ReleaseCapture();
                    invalidate(hwnd);
                    return LRESULT(0);
                }
                let (x, y) = scaled_point(hwnd, lparam);
                let mut press = None;
                with_app(|app| press = app.strip_press.take());
                if let Some((_, _, _, dragged)) = press {
                    let _ = ReleaseCapture();
                    if !dragged {
                        update_and_fit(|app| {
                            if let Some(action) = app.frame.hit(x, y, app.scene.glide.pos) {
                                app.act(action);
                            }
                        });
                    }
                    invalidate(hwnd);
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                update_and_fit(|app| {
                    app.strip_press = None;
                    // Capture taken away mid-drag: keep the size it got to.
                    if app.size_drag.take().is_some() {
                        app.set_scale(card_scale(), true);
                    }
                });
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let mut sizing = false;
                update_and_fit(|app| {
                    let Some(drag) = app.size_drag else {
                        return;
                    };
                    sizing = true;
                    let mut at = POINT::default();
                    let _ = GetCursorPos(&mut at);
                    let moved = ((at.x - drag.from.0) as f32, (at.y - drag.from.1) as f32);
                    let scale = size::drag(
                        drag.scale,
                        moved,
                        drag.card,
                        drag.grip == Grip::Corner,
                        app.rise.is_some(),
                    );
                    if (scale - card_scale()).abs() > 1e-4 {
                        app.set_scale(scale, false);
                    }
                });
                if sizing {
                    invalidate(hwnd);
                    return LRESULT(0);
                }
                let point = scaled_point(hwnd, lparam);
                let mut dragging = false;
                with_app(|app| {
                    let Some((strip, x, from, dragged)) = app.strip_press else {
                        return;
                    };
                    dragging = true;
                    let dx = point.0 - x;
                    if dragged || dx.abs() > 4.0 {
                        app.strip_press = Some((strip, x, from, true));
                        app.scroll_strip(strip, from - dx);
                    }
                });
                if dragging {
                    invalidate(hwnd);
                    return LRESULT(0);
                }
                let mut entered = false;
                with_app(|app| {
                    entered = app.mouse.is_none();
                    // Windows also sends this when the card changes under a still mouse.
                    if app.mouse == Some(point) {
                        return;
                    }
                    app.mouse = Some(point);
                    app.keyboard = false;
                    app.follow_mouse();
                    app.pin_top();
                });
                if entered {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut track);
                }
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                update_and_fit(|app| {
                    app.mouse = None;
                    if app.over_sense {
                        app.over_sense = false;
                        if let Content::Entry(view) = &mut app.content {
                            view.leave();
                        }
                        app.animate();
                    }
                });
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == HOTKEY_CHECK_TIMER => {
                let _ = KillTimer(Some(hwnd), HOTKEY_CHECK_TIMER);
                with_app(|app| {
                    tray::update(app.hwnd, app.tray_status());
                    app.report_blocked_hotkey();
                });
                // The capture thread has set up its hooks and UI Automation by now; hand back
                // what that touched, as the trim at start-up did for the window.
                if !IsWindowVisible(hwnd).as_bool() {
                    let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == SOUND_TIMER => {
                update_and_fit(|app| app.poll_sound());
                LRESULT(0)
            }
            hover_view::WM_HOVER => {
                update_and_fit(|app| app.hover_acts());
                invalidate(hwnd);
                LRESULT(0)
            }
            // Locking, switching user or sleeping ends hover lookup.
            0x02B1 /* WM_WTSSESSION_CHANGE */ if matches!(wparam.0, 2 | 4 | 7) => {
                with_app(|app| app.shortcut.void());
                hover_view::exit();
                LRESULT(0)
            }
            0x0218 /* WM_POWERBROADCAST */ if wparam.0 == 4 /* PBT_APMSUSPEND */ => {
                with_app(|app| app.shortcut.void());
                hover_view::exit();
                LRESULT(1)
            }
            dot::WM_DOT => {
                update_and_fit(|app| app.open_dot());
                LRESULT(0)
            }
            dismiss_guard::WM_GUARD => {
                with_app(|app| {
                    if !app.pinned && IsWindowVisible(app.hwnd).as_bool() {
                        app.hide();
                    }
                });
                LRESULT(0)
            }
            WM_FRAME => {
                FRAME_QUEUED.store(false, Ordering::SeqCst);
                update_and_fit(|app| {
                    if app.clock.is_some() && !app.tick() {
                        app.stop_animating();
                    }
                });
                // Drawn now rather than when the queue runs dry, so it lands on this frame.
                invalidate(hwnd);
                let _ = UpdateWindow(hwnd);
                LRESULT(0)
            }
            // Over a strip that doesn't all fit, the wheel and a touchpad's sideways swipe
            // scroll it; elsewhere the wheel scrolls the senses.
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let notches = ((wparam.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                // Ctrl+wheel resizes the card, a 5% step a notch (PRD 2.4 “卡片大小”).
                const MK_CONTROL: usize = 0x0008;
                if msg == WM_MOUSEWHEEL && wparam.0 & MK_CONTROL != 0 {
                    update_and_fit(|app| {
                        app.zoom_notches += notches;
                        let steps = app.zoom_notches.trunc();
                        if steps != 0.0 {
                            app.zoom_notches -= steps;
                            app.set_scale(size::wheel(card_scale(), steps as i32), true);
                        }
                    });
                    invalidate(hwnd);
                    return LRESULT(0);
                }
                with_app(|app| {
                    let delta = notches * 48.0;
                    let strip = app
                        .mouse
                        .and_then(|(x, y)| app.frame.scrolling_strip_at(x, y));
                    if let Some(strip) = strip {
                        let step = if msg == WM_MOUSEHWHEEL { delta } else { -delta };
                        app.scroll_strip(strip, app.strip_scroll(strip) + step);
                    } else if msg == WM_MOUSEWHEEL {
                        // A card with nothing to scroll and no senses doesn't light up.
                        let max = app.frame.max_scroll();
                        if max > 0.0 || app.frame.senses() > 0 {
                            app.scene.wheel(-notches * NOTCH, max);
                            app.animate();
                        }
                    }
                });
                invalidate(hwnd);
                LRESULT(0)
            }
            // Typing takes the word's place; Enter looks it up.
            WM_CHAR => {
                let c = char::from_u32(wparam.0 as u32).unwrap_or('\0');
                update_and_fit(|app| {
                    app.pin_top();
                    if c == '\u{8}' {
                        let Some(typed) = &mut app.typing else {
                            return;
                        };
                        typed.pop();
                    } else if !c.is_control() {
                        let typed = app.typing.get_or_insert_with(String::new);
                        if typed.chars().count() >= 100 {
                            return;
                        }
                        typed.push(c);
                    } else {
                        return;
                    }
                    app.rebuild();
                });
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let key = wparam.0 as u16;
                update_and_fit(|app| app.key(key));
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_CONTEXTMENU => {
                // From the keyboard (menu key, Shift+F10) lparam is -1: use the selected row,
                // and open the menu under the input row.
                let keyboard = lparam.0 as i32 == -1;
                let at = if keyboard {
                    let mut corner = POINT { x: 24, y: 60 };
                    let _ = ClientToScreen(hwnd, &mut corner);
                    corner
                } else {
                    POINT {
                        x: (lparam.0 & 0xffff) as i16 as i32,
                        y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
                    }
                };
                let mut entries = Vec::new();
                with_app(|app| entries = app.context_menu((!keyboard).then_some(at)));
                if entries.is_empty() {
                    return LRESULT(0);
                }
                let items: Vec<menu::Item> = entries
                    .iter()
                    .map(|(label, pick)| match pick {
                        Some(_) => menu::Item::command(label),
                        None => menu::Item::Separator,
                    })
                    .collect();
                // The menu runs its own message loop, so the app is not borrowed here.
                if let Some(pick) =
                    menu::popup(hwnd, &items, at).and_then(|index| entries[index].1.clone())
                {
                    update_and_fit(|app| app.pick(pick));
                }
                LRESULT(0)
            }
            WM_ACTIVATE => {
                if wparam.0 & 0xffff == WA_INACTIVE as usize {
                    with_app(|app| {
                        if !app.pinned && !flag("--stay") {
                            app.hide();
                        }
                    });
                }
                LRESULT(0)
            }
            WM_CAPTURE => {
                let jobs = std::mem::take(&mut *JOBS.lock().unwrap());
                for job in jobs {
                    update_and_fit(|app| job(app));
                }
                LRESULT(0)
            }
            WM_SHOW => {
                with_app(|app| app.show());
                LRESULT(0)
            }
            // Version 4 of the tray (`tray::add`): the event is in the low word of `lparam`, the
            // icon's place in `wparam`. A click or Enter on the icon opens or closes the
            // settings page; the right button or the menu key shows the menu, only 退出.
            WM_TRAY => {
                let at = POINT {
                    x: (wparam.0 & 0xffff) as i16 as i32,
                    y: ((wparam.0 >> 16) & 0xffff) as i16 as i32,
                };
                match (lparam.0 as u32) & 0xffff {
                    tray::NIN_SELECT | tray::NIN_KEYSELECT => {
                        if let Some(snap) = app_snapshot() {
                            panel::tray_click(snap, at);
                        }
                    }
                    // The blocked-shortcut notification: straight into recording a new one.
                    tray::NIN_BALLOONUSERCLICK => {
                        if let Some(snap) = app_snapshot() {
                            panel::open(snap, true, menu::cursor());
                        }
                    }
                    WM_CONTEXTMENU => {
                        panel::close();
                        // The menu runs its own message loop, so the app is not borrowed here.
                        if tray::menu(hwnd, at) == Some(tray::Command::Quit) {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            _ if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                with_app(|app| {
                    tray::add(hwnd, app.tray_status());
                });
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                update_and_fit(|app| {
                    app.refresh_theme();
                    app.rebuild();
                    // The taskbar may have switched between light and dark.
                    tray::update(app.hwnd, app.tray_status());
                });
                if let Some(snap) = app_snapshot() {
                    panel::sync(snap);
                }
                LRESULT(0)
            }
            WM_RESULT => {
                update_and_fit(|app| app.receive());
                LRESULT(0)
            }
            verify::WM_VERIFY => {
                if wparam.0 == 1 {
                    update_and_fit(|app| app.verified());
                } else {
                    // Only the state changes (the button looks the same), and the card may
                    // be hidden: nothing to lay out or resize.
                    with_app(|app| app.verify_ended());
                }
                LRESULT(0)
            }
            WM_CLIP => {
                update_and_fit(|app| app.receive_clip());
                LRESULT(0)
            }
            WM_DESTROY => {
                hover_view::destroy();
                dot::destroy();
                panel::destroy();
                tray::remove(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// `--payload` and `--parse` show saved data, for development without a network.
fn initial_content() -> Content {
    if let Some(path) = option("--parse") {
        let html = std::fs::read_to_string(path).unwrap_or_default();
        let payload = match dictionary::parser::parse_page(&html) {
            Ok(entry) => json!({"entry":entry}),
            Err(reason) => {
                json!({"entry":null,"apiError":reason.message,"apiStatus":reason.status,"apiCode":reason.code})
            }
        };
        return content_from(&payload);
    }
    if let Some(path) = option("--payload") {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        return content_from(&serde_json::from_str(&text).unwrap_or(json!({})));
    }
    Content::Empty
}

fn content_from(payload: &serde_json::Value) -> Content {
    let word = payload["entry"]["word"].as_str().unwrap_or("").to_owned();
    match read_api_entry(payload, &word, "en-cn") {
        Ok(entry) => Content::Entry(Box::new(EntryView::new(entry))),
        Err(error) => Content::Failure(failure_view(&error, &word)),
    }
}

/// A failed lookup's view; a blocked one offers verification when WebView2 can run it.
fn failure_view(error: &crate::entry::LookupError, word: &str) -> FailureView {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    let mut failure = FailureView::from_error(error, word);
    failure.offer_verify(*AVAILABLE.get_or_init(verify::available));
    failure
}

enum Instance {
    /// This copy runs; the event is signalled whenever the app is launched again.
    First(HANDLE),
    /// Another copy runs and has been asked to show the card.
    Again,
    /// A development run, which may sit beside the real app.
    Development,
}

/// A named event rather than a window search, which fails across sandboxes and desktops.
fn claim_instance() -> Instance {
    unsafe {
        let Ok(event) = CreateEventW(None, false, false, INSTANCE) else {
            return Instance::Development;
        };
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return Instance::First(event);
        }
        // This launch came from the user, so it may hand the foreground to the running copy.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetEvent(event);
        Instance::Again
    }
}

/// Waits on the event for the life of the process and asks the window to show the card.
fn wait_for_launches(event: HANDLE, hwnd: HWND) {
    let (event, hwnd) = (event.0 as isize, hwnd.0 as isize);
    std::thread::spawn(move || loop {
        unsafe {
            if WaitForSingleObject(HANDLE(event as *mut _), INFINITE) != WAIT_OBJECT_0 {
                break;
            }
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_SHOW, WPARAM(0), LPARAM(0));
        }
    });
}

pub fn run() -> Result<()> {
    let start = Instant::now();
    // `--export-icon <file.ico>` writes the app icon that the build puts into the exe.
    if let Some(path) = option("--export-icon") {
        return crate::icon::export(std::path::Path::new(&path));
    }
    // Development runs show saved data and may sit beside the real app.
    let development = [
        "--payload",
        "--parse",
        "--first-paint",
        "--settings",
        "--dot",
        "--hover",
    ]
    .into_iter()
    .any(flag);
    let launch = if development {
        Instance::Development
    } else {
        claim_instance()
    };
    if let Instance::Again = launch {
        return Ok(());
    }
    // A hover cut short (the process killed) leaves the system pointer blank: put the
    // user's own back now, and on a panic, which aborts without running destructors.
    hover_view::restore_cursors();
    // Windows' OCR keeps objects that belong to the multithreaded apartment, which ends with
    // the last thread in it; a later ask then used a gone object and crashed (2026-11-30,
    // access violation in `--hover` after a thread that had asked had ended). The apartment
    // now lasts as long as the process.
    let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hover_view::restore_cursors();
        previous(info);
    }));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = CLASS;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("WordSide"),
            WS_POPUP,
            GetSystemMetrics(SM_CXSCREEN) / 3,
            GetSystemMetrics(SM_CYSCREEN) / 10,
            400,
            120,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // The box only takes English, and an active IME would swallow Enter as VK_PROCESSKEY.
        let _ = ImmAssociateContext(hwnd, HIMC::default());
        // From here a blocked lookup may start the verification browser (verify.rs).
        verify::init(hwnd.0 as isize);
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as _,
            size_of_val(&corner) as u32,
        );
        let glass = enable_glass(hwnd);
        let settings_path = settings::path();
        let preferences = settings_path
            .as_deref()
            .map(settings::load)
            .unwrap_or_default();
        // Development runs show saved data and must not answer selections next to the app.
        let bridge = (!development).then(|| {
            let status_file = settings_path
                .as_deref()
                .and_then(|path| path.parent())
                .map(|folder| folder.join("capture-status.json"))
                .unwrap_or_else(|| std::env::temp_dir().join("wordside-capture-status.json"));
            let bridge = bridge_for(hwnd, &preferences, status_file);
            capture::start(bridge.clone(), preferences.lookup_hotkey.clone());
            bridge
        });
        TASKBAR_CREATED.store(tray::taskbar_created(), Ordering::Relaxed);
        if let Instance::First(event) = launch {
            wait_for_launches(event, hwnd);
        }
        // 外观 on the settings page (`theme`, 0.3.x's field): 自动 follows what is behind the
        // card (`refresh_theme`). Development runs can force one without saving it.
        let forced = flag("--light") || flag("--dark");
        let choice = if flag("--light") {
            Appearance::Light
        } else if flag("--dark") {
            Appearance::Dark
        } else {
            preferences.appearance()
        };
        // `--scale 80` shows a development run at another size without saving it.
        let scale = option("--scale")
            .and_then(|value| value.parse::<f32>().ok())
            .map_or(preferences.card_scale, |percent| {
                size::settle(percent / 100.0)
            });
        CARD_PERCENT.store((scale * 100.0).round() as u32, Ordering::Relaxed);
        let content = initial_content();
        // A saved entry reads as if it had just been looked up, word in the box.
        let query = match &content {
            Content::Entry(view) => view.entry.query.clone(),
            _ => String::new(),
        };
        let mut app = App {
            hwnd,
            d2d: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
            dwrite: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
            target: None,
            text_params: None,
            frame: Frame::default(),
            content,
            query,
            typing: None,
            scene: Scene::default(),
            clock: None,
            resize: None,
            guard: None,
            loading_since: Instant::now(),
            mouse: None,
            over_sense: false,
            keyboard: false,
            strip_press: None,
            pinned: false,
            choice,
            forced,
            dot: None,
            ocr_hint: false,
            shortcut: hover::Shortcut::default(),
            hover_words: None,
            pressed_at: None,
            dark: true,
            glass,
            serial: 0,
            last_word: String::new(),
            task: None,
            sound: None,
            sound_serial: 0,
            sound_task: None,
            speaker: None,
            last_heard: None,
            clips: HashMap::new(),
            settings: preferences,
            settings_path,
            bridge,
            capture_down: false,
            rise: None,
            report_paint: flag("--first-paint").then_some(start),
            size_drag: None,
            grip_press: None,
            zoom_notches: 0.0,
            badge: None,
            floor: None,
            reserve: None,
            backdrop: None,
            beneath: Vec::new(),
            backdrop_dark: None,
            behind: Vec::new(),
            glow_colour: None,
            behind_fade: Fade::at(1.0),
        };
        app.refresh_theme();
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        panel::create()?;
        dot::create(hwnd)?;
        hover_view::create(hwnd)?;
        // Asked off the window's thread. Not in development runs, which never capture: there
        // `--hover` reads on the window's thread at once, and the two first asks of Windows'
        // OCR at the same moment were seen to block each other (2026-11-30).
        // Asked once at start, off the window's thread (about 3 ms here).
        std::thread::spawn(|| OCR_READY.store(ocr::available(), Ordering::SeqCst));
        let _ = windows::Win32::System::RemoteDesktop::WTSRegisterSessionNotification(hwnd, 0);
        with_app(|app| {
            tray::add(app.hwnd, app.tray_status());
            // The capture thread registers the shortcut; look a moment later.
            let _ = SetTimer(Some(app.hwnd), HOTKEY_CHECK_TIMER, 1500, None);
        });
        // A normal start waits in the tray; the shortcut, the tray or another launch shows
        // the card. Development runs show their data right away.
        if flag("--hover") {
            hover_view::demo();
        } else if flag("--dot") {
            // `--dot` (development): the dot after a word ending 450 × 350 px in from the
            // screen's bottom-right corner, as a selection shows it with automatic lookup off.
            // It opens nothing.
            let at = POINT {
                x: GetSystemMetrics(SM_CXSCREEN) - 450,
                y: GetSystemMetrics(SM_CYSCREEN) - 350,
            };
            let word = capture::ScreenRect {
                left: at.x - 80,
                top: at.y - 20,
                right: at.x,
                bottom: at.y,
            };
            let mut choice = Appearance::Auto;
            with_app(|app| choice = app.choice);
            dot::show(Some(word), (at.x, at.y), choice);
        } else if flag("--settings") {
            // `--settings` (development): the settings page, as a tray click opens it.
            if let Some(snap) = app_snapshot() {
                panel::open(snap, flag("--recording"), menu::cursor());
            }
        } else if development {
            with_app(|app| app.show());
            // `--above`: the sample card behaves as one that opened above a word, growing
            // upwards from the word's line, to check `pin_top` without a selection. The line
            // sits at the bottom of the work area, or `--room` DIP above it.
            if flag("--above") {
                with_app(|app| {
                    let px = card_px(app.hwnd);
                    let room = option("--room").and_then(|value| value.parse::<f32>().ok());
                    if let Some(bottom) = work_bottom(app.hwnd) {
                        let line = 2.0 * placement::HALF_LINE + room.unwrap_or(0.0);
                        app.rise = Some(bottom - ((line + placement::GAP) * px).round() as i32);
                        app.reserve();
                        app.fit();
                    }
                });
            }
        } else {
            // Waiting in the tray from the start: hand back what starting up touched, as
            // hiding the card would.
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).into() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        // `--first-paint` quits without destroying the window; don't leave a dead icon behind.
        tray::remove(hwnd);
    }
    Ok(())
}
