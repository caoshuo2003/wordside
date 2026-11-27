//! The settings page's rules, apart from its window (PRD 6.1 `settings_page.rs`, the
//! 2026-11-27 settings page final design). Four controls in this order: auto lookup, the
//! shortcut, the appearance and the licenses. The shortcut row is either at rest (the
//! shortcut or 未设置), recording, or showing why the last try didn't take; the page is the
//! same height in every one of them, so only the row's words change.
use crate::settings::Appearance;

/// Widest the shortcut's value may be, in DIPs: 280 − 2 × 10 page padding − 2 × 12 row
/// padding − the 15 px label “快捷键” (45) − 12 between.
pub const VALUE_WIDTH: f32 = 179.0;
/// Between a struck-out combination and its reason.
pub const REASON_GAP: f32 = 6.0;
/// The panel's distance from the taskbar and from the screen's edge, in DIPs.
pub const MARGIN: f32 = 12.0;
/// A tray click this soon after the page hid for losing focus is the click that hid it.
pub const TRAY_GRACE_MS: u64 = 400;
/// Enter on the tray icon can arrive twice; a second one this soon after opening is it.
pub const TRAY_REPEAT_MS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Auto,
    Hotkey,
    Appearance,
    Licenses,
}

pub const CONTROLS: [Control; 4] = [
    Control::Auto,
    Control::Hotkey,
    Control::Appearance,
    Control::Licenses,
];

/// Why a new shortcut didn't take. A stuck shortcut service or an unconfirmed save is rare
/// enough to count as 没存上 (maintainer, 2026-11-27).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Taken,
    NotSaved,
    NeedsModifier,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Self::Taken => "已被占用",
            Self::NotSaved => "没存上",
            Self::NeedsModifier => "要带 Ctrl 或 Alt",
        }
    }

    /// Reads an error from `shortcut::parse` or the hotkey thread without showing it raw.
    pub fn from_error(error: &str) -> Self {
        if error.contains("占用") {
            Self::Taken
        } else if ["修饰键重复", "只能包含", "请使用 Ctrl", "需包含 Ctrl"]
            .iter()
            .any(|part| error.contains(part))
        {
            Self::NeedsModifier
        } else {
            Self::NotSaved
        }
    }
}

/// What the shortcut row shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// The saved shortcut.
    Idle,
    /// No shortcut: 未设置.
    Unset,
    /// Waiting for a combination. `back_blocked`: Esc returns to the shortcut that was taken
    /// at start rather than to the plain shortcut. `why` is shown while it keeps waiting.
    Recording {
        back_blocked: bool,
        why: Option<Reason>,
    },
    /// `tried` struck out with the reason; the old shortcut still works.
    Failed { tried: String, why: Reason },
}

/// A key on the page while not recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKey {
    Up,
    Down,
    Tab,
    BackTab,
    Left,
    Right,
    Enter,
    Space,
    Escape,
}

/// A key while recording, already judged by [`press`].
#[derive(Debug, Clone, PartialEq)]
pub enum Press {
    Escape,
    Backspace,
    /// A valid shortcut, as the settings file writes it.
    Combo(String),
    /// Neither Ctrl nor Alt held.
    NeedsModifier,
    /// Only modifiers so far, or a key a shortcut can't use: keep waiting quietly.
    Ignore,
}

/// What the page asks the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum PageChange {
    Nothing,
    Close,
    ToggleAuto,
    Appearance(Appearance),
    Licenses,
    /// Register and save this shortcut; empty turns it off. Answer with [`Page::applied`].
    Apply(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub focus: Control,
    /// The focus frame shows only once the keyboard has been used.
    pub keyboard: bool,
    pub row: Row,
}

/// The row at rest: the shortcut taken at start stays struck out until it is replaced.
pub fn rest(hotkey: &str, blocked: bool) -> Row {
    if hotkey.is_empty() {
        Row::Unset
    } else if blocked {
        Row::Failed {
            tried: hotkey.into(),
            why: Reason::Taken,
        }
    } else {
        Row::Idle
    }
}

fn recording(back_blocked: bool) -> Row {
    Row::Recording {
        back_blocked,
        why: None,
    }
}

impl Page {
    pub fn open(hotkey: &str, blocked: bool) -> Self {
        Self {
            focus: Control::Auto,
            keyboard: false,
            row: rest(hotkey, blocked),
        }
    }

    /// From the notification: straight into recording.
    pub fn open_recording(hotkey: &str, blocked: bool) -> Self {
        Self {
            focus: Control::Hotkey,
            keyboard: false,
            row: recording(blocked && !hotkey.is_empty()),
        }
    }

    pub fn recording(&self) -> bool {
        matches!(self.row, Row::Recording { .. })
    }

    pub fn key(&mut self, key: PageKey, appearance: Appearance, blocked: bool) -> PageChange {
        self.keyboard = true;
        let at = CONTROLS.iter().position(|&c| c == self.focus).unwrap_or(0);
        let step = |by: usize| CONTROLS[(at + by) % CONTROLS.len()];
        match key {
            PageKey::Down | PageKey::Tab => self.focus = step(1),
            PageKey::Up | PageKey::BackTab => self.focus = step(CONTROLS.len() - 1),
            PageKey::Escape => return PageChange::Close,
            PageKey::Left | PageKey::Right if self.focus == Control::Appearance => {
                let i = Appearance::ALL
                    .iter()
                    .position(|&a| a == appearance)
                    .unwrap_or(2);
                let next = match key {
                    PageKey::Left => i.checked_sub(1),
                    _ => Some(i + 1).filter(|&n| n < Appearance::ALL.len()),
                };
                return next.map_or(PageChange::Nothing, |n| {
                    PageChange::Appearance(Appearance::ALL[n])
                });
            }
            PageKey::Left | PageKey::Right => {}
            PageKey::Enter | PageKey::Space => match self.focus {
                Control::Auto => return PageChange::ToggleAuto,
                Control::Hotkey => self.row = recording(blocked),
                Control::Appearance => {}
                Control::Licenses => return PageChange::Licenses,
            },
        }
        PageChange::Nothing
    }

    pub fn click(&mut self, control: Control, hotkey: &str, blocked: bool) -> PageChange {
        self.focus = control;
        self.keyboard = false;
        match control {
            Control::Auto => PageChange::ToggleAuto,
            Control::Hotkey => {
                self.row = match self.row {
                    Row::Recording { back_blocked, .. } => rest(hotkey, back_blocked && blocked),
                    _ => recording(blocked && !hotkey.is_empty()),
                };
                PageChange::Nothing
            }
            Control::Appearance => PageChange::Nothing,
            Control::Licenses => PageChange::Licenses,
        }
    }

    pub fn pick(&mut self, appearance: Appearance) -> PageChange {
        self.focus = Control::Appearance;
        self.keyboard = false;
        PageChange::Appearance(appearance)
    }

    pub fn record(&mut self, press: Press, hotkey: &str, blocked: bool) -> PageChange {
        let Row::Recording { back_blocked, .. } = self.row else {
            return PageChange::Nothing;
        };
        match press {
            Press::Ignore => PageChange::Nothing,
            Press::Escape => {
                self.row = rest(hotkey, back_blocked && blocked);
                PageChange::Nothing
            }
            Press::NeedsModifier => {
                self.row = Row::Recording {
                    back_blocked,
                    why: Some(Reason::NeedsModifier),
                };
                PageChange::Nothing
            }
            Press::Backspace => PageChange::Apply(String::new()),
            Press::Combo(text) => PageChange::Apply(text),
        }
    }

    /// The answer to [`PageChange::Apply`]: `hotkey` is what is saved now.
    pub fn applied(&mut self, tried: &str, result: Result<(), Reason>, hotkey: &str) {
        self.row = match result {
            Ok(()) => rest(hotkey, false),
            Err(why) => Row::Failed {
                tried: tried.into(),
                why,
            },
        };
    }

    pub fn shown(&self, hotkey: &str) -> Shown {
        let plain = |combo: String, faint: bool| Shown {
            combo,
            struck: false,
            faint,
            reason: None,
            cursor: false,
        };
        match &self.row {
            Row::Idle if !hotkey.is_empty() => plain(spaced(hotkey), false),
            Row::Idle | Row::Unset => plain("未设置".into(), true),
            Row::Recording { why, .. } => Shown {
                combo: String::new(),
                struck: false,
                faint: true,
                reason: *why,
                cursor: true,
            },
            Row::Failed { tried, why } => Shown {
                combo: spaced(tried),
                struck: true,
                faint: true,
                reason: Some(*why),
                cursor: false,
            },
        }
    }
}

/// The shortcut's value as drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// Spaced as “Ctrl + Alt + A”; empty while recording.
    pub combo: String,
    pub struck: bool,
    pub faint: bool,
    pub reason: Option<Reason>,
    pub cursor: bool,
}

/// Judges a key pressed while recording.
pub fn press(ctrl: bool, alt: bool, shift: bool, vk: u16) -> Press {
    const BACK: u16 = 0x08;
    const TAB: u16 = 0x09;
    const ESCAPE: u16 = 0x1B;
    if vk == ESCAPE {
        return Press::Escape;
    }
    if vk == BACK && !ctrl && !alt && !shift {
        return Press::Backspace;
    }
    let Some(combo) = crate::card::pressed_combo(ctrl, alt, shift, vk) else {
        return Press::Ignore;
    };
    if vk == TAB {
        return Press::Ignore;
    }
    if !ctrl && !alt {
        return Press::NeedsModifier;
    }
    match crate::capture::shortcut::parse(&combo) {
        Ok(Some(hotkey)) => Press::Combo(hotkey.text),
        _ => Press::Ignore,
    }
}

/// “Ctrl+Alt+A” as the page writes it.
pub fn spaced(hotkey: &str) -> String {
    hotkey
        .split('+')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Whether the struck combination still fits beside its reason (final design: option A).
pub fn fits(combo: f32, reason: f32) -> bool {
    combo + REASON_GAP + reason <= VALUE_WIDTH
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Top,
    Right,
    Bottom,
}

/// Which edge the taskbar is on: where the work area falls short of the screen, or what the
/// shell reports when the taskbar hides itself. Rects are (left, top, right, bottom).
pub fn taskbar_edge(
    work: (i32, i32, i32, i32),
    monitor: (i32, i32, i32, i32),
    reported: Option<Edge>,
) -> Edge {
    let (wl, wt, wr, wb) = work;
    let (ml, mt, mr, mb) = monitor;
    if wb < mb {
        Edge::Bottom
    } else if wt > mt {
        Edge::Top
    } else if wl > ml {
        Edge::Left
    } else if wr < mr {
        Edge::Right
    } else {
        reported.unwrap_or(Edge::Bottom)
    }
}

/// Top-left of the panel in the tray's corner: 12 from the taskbar and from the screen's
/// edge, kept inside the work area.
pub fn corner(edge: Edge, work: (i32, i32, i32, i32), size: (i32, i32), scale: f32) -> (i32, i32) {
    let (left, top, right, bottom) = work;
    let (w, h) = size;
    let margin = (MARGIN * scale).round() as i32;
    let x = match edge {
        Edge::Left => left + margin,
        _ => right - margin - w,
    };
    let y = match edge {
        Edge::Top => top + margin,
        _ => bottom - margin - h,
    };
    (x.max(left), y.max(top))
}

/// Clicking the tray icon while the page is open first takes focus from the page, which
/// hides it; the click itself must then not open it again.
#[derive(Debug, Default)]
pub struct TrayToggle {
    hidden_at: Option<u64>,
    opened_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClick {
    Open,
    Close,
    Ignore,
}

impl TrayToggle {
    pub fn hid(&mut self, now_ms: u64) {
        self.hidden_at = Some(now_ms);
    }

    /// What a tray click at `now_ms` does to the page, open or not.
    pub fn click(&mut self, open: bool, now_ms: u64) -> TrayClick {
        let within =
            |at: Option<u64>, ms: u64| at.is_some_and(|at| now_ms.saturating_sub(at) <= ms);
        let hid_just_now = within(self.hidden_at.take(), TRAY_GRACE_MS);
        if open {
            if within(self.opened_at, TRAY_REPEAT_MS) {
                TrayClick::Ignore
            } else {
                TrayClick::Close
            }
        } else if hid_just_now {
            TrayClick::Ignore
        } else {
            self.opened_at = Some(now_ms);
            TrayClick::Open
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "Ctrl+Alt+A";

    fn page() -> Page {
        Page::open(KEY, false)
    }

    // Catches: a reason worded differently from the final design, or a raw error shown.
    #[test]
    fn there_are_three_reasons_and_raw_errors_never_show() {
        assert_eq!(Reason::Taken.text(), "已被占用");
        assert_eq!(Reason::NotSaved.text(), "没存上");
        assert_eq!(Reason::NeedsModifier.text(), "要带 Ctrl 或 Alt");
        assert_eq!(
            Reason::from_error("这组快捷键已被其他程序占用。原快捷键仍保留。"),
            Reason::Taken
        );
        // The stuck service counts as 没存上 (2026-11-27).
        assert_eq!(
            Reason::from_error("快捷键服务未响应，请重新启动 WordSide。"),
            Reason::NotSaved
        );
        assert_eq!(
            Reason::from_error("快捷键需包含 Ctrl 或 Alt，以及一个字母、数字或功能键。"),
            Reason::NeedsModifier
        );
        for raw in ["API HTTP 502 UNKNOWN_OS_ERROR", ""] {
            assert_eq!(Reason::from_error(raw), Reason::NotSaved);
        }
    }

    // Catches: the page opening somewhere other than the first control, or with a focus
    // frame before the keyboard is used.
    #[test]
    fn the_page_opens_at_rest_on_the_first_control() {
        assert_eq!(
            page(),
            Page {
                focus: Control::Auto,
                keyboard: false,
                row: Row::Idle
            }
        );
        assert_eq!(Page::open("", false).row, Row::Unset);
        // Taken at start: struck out until replaced.
        assert_eq!(
            Page::open(KEY, true).row,
            Row::Failed {
                tried: KEY.into(),
                why: Reason::Taken
            }
        );
        // A turned-off shortcut can't be taken.
        assert_eq!(Page::open("", true).row, Row::Unset);
    }

    // Catches: ↑↓ and Tab skipping a control, stopping at the ends, or not showing the
    // focus frame; Esc not closing.
    #[test]
    fn up_down_and_tab_go_round_the_four_controls() {
        let mut p = page();
        let mut seen = Vec::new();
        for _ in 0..4 {
            assert_eq!(
                p.key(PageKey::Down, Appearance::Auto, false),
                PageChange::Nothing
            );
            seen.push(p.focus);
        }
        assert_eq!(
            seen,
            [
                Control::Hotkey,
                Control::Appearance,
                Control::Licenses,
                Control::Auto
            ]
        );
        assert!(p.keyboard);
        p.key(PageKey::Up, Appearance::Auto, false);
        assert_eq!(p.focus, Control::Licenses, "up from the first wraps");
        p.key(PageKey::Tab, Appearance::Auto, false);
        assert_eq!(p.focus, Control::Auto);
        p.key(PageKey::BackTab, Appearance::Auto, false);
        assert_eq!(p.focus, Control::Licenses);
        assert_eq!(
            p.key(PageKey::Escape, Appearance::Auto, false),
            PageChange::Close
        );
    }

    // Catches: Enter and Space doing different things, or acting on the wrong control.
    #[test]
    fn enter_and_space_press_the_focused_control() {
        for key in [PageKey::Enter, PageKey::Space] {
            let mut p = page();
            assert_eq!(p.key(key, Appearance::Auto, false), PageChange::ToggleAuto);
            p.focus = Control::Licenses;
            assert_eq!(p.key(key, Appearance::Auto, false), PageChange::Licenses);
            p.focus = Control::Appearance;
            assert_eq!(p.key(key, Appearance::Auto, false), PageChange::Nothing);
            p.focus = Control::Hotkey;
            assert_eq!(p.key(key, Appearance::Auto, false), PageChange::Nothing);
            assert_eq!(
                p.row,
                Row::Recording {
                    back_blocked: false,
                    why: None
                }
            );
        }
    }

    // Catches: ← → changing the appearance from another control, wrapping round, or going
    // in the wrong order (浅、深、自动).
    #[test]
    fn left_and_right_change_the_appearance_only_on_its_dots() {
        let mut p = page();
        assert_eq!(
            p.key(PageKey::Right, Appearance::Auto, false),
            PageChange::Nothing
        );
        p.focus = Control::Appearance;
        assert_eq!(
            p.key(PageKey::Left, Appearance::Auto, false),
            PageChange::Appearance(Appearance::Dark)
        );
        assert_eq!(
            p.key(PageKey::Left, Appearance::Dark, false),
            PageChange::Appearance(Appearance::Light)
        );
        assert_eq!(
            p.key(PageKey::Left, Appearance::Light, false),
            PageChange::Nothing,
            "no wrap"
        );
        assert_eq!(
            p.key(PageKey::Right, Appearance::Light, false),
            PageChange::Appearance(Appearance::Dark)
        );
        assert_eq!(
            p.key(PageKey::Right, Appearance::Auto, false),
            PageChange::Nothing
        );
        assert_eq!(
            p.pick(Appearance::Light),
            PageChange::Appearance(Appearance::Light)
        );
        assert_eq!(p.focus, Control::Appearance);
        assert!(!p.keyboard, "a click hides the focus frame");
    }

    // Catches: a valid combination not applied at once, Esc changing the shortcut, or
    // Backspace not turning it off.
    #[test]
    fn recording_applies_a_combination_and_esc_or_backspace_end_it() {
        let mut p = page();
        p.click(Control::Hotkey, KEY, false);
        assert!(p.recording());
        assert_eq!(p.focus, Control::Hotkey);
        assert_eq!(p.record(Press::Ignore, KEY, false), PageChange::Nothing);
        assert!(p.recording(), "only modifiers: keep waiting");
        assert_eq!(
            p.record(Press::Combo("Ctrl+Alt+D".into()), KEY, false),
            PageChange::Apply("Ctrl+Alt+D".into())
        );
        p.applied("Ctrl+Alt+D", Ok(()), "Ctrl+Alt+D");
        assert_eq!(p.row, Row::Idle);

        p.click(Control::Hotkey, KEY, false);
        assert_eq!(p.record(Press::Escape, KEY, false), PageChange::Nothing);
        assert_eq!(p.row, Row::Idle, "Esc keeps the old one");

        p.click(Control::Hotkey, KEY, false);
        assert_eq!(
            p.record(Press::Backspace, KEY, false),
            PageChange::Apply(String::new())
        );
        p.applied("", Ok(()), "");
        assert_eq!(p.row, Row::Unset);
    }

    // Catches: recording stopping when Ctrl or Alt is missing, or the reason staying once a
    // good combination is in.
    #[test]
    fn without_ctrl_or_alt_it_keeps_recording_and_says_why() {
        let mut p = page();
        p.click(Control::Hotkey, KEY, false);
        assert_eq!(
            p.record(Press::NeedsModifier, KEY, false),
            PageChange::Nothing
        );
        assert_eq!(
            p.row,
            Row::Recording {
                back_blocked: false,
                why: Some(Reason::NeedsModifier)
            }
        );
        assert_eq!(
            p.shown(KEY),
            Shown {
                combo: String::new(),
                struck: false,
                faint: true,
                reason: Some(Reason::NeedsModifier),
                cursor: true
            }
        );
        p.record(Press::Combo("Alt+Q".into()), KEY, false);
        p.applied("Alt+Q", Ok(()), "Alt+Q");
        assert_eq!(p.row, Row::Idle);
    }

    // Catches: a failed combination replacing the old shortcut, not struck out, or the
    // failure surviving a fresh start of recording or a reopen.
    #[test]
    fn a_failed_combination_is_struck_out_until_the_row_is_pressed_again() {
        let mut p = page();
        p.click(Control::Hotkey, KEY, false);
        p.record(Press::Combo("Ctrl+Alt+S".into()), KEY, false);
        p.applied("Ctrl+Alt+S", Err(Reason::Taken), KEY);
        assert_eq!(
            p.row,
            Row::Failed {
                tried: "Ctrl+Alt+S".into(),
                why: Reason::Taken
            }
        );
        assert_eq!(
            p.shown(KEY),
            Shown {
                combo: "Ctrl + Alt + S".into(),
                struck: true,
                faint: true,
                reason: Some(Reason::Taken),
                cursor: false
            }
        );
        // Moving around keeps it.
        p.key(PageKey::Down, Appearance::Auto, false);
        assert!(matches!(p.row, Row::Failed { .. }));
        // Pressing the row records afresh, Esc then goes back to the plain shortcut.
        p.click(Control::Hotkey, KEY, false);
        assert_eq!(
            p.row,
            Row::Recording {
                back_blocked: false,
                why: None
            }
        );
        p.record(Press::Escape, KEY, false);
        assert_eq!(p.row, Row::Idle);
        assert_eq!(p.shown(KEY).combo, "Ctrl + Alt + A");
        assert_eq!(
            Page::open(KEY, false).row,
            Row::Idle,
            "gone after reopening"
        );
    }

    // Catches: Esc or a second click while recording losing the “taken at start” mark.
    #[test]
    fn esc_goes_back_to_the_shortcut_taken_at_start() {
        let mut p = Page::open_recording(KEY, true);
        assert_eq!(p.focus, Control::Hotkey);
        assert_eq!(
            p.row,
            Row::Recording {
                back_blocked: true,
                why: None
            }
        );
        p.record(Press::Escape, KEY, true);
        let taken = Row::Failed {
            tried: KEY.into(),
            why: Reason::Taken,
        };
        assert_eq!(p.row, taken);
        p.click(Control::Hotkey, KEY, true);
        assert!(p.recording());
        p.click(Control::Hotkey, KEY, true);
        assert_eq!(p.row, taken, "a second click is the same as Esc");
        // From the notification when nothing is taken (the shortcut was fixed meanwhile).
        let mut p = Page::open_recording(KEY, false);
        p.record(Press::Escape, KEY, false);
        assert_eq!(p.row, Row::Idle);
    }

    // Catches: a failed turn-off showing an empty struck combination.
    #[test]
    fn a_failed_save_says_not_saved_and_keeps_the_old_shortcut_working() {
        let mut p = page();
        p.click(Control::Hotkey, KEY, false);
        p.record(Press::Backspace, KEY, false);
        p.applied("", Err(Reason::NotSaved), KEY);
        let shown = p.shown(KEY);
        assert_eq!(shown.combo, "");
        assert_eq!(shown.reason, Some(Reason::NotSaved));
    }

    #[test]
    fn the_row_at_rest_reads_the_shortcut_or_unset() {
        let p = page();
        assert_eq!(
            p.shown(KEY),
            Shown {
                combo: "Ctrl + Alt + A".into(),
                struck: false,
                faint: false,
                reason: None,
                cursor: false
            }
        );
        let off = Page::open("", false);
        assert_eq!(off.shown("").combo, "未设置");
        assert!(off.shown("").faint);
        let mut rec = page();
        rec.click(Control::Hotkey, KEY, false);
        assert!(rec.shown(KEY).cursor);
        assert_eq!(rec.shown(KEY).reason, None);
        rec.record(Press::NeedsModifier, KEY, false);
        assert!(rec.shown(KEY).cursor);
        assert_eq!(rec.shown(KEY).reason, Some(Reason::NeedsModifier));
    }

    // Catches: modifiers alone ending recording, keys without Ctrl or Alt accepted, or a
    // key the shortcut can't use (punctuation, F12) shown as needing Ctrl or Alt.
    #[test]
    fn keys_while_recording_are_judged_like_the_settings_file() {
        const ESC: u16 = 0x1B;
        const BACK: u16 = 0x08;
        assert_eq!(press(false, false, false, ESC), Press::Escape);
        assert_eq!(press(true, false, false, ESC), Press::Escape);
        assert_eq!(press(false, false, false, BACK), Press::Backspace);
        assert_eq!(press(true, false, false, BACK), Press::Ignore);
        for modifier in [0x10, 0x11, 0x12, 0xA0, 0xA2, 0xA4, 0x5B] {
            assert_eq!(press(true, true, false, modifier), Press::Ignore);
        }
        assert_eq!(press(false, false, false, 0x09), Press::Ignore, "Tab");
        assert_eq!(
            press(true, true, false, 0x41),
            Press::Combo("Ctrl+Alt+A".into())
        );
        assert_eq!(
            press(false, true, true, 0x37),
            Press::Combo("Alt+Shift+7".into())
        );
        assert_eq!(
            press(true, false, false, 0x75),
            Press::Combo("Ctrl+F6".into())
        );
        assert_eq!(press(false, false, false, 0x41), Press::NeedsModifier);
        assert_eq!(press(false, false, true, 0x44), Press::NeedsModifier);
        assert_eq!(press(true, false, false, 0xBC), Press::Ignore, "Ctrl+,");
        assert_eq!(press(true, false, false, 0x7B), Press::Ignore, "Ctrl+F12");
    }

    #[test]
    fn combinations_are_written_with_spaced_plus_signs() {
        assert_eq!(spaced("Ctrl+Alt+A"), "Ctrl + Alt + A");
        assert_eq!(spaced("Alt+F5"), "Alt + F5");
        assert_eq!(spaced(""), "");
    }

    // Catches: the 179 limit off by the 6 px gap, or the struck keys dropped while they fit
    // (hand-worked: 140 + 6 + 33 = 179 fits, one more doesn't).
    #[test]
    fn the_struck_combination_drops_only_when_it_doesnt_fit() {
        assert!(fits(140.0, 33.0));
        assert!(!fits(140.5, 33.0));
        assert!(fits(0.0, 52.0));
        assert!(!fits(150.0, 52.0));
    }

    #[test]
    fn the_taskbar_edge_comes_from_the_work_area_or_the_shell() {
        let screen = (0, 0, 1920, 1080);
        assert_eq!(taskbar_edge((0, 0, 1920, 1032), screen, None), Edge::Bottom);
        assert_eq!(taskbar_edge((0, 48, 1920, 1080), screen, None), Edge::Top);
        assert_eq!(taskbar_edge((62, 0, 1920, 1080), screen, None), Edge::Left);
        assert_eq!(taskbar_edge((0, 0, 1858, 1080), screen, None), Edge::Right);
        // Auto-hidden: the work area is the whole screen.
        assert_eq!(taskbar_edge(screen, screen, Some(Edge::Left)), Edge::Left);
        assert_eq!(taskbar_edge(screen, screen, None), Edge::Bottom);
        // A second screen to the left, at negative coordinates.
        assert_eq!(
            taskbar_edge((-1920, 0, 0, 1032), (-1920, 0, 0, 1080), None),
            Edge::Bottom
        );
    }

    // Hand-worked: 280 × 184 at 150% is 420 × 276 px; 12 DIPs is 18 px.
    #[test]
    fn the_panel_sits_in_the_trays_corner() {
        let work = (0, 0, 1920, 1032);
        assert_eq!(corner(Edge::Bottom, work, (420, 276), 1.5), (1482, 738));
        assert_eq!(
            corner(Edge::Right, (0, 0, 1858, 1080), (420, 276), 1.5),
            (1420, 786)
        );
        assert_eq!(
            corner(Edge::Top, (0, 48, 1920, 1080), (420, 276), 1.5),
            (1482, 66)
        );
        assert_eq!(
            corner(Edge::Left, (62, 0, 1920, 1080), (420, 276), 1.5),
            (80, 786)
        );
        assert_eq!(
            corner(Edge::Bottom, (-1920, 0, 0, 1032), (280, 184), 1.0),
            (-292, 836)
        );
        // A work area smaller than the panel keeps its top-left corner on screen.
        assert_eq!(
            corner(Edge::Bottom, (0, 0, 300, 150), (280, 184), 1.0),
            (8, 0)
        );
    }

    // Catches: the click that hid the page opening it again, a doubled Enter closing what
    // it just opened, or a later click ignored.
    #[test]
    fn the_tray_click_that_hid_the_page_doesnt_reopen_it() {
        let mut tray = TrayToggle::default();
        assert_eq!(tray.click(false, 1_000), TrayClick::Open);
        assert_eq!(
            tray.click(true, 1_100),
            TrayClick::Ignore,
            "Enter sent twice"
        );
        assert_eq!(tray.click(true, 2_000), TrayClick::Close);
        tray.hid(3_000);
        assert_eq!(tray.click(false, 3_120), TrayClick::Ignore);
        assert_eq!(
            tray.click(false, 3_200),
            TrayClick::Open,
            "the next click opens it"
        );
        tray.hid(5_000);
        assert_eq!(
            tray.click(false, 5_000 + TRAY_GRACE_MS + 1),
            TrayClick::Open
        );
    }
}
