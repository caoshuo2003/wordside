//! Lays the card out with DirectWrite and draws it with Direct2D.
use crate::card::{
    label_text, places, refers_back, Content, Coverage, SettingsChange, SettingsView, Sound, Verify,
};
use crate::motion::{ease_out, indicator, stack, Edge, Fold};
use crate::presentation::PronunciationChip;
use crate::settings::Settings;
use std::{mem::ManuallyDrop, sync::OnceLock};
use windows::{
    core::{w, Interface, Result, BOOL, PCWSTR},
    Win32::Graphics::{
        Direct2D::{Common::*, *},
        DirectWrite::*,
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
};
use windows_numerics::{Matrix3x2, Vector2};

pub const WIDTH: f32 = 400.0;
/// Text starts here: the card's 8 px edge plus a row's 12 px padding.
const PAD: f32 = 20.0;
/// The settings page keeps 0.3's title row and foot until the tray menu replaces it (M5).
pub const INPUT_H: f32 = 52.0;
const FOOT_H: f32 = 36.0;
/// Room under the last line of the card.
const BOTTOM: f32 = 8.0;
/// The word's top edge.
const HEAD_TOP: f32 = 18.0;
/// The space between the head and the senses, and the list's own padding.
const HEAD_GAP: f32 = 10.0;
const LIST_TOP: f32 = 2.0;
const LIST_END: f32 = 6.0;
/// A sense row's padding above and below its text.
const ROW_PAD: f32 = 9.0;
/// Examples sit this far right of the sense, to read as belonging to it.
const EXAMPLE_INDENT: f32 = 10.0;
/// The whole card stops growing here; the body scrolls instead.
pub const MAX_CARD: f32 = 420.0;
/// A tall header (many pronunciations) still leaves this much list in view.
const MIN_BODY: f32 = 120.0;
/// The list fades out over this much at an edge with more past it.
const FADE_TOP: f32 = 22.0;
const FADE_BOTTOM: f32 = 26.0;
/// Rows other than the highlighted one drop to this opacity.
const DIMMED: f32 = 0.72;
/// Tabs fade out over this width at an edge with more of them past it.
const TAB_FADE: f32 = 28.0;
/// A phrase under the meaning it belongs to is indented this much (PRD 2.4 “短语释义”).
const PHRASE_INDENT: f32 = 16.0;
/// A phrase that is a meaning of its own stands this far from the rows above.
const PHRASE_APART: f32 = 10.0;
/// Stands for Segoe UI Variable Text where Windows 11 has it, else Segoe UI. Chinese falls
/// back to Microsoft YaHei UI through the zh-CN locale.
const TEXT_FONT: PCWSTR = w!("Segoe UI");

fn text_family(dwrite: &IDWriteFactory) -> PCWSTR {
    static VARIABLE: OnceLock<bool> = OnceLock::new();
    let variable = *VARIABLE.get_or_init(|| unsafe {
        let mut collection = None;
        if dwrite
            .GetSystemFontCollection(&mut collection, false)
            .is_err()
        {
            return false;
        }
        let Some(collection) = collection else {
            return false;
        };
        let (mut index, mut exists) = (0, BOOL(0));
        collection
            .FindFamilyName(w!("Segoe UI Variable Text"), &mut index, &mut exists)
            .is_ok()
            && exists.as_bool()
    });
    if variable {
        w!("Segoe UI Variable Text")
    } else {
        TEXT_FONT
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Rgba(u32, f32);

pub struct Theme {
    fill: u32,
    ink: u32,
    ink2: u32,
    muted: u32,
    accent: u32,
    on_accent: u32,
    /// A change that didn't take, such as a shortcut another program holds.
    warn: u32,
    row: Rgba,
    line: Rgba,
    /// The highlighted sense's tile on glass.
    hover: Rgba,
    /// The scroll glow and the lit edge, where the scene behind the card has no colour of
    /// its own to give them (`Paint::glow_colour`).
    glow: u32,
    /// How much of the fill covers what is behind the glass: soft glass, so a dark window
    /// behind a light card doesn't show through (maintainer, 2026-11-25; PRD 2.4 “玻璃质感”).
    glass: f32,
    /// The light along the top edge and the sheen under it, white at this strength.
    rim: f32,
    sheen: f32,
}

impl Theme {
    /// The card's own colour, which thickens over a background of the opposite tone.
    pub fn fill(&self) -> u32 {
        self.fill
    }
}

pub const DARK: Theme = Theme {
    fill: 0x161a22,
    ink: 0xffffff,
    ink2: 0xe3e7ec,
    muted: 0xc3cad3,
    accent: 0x7fd0ff,
    on_accent: 0x10141a,
    warn: 0xffc48a,
    row: Rgba(0xffffff, 0.11),
    line: Rgba(0xffffff, 0.14),
    hover: Rgba(0xffffff, 0.09),
    glow: 0x96a5c8,
    glass: 0.74,
    rim: 0.14,
    sheen: 0.06,
};
pub const LIGHT: Theme = Theme {
    fill: 0xfafbfc,
    ink: 0x10141a,
    ink2: 0x2c333c,
    muted: 0x454d57,
    accent: 0x0a5f9f,
    on_accent: 0xffffff,
    warn: 0x8a3d00,
    row: Rgba(0x000000, 0.07),
    line: Rgba(0x000000, 0.11),
    hover: Rgba(0xffffff, 0.82),
    glow: 0x606e82,
    glass: 0.72,
    rim: 0.9,
    sheen: 0.32,
};

#[derive(Clone, Copy)]
enum Ink {
    Strong,
    Soft,
    Muted,
    Accent,
    OnAccent,
    Warn,
}

#[derive(Clone, Copy, PartialEq)]
enum Fill {
    Row,
    Accent,
    /// The accent, faint: behind a reading that is playing.
    Tint,
    Muted,
    OnAccent,
}

#[derive(Clone, Copy, PartialEq)]
enum Zone {
    Head,
    /// A one-line strip in the head, drawn clipped to its row so it can scroll sideways.
    /// Its hits stay in `Head`.
    Strip(Strip),
    Body,
    Foot,
}

/// The head's rows that scroll sideways when they don't fit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Strip {
    /// The readings, on their own line under the word.
    Readings,
    /// The part-of-speech tabs.
    Tabs,
}

/// A strip: where it shows, how far it can scroll, and each item's left and right edge
/// before scrolling, to bring the selected tab into view.
pub struct Row {
    strip: Strip,
    rect: D2D_RECT_F,
    scroll: f32,
    max_scroll: f32,
    spans: Vec<(f32, f32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    Sense(usize),
    Suggestion(String),
    Retry,
    /// "去 Cambridge 验证".
    Verify,
    Open(String),
    Sound(usize),
    Licenses,
    /// A click on a settings row: select it, then make the change.
    Settings(usize, SettingsChange),
}

impl Action {
    /// The readings and settings rows tint under the mouse. Senses have their own highlight.
    fn tints(&self) -> bool {
        matches!(self, Action::Settings(..) | Action::Sound(_))
    }
}

struct Piece {
    layout: IDWriteTextLayout,
    x: f32,
    /// In a sense row, from the row's top.
    y: f32,
    ink: Ink,
    zone: Zone,
    /// Has Chinese in it, which renders without snapping to the pixel grid.
    han: bool,
    /// The sense row it belongs to, which moves as examples above it open.
    row: Option<usize>,
    /// One of that row's examples, which show only as far as the row is open.
    example: bool,
    /// Stretches drawn in another ink: the looked-up word inside a phrase in the accent
    /// colour, the phrase's labels muted.
    marks: Vec<(Ink, DWRITE_TEXT_RANGE)>,
}

/// Glass text's rendering for Latin lines and for lines with Chinese in them.
pub struct TextParams {
    pub latin: IDWriteRenderingParams,
    pub han: IDWriteRenderingParams,
}

/// Where `word` stands in `phrase` as a whole word, ignoring case, in UTF-16 positions:
/// “light” in “make light work of something”, not in “lightly”.
fn word_ranges(phrase: &str, word: &str) -> Vec<DWRITE_TEXT_RANGE> {
    let word = word.trim();
    if word.is_empty() {
        return Vec::new();
    }
    let lower = phrase.to_lowercase();
    let target = word.to_lowercase();
    // Lowercasing an ASCII-only phrase keeps every position; anything else is left plain.
    if lower.len() != phrase.len() {
        return Vec::new();
    }
    let letter = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '\'' || c == '-');
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..].find(&target) {
        let start = from + found;
        let end = start + target.len();
        if !letter(lower[..start].chars().last()) && !letter(lower[end..].chars().next()) {
            ranges.push(DWRITE_TEXT_RANGE {
                startPosition: phrase[..start].encode_utf16().count() as u32,
                length: phrase[start..end].encode_utf16().count() as u32,
            });
        }
        from = end;
    }
    ranges
}

/// CJK ideographs, their punctuation and fullwidth forms.
fn has_han(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c, '\u{2e80}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}')
    })
}

struct Shape {
    rect: D2D_RECT_F,
    radius: f32,
    fill: Fill,
    zone: Zone,
}

struct Hit {
    rect: D2D_RECT_F,
    zone: Zone,
    action: Action,
}

#[derive(Default)]
pub struct Frame {
    pieces: Vec<Piece>,
    shapes: Vec<Shape>,
    hits: Vec<Hit>,
    head_h: f32,
    /// The body's height when it has no sense rows (settings, failures, loading).
    body_h: f32,
    has_foot: bool,
    /// The settings page's selected row.
    selected: Option<(f32, f32)>,
    /// The typing caret, in head coordinates.
    caret: Option<D2D_RECT_F>,
    rows: Vec<Row>,
    /// The sense rows' sizes, and how far each one's examples are open (0 to 1).
    folds: Vec<Fold>,
    /// Each sense row's indent and the space above it, inside its fold: phrases.
    insets: Vec<(f32, f32)>,
    opening: Vec<f32>,
    /// Waiting for Cambridge: the placeholder bars pulse.
    pub loading: bool,
    /// The tallest the card may be here: a card above the word, its top pinned, grows down
    /// only as far as the word's line; what doesn't fit scrolls.
    limit: Option<f32>,
    /// The least it is, with room left below what it shows: a card above the word keeps room
    /// for its longest part of speech, so it isn't left flat when the reader switches to it.
    least: Option<f32>,
}

impl Frame {
    fn bottom(&self) -> f32 {
        if self.has_foot {
            FOOT_H
        } else {
            BOTTOM
        }
    }
    /// Each sense row's top and the list's end, as far as the examples are open now.
    fn stacked(&self) -> (Vec<f32>, f32) {
        stack(&self.folds, &self.opening, LIST_TOP)
    }
    fn row_height(&self, index: usize) -> f32 {
        let fold = self.folds[index];
        let open = self.opening.get(index).copied().unwrap_or(0.0);
        fold.closed + fold.examples * ease_out(open)
    }
    fn content_h(&self) -> f32 {
        if self.folds.is_empty() {
            self.body_h
        } else {
            self.stacked().1 + LIST_END
        }
    }
    /// How many sense rows the list has.
    pub fn senses(&self) -> usize {
        self.folds.len()
    }
    /// Where the head ends and the list begins.
    pub fn head_height(&self) -> f32 {
        self.head_h
    }
    /// How far each row's examples are open, from the card's `Scene`.
    pub fn set_opening(&mut self, opening: Vec<f32>) {
        self.opening = opening;
    }
    pub fn visible_body(&self) -> f32 {
        let room = match self.limit {
            Some(limit) => (limit.min(MAX_CARD) - self.head_h - self.bottom()).max(0.0),
            None => (MAX_CARD - self.head_h - self.bottom()).max(MIN_BODY),
        };
        let least = self
            .least
            .map_or(0.0, |least| least - self.head_h - self.bottom());
        self.content_h().max(least).min(room)
    }
    /// The least the card is, or None to follow what it shows.
    pub fn set_least(&mut self, height: Option<f32>) {
        self.least = height;
    }
    /// The tallest the card may be, or None for the usual `MAX_CARD`.
    pub fn set_limit(&mut self, height: Option<f32>) {
        self.limit = height;
    }
    pub fn height(&self) -> f32 {
        self.head_h + self.visible_body() + self.bottom()
    }
    pub fn max_scroll(&self) -> f32 {
        (self.content_h() - self.visible_body()).max(0.0)
    }
    fn row(&self, strip: Strip) -> Option<&Row> {
        self.rows.iter().find(|row| row.strip == strip)
    }
    /// How far a strip can scroll; 0 when it all fits.
    pub fn max_strip_scroll(&self, strip: Strip) -> f32 {
        self.row(strip).map_or(0.0, |row| row.max_scroll)
    }
    /// The strip under the point, if it doesn't all fit: dragging or the wheel scrolls it.
    pub fn scrolling_strip_at(&self, x: f32, y: f32) -> Option<Strip> {
        self.rows
            .iter()
            .find(|row| {
                row.max_scroll > 0.0
                    && x >= row.rect.left
                    && x < row.rect.right
                    && y >= row.rect.top
                    && y < row.rect.bottom
            })
            .map(|row| row.strip)
    }
    /// The tab scroll that shows the whole of tab `index`, its neighbours' fade aside.
    pub fn reveal_tab(&self, index: usize, scroll: f32) -> f32 {
        let Some(row) = self.row(Strip::Tabs) else {
            return scroll;
        };
        let Some(&(left, right)) = row.spans.get(index) else {
            return scroll;
        };
        let margin = TAB_FADE;
        let scroll = if right - scroll > row.rect.right - margin {
            right - (row.rect.right - margin)
        } else {
            scroll
        };
        let scroll = if left - scroll < row.rect.left + margin {
            left - (row.rect.left + margin)
        } else {
            scroll
        };
        scroll.clamp(0.0, row.max_scroll)
    }
    /// The scroll that shows `top` to `bottom` of the body, moving as little as it can.
    fn reveal(&self, top: f32, bottom: f32, scroll: f32) -> f32 {
        let view = self.visible_body();
        let scroll = if bottom - scroll > view {
            bottom - view
        } else {
            scroll
        };
        (if top < scroll { top } else { scroll }).clamp(0.0, self.max_scroll())
    }
    /// The scroll position that keeps sense `index` on screen, clear of the fades at the
    /// list's edges (which go away at its ends). `open`: as it will be with its examples
    /// open, for a row that is opening.
    pub fn reveal_sense(&self, index: usize, scroll: f32, open: bool) -> f32 {
        let (tops, _) = self.stacked();
        let Some(&top) = tops.get(index) else {
            return scroll;
        };
        let height = if open {
            self.folds[index].closed + self.folds[index].examples
        } else {
            self.row_height(index)
        };
        self.reveal(top - FADE_TOP, top + height + FADE_BOTTOM, scroll)
    }
    /// Where `y` (card coordinates) falls: the zone and the y inside it.
    fn zone_at(&self, y: f32, scroll: f32) -> (Zone, f32) {
        let foot_top = self.head_h + self.visible_body();
        if y < self.head_h {
            (Zone::Head, y)
        } else if y < foot_top {
            (Zone::Body, y - self.head_h + scroll)
        } else {
            (Zone::Foot, y - foot_top)
        }
    }
    /// A sense row's indent and the space above it.
    fn inset(&self, index: usize) -> (f32, f32) {
        self.insets.get(index).copied().unwrap_or((0.0, 0.0))
    }
    /// The sense row under the point.
    pub fn sense_at(&self, x: f32, y: f32, scroll: f32) -> Option<usize> {
        let (zone, y) = self.zone_at(y, scroll);
        if zone != Zone::Body || !(8.0..WIDTH - 8.0).contains(&x) {
            return None;
        }
        let (tops, _) = self.stacked();
        (0..tops.len()).find(|&index| {
            let (left, gap) = self.inset(index);
            x >= 8.0 + left && y >= tops[index] + gap && y < tops[index] + self.row_height(index)
        })
    }
    pub fn hit(&self, x: f32, y: f32, scroll: f32) -> Option<Action> {
        let (zone, zy) = self.zone_at(y, scroll);
        self.hits
            .iter()
            .find(|hit| {
                hit.zone == zone
                    && x >= hit.rect.left
                    && x < hit.rect.right
                    && zy >= hit.rect.top
                    && zy < hit.rect.bottom
            })
            .map(|hit| hit.action.clone())
            .or_else(|| self.sense_at(x, y, scroll).map(Action::Sense))
    }
    /// Whether a click does something here: a sense only when it has examples to open.
    pub fn clickable(&self, x: f32, y: f32, scroll: f32) -> bool {
        match self.hit(x, y, scroll) {
            Some(Action::Sense(index)) => self.folds[index].examples > 0.0,
            other => other.is_some(),
        }
    }

    /// The reading or settings row under the mouse, in its zone's coordinates.
    fn hovered(&self, x: f32, y: f32, scroll: f32) -> Option<(Zone, D2D_RECT_F)> {
        let (zone, y) = self.zone_at(y, scroll);
        if zone == Zone::Foot {
            return None;
        }
        self.hits
            .iter()
            .find(|hit| {
                hit.zone == zone
                    && hit.action.tints()
                    && x >= hit.rect.left
                    && x < hit.rect.right
                    && y >= hit.rect.top
                    && y < hit.rect.bottom
            })
            .map(|hit| (zone, hit.rect))
    }
}

struct Builder<'a> {
    dwrite: &'a IDWriteFactory,
    frame: Frame,
    /// Text laid out now belongs to this sense row, and is one of its examples.
    row: Option<usize>,
    example: bool,
}

struct Style {
    size: f32,
    bold: bool,
    italic: bool,
    ink: Ink,
    /// Line height as a multiple of the size; 0 keeps the font's own.
    line: f32,
}

const fn style(size: f32, bold: bool, ink: Ink) -> Style {
    Style {
        size,
        bold,
        italic: false,
        ink,
        line: 0.0,
    }
}

impl Style {
    /// Paragraphs that wrap read easier with a little more room between lines.
    const fn lines(mut self, line: f32) -> Self {
        self.line = line;
        self
    }
    const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }
}

impl Builder<'_> {
    /// Returns the size the text actually takes.
    fn text(
        &mut self,
        zone: Zone,
        text: &str,
        x: f32,
        y: f32,
        width: f32,
        style: Style,
    ) -> Result<(f32, f32)> {
        let ink = style.ink;
        let (layout, size) = self.layout(text, width, style)?;
        self.frame.pieces.push(Piece {
            layout,
            x,
            y,
            ink,
            zone,
            han: has_han(text),
            row: self.row,
            example: self.example,
            marks: Vec::new(),
        });
        Ok(size)
    }

    /// A phrase row's first line: the phrase, semibold, with `word` in it in the accent colour;
    /// its labels small and muted (“limits 复数”); then the Chinese if there is any, in the
    /// regular weight.
    #[allow(clippy::too_many_arguments)]
    fn phrase(
        &mut self,
        phrase: &str,
        labels: &[String],
        word: &str,
        translation: &str,
        x: f32,
        y: f32,
        width: f32,
    ) -> Result<(f32, f32)> {
        let utf16 = |s: &str| s.encode_utf16().count() as u32;
        let labels = labels
            .iter()
            .map(|label| label_text(label))
            .collect::<Vec<_>>()
            .join(" ");
        let mut text = phrase.to_owned();
        // Each extra part after two spaces, with its range and how it looks.
        let mut parts = Vec::new();
        for (part, size, ink) in [
            (labels.as_str(), 12.5, Some(Ink::Muted)),
            (translation, 14.5, None),
        ] {
            if part.is_empty() {
                continue;
            }
            text.push_str("  ");
            let range = DWRITE_TEXT_RANGE {
                startPosition: utf16(&text),
                length: utf16(part),
            };
            text.push_str(part);
            parts.push((range, size, ink));
        }
        let (layout, _) = self.layout(&text, width, style(15.0, true, Ink::Strong).lines(1.35))?;
        let mut marks: Vec<(Ink, DWRITE_TEXT_RANGE)> = word_ranges(phrase, word)
            .into_iter()
            .map(|range| (Ink::Accent, range))
            .collect();
        for (range, size, ink) in parts {
            unsafe {
                layout.SetFontWeight(DWRITE_FONT_WEIGHT_NORMAL, range)?;
                layout.SetFontSize(size, range)?;
            }
            if let Some(ink) = ink {
                marks.push((ink, range));
            }
        }
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics)? };
        let size = (metrics.widthIncludingTrailingWhitespace, metrics.height);
        self.frame.pieces.push(Piece {
            layout,
            x,
            y,
            ink: Ink::Strong,
            zone: Zone::Body,
            han: has_han(&text),
            row: self.row,
            example: self.example,
            marks,
        });
        Ok(size)
    }

    /// Moves what was laid out since `from` by (`dx`, `dy`).
    fn shift(&mut self, from: (usize, usize, usize), dx: f32, dy: f32) {
        for piece in &mut self.frame.pieces[from.0..] {
            piece.x += dx;
            piece.y += dy;
        }
        for shape in &mut self.frame.shapes[from.1..] {
            shape.rect = moved(shape.rect, dx, dy);
        }
        for hit in &mut self.frame.hits[from.2..] {
            hit.rect = moved(hit.rect, dx, dy);
        }
    }

    /// The first line's baseline of a piece laid out earlier, from its top.
    fn baseline(&self, piece: usize) -> f32 {
        let mut lines = [DWRITE_LINE_METRICS::default(); 1];
        let mut count = 0;
        let _ = unsafe {
            self.frame.pieces[piece]
                .layout
                .GetLineMetrics(Some(&mut lines), &mut count)
        };
        lines[0].baseline
    }

    fn layout(
        &self,
        text: &str,
        width: f32,
        style: Style,
    ) -> Result<(IDWriteTextLayout, (f32, f32))> {
        unsafe {
            let weight = if style.bold {
                DWRITE_FONT_WEIGHT_SEMI_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            };
            let format = self.dwrite.CreateTextFormat(
                text_family(self.dwrite),
                None,
                weight,
                if style.italic {
                    DWRITE_FONT_STYLE_ITALIC
                } else {
                    DWRITE_FONT_STYLE_NORMAL
                },
                DWRITE_FONT_STRETCH_NORMAL,
                style.size,
                w!("zh-CN"),
            )?;
            if style.line > 0.0 {
                let height = style.size * style.line;
                format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, height, height * 0.8)?;
            }
            let wide: Vec<u16> = text.encode_utf16().collect();
            let layout = self
                .dwrite
                .CreateTextLayout(&wide, &format, width, 4000.0)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            Ok((
                layout,
                (metrics.widthIncludingTrailingWhitespace, metrics.height),
            ))
        }
    }

    /// One reading as a quiet button, "英 /ˈrek.ɔːd/": the text itself plays it. It tints
    /// under the mouse, and while it loads or plays. Returns its size.
    fn reading(
        &mut self,
        x: f32,
        y: f32,
        chip: &PronunciationChip,
        sound: Sound,
        index: usize,
    ) -> Result<(f32, f32)> {
        let voiced = !chip.url.is_empty();
        let ink = match sound {
            Sound::Loading | Sound::Playing => Ink::Accent,
            Sound::Failed => Ink::Muted,
            Sound::Idle if voiced => Ink::Soft,
            Sound::Idle => Ink::Muted,
        };
        let (w, h) = self.text(
            Zone::Head,
            &format!("{} {}", chip.lang, chip.pron),
            x + 6.0,
            y + 2.0,
            300.0,
            style(13.5, false, ink),
        )?;
        let width = w + 12.0;
        let area = rect(x, y, width, h + 4.0);
        if matches!(sound, Sound::Loading | Sound::Playing) {
            self.shape(Zone::Head, area, 6.0, Fill::Tint);
        }
        if voiced {
            self.hit(Zone::Head, area, Action::Sound(index));
        }
        Ok((width, h + 4.0))
    }

    /// Where the pieces, shapes and hits laid out next begin, for `strip`.
    fn mark(&self) -> (usize, usize, usize) {
        (
            self.frame.pieces.len(),
            self.frame.shapes.len(),
            self.frame.hits.len(),
        )
    }
    /// Makes what was laid out since `from` a strip that shows inside `rect` and scrolls
    /// sideways, by `wanted` as far as it goes. Hits are cut to the part that shows.
    fn strip(
        &mut self,
        strip: Strip,
        from: (usize, usize, usize),
        rect: D2D_RECT_F,
        spans: Vec<(f32, f32)>,
        wanted: f32,
    ) {
        let end = spans.last().map_or(rect.left, |&(_, right)| right);
        let max_scroll = (end - (rect.right - 8.0)).max(0.0);
        let scroll = wanted.clamp(0.0, max_scroll);
        for piece in &mut self.frame.pieces[from.0..] {
            piece.x -= scroll;
            piece.zone = Zone::Strip(strip);
        }
        for shape in &mut self.frame.shapes[from.1..] {
            shape.rect = moved(shape.rect, -scroll, 0.0);
            shape.zone = Zone::Strip(strip);
        }
        for mut hit in self.frame.hits.split_off(from.2) {
            hit.rect = moved(hit.rect, -scroll, 0.0);
            hit.rect.left = hit.rect.left.max(rect.left);
            hit.rect.right = hit.rect.right.min(rect.right);
            if hit.rect.right > hit.rect.left {
                self.frame.hits.push(hit);
            }
        }
        self.frame.rows.push(Row {
            strip,
            rect,
            scroll,
            max_scroll,
            spans,
        });
    }

    fn shape(&mut self, zone: Zone, rect: D2D_RECT_F, radius: f32, fill: Fill) {
        self.frame.shapes.push(Shape {
            rect,
            radius,
            fill,
            zone,
        });
    }

    fn hit(&mut self, zone: Zone, rect: D2D_RECT_F, action: Action) {
        self.frame.hits.push(Hit { rect, zone, action });
    }

    fn button(
        &mut self,
        zone: Zone,
        x: f32,
        y: f32,
        label: &str,
        primary: bool,
        action: Action,
    ) -> Result<f32> {
        let ink = if primary { Ink::OnAccent } else { Ink::Strong };
        let (w, h) = self.text(
            zone,
            label,
            x + 12.0,
            y + 7.0,
            300.0,
            style(13.0, primary, ink),
        )?;
        let rect = rect(x, y, w + 24.0, h + 14.0);
        // Shapes are drawn first, so the text above still lands on top.
        self.shape(
            zone,
            rect,
            8.0,
            if primary { Fill::Accent } else { Fill::Row },
        );
        self.hit(zone, rect, action);
        Ok(rect.right - x + 6.0)
    }
}

const fn rect(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

const fn moved(r: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    rect(r.left + dx, r.top + dy, r.right - r.left, r.bottom - r.top)
}

/// The settings page in place of the card: a title row, three setting rows, the version.
pub fn build_settings(
    dwrite: &IDWriteFactory,
    view: &SettingsView,
    settings: &Settings,
) -> Result<Frame> {
    let mut b = Builder {
        dwrite,
        frame: Frame::default(),
        row: None,
        example: false,
    };
    b.text(
        Zone::Head,
        "设置",
        PAD,
        15.0,
        200.0,
        style(17.0, false, Ink::Strong),
    )?;
    let text_x = PAD + 6.0;
    let row_w = WIDTH - 16.0;
    let right = WIDTH - PAD - 4.0;
    let mut y = 6.0;
    // Each row: its top, then the title and the line under it; the control sits on the right.
    let title = |b: &mut Builder, y: f32, text: &str| -> Result<f32> {
        Ok(b.text(
            Zone::Body,
            text,
            text_x,
            y,
            200.0,
            style(14.0, true, Ink::Strong),
        )?
        .1)
    };
    let finish_row =
        |b: &mut Builder, index: usize, top: f32, bottom: f32, change: SettingsChange| {
            let row = rect(8.0, top, row_w, bottom - top);
            if index == view.row {
                b.frame.selected = Some((top, bottom));
            }
            b.hit(Zone::Body, row, Action::Settings(index, change));
        };

    // Automatic lookup, with its switch.
    let top = y;
    y += 10.0;
    let h = title(&mut b, y, "自动划词")?;
    let (_, line) = b.text(
        Zone::Body,
        "选中单词后自动弹出卡片",
        text_x,
        y + h + 2.0,
        240.0,
        style(13.0, false, Ink::Muted),
    )?;
    let middle = y + (h + 2.0 + line) / 2.0;
    let track = rect(right - 40.0, middle - 11.0, 40.0, 22.0);
    let on = settings.enabled;
    b.shape(
        Zone::Body,
        track,
        11.0,
        if on { Fill::Accent } else { Fill::Row },
    );
    let knob_x = if on {
        track.right - 19.0
    } else {
        track.left + 3.0
    };
    b.shape(
        Zone::Body,
        rect(knob_x, middle - 8.0, 16.0, 16.0),
        8.0,
        if on { Fill::OnAccent } else { Fill::Muted },
    );
    y += h + 2.0 + line + 10.0;
    finish_row(&mut b, 0, top, y, SettingsChange::ToggleAuto);
    y += 2.0;

    // The lookup shortcut: a key chip that records a new one.
    let top = y;
    y += 10.0;
    let h = title(&mut b, y, "查词快捷键")?;
    let hint = if view.recording {
        "按下新的组合键，Esc 取消，Backspace 停用"
    } else if settings.lookup_hotkey.is_empty() {
        "已停用，按 Enter 重新设置"
    } else {
        "任何地方按下即可查词"
    };
    let (_, line) = b.text(
        Zone::Body,
        hint,
        text_x,
        y + h + 2.0,
        right - 130.0 - text_x,
        style(13.0, false, Ink::Muted),
    )?;
    let chip = if view.recording {
        "按下组合键…".to_owned()
    } else if settings.lookup_hotkey.is_empty() {
        "未设置".to_owned()
    } else {
        settings.lookup_hotkey.replace('+', " + ")
    };
    let ink = if view.recording {
        Ink::Accent
    } else {
        Ink::Strong
    };
    let pieces = b.frame.pieces.len();
    let (w, ch) = b.text(Zone::Body, &chip, 0.0, 0.0, 200.0, style(13.0, false, ink))?;
    let chip_rect = rect(
        right - w - 20.0,
        y + (h + 2.0 + line) / 2.0 - (ch + 12.0) / 2.0,
        w + 20.0,
        ch + 12.0,
    );
    b.frame.pieces[pieces].x = chip_rect.left + 10.0;
    b.frame.pieces[pieces].y = chip_rect.top + 6.0;
    b.shape(Zone::Body, chip_rect, 8.0, Fill::Row);
    y += h + 2.0 + line;
    if let Some(notice) = &view.notice {
        let (_, nh) = b.text(
            Zone::Body,
            notice,
            text_x,
            y + 6.0,
            right - text_x,
            style(13.0, false, Ink::Warn),
        )?;
        y += nh + 6.0;
    }
    y += 10.0;
    finish_row(&mut b, 1, top, y, SettingsChange::Record);
    y += 2.0;

    y += 8.0;

    let (_, h) = b.text(
        Zone::Body,
        &format!(
            "WordSide {} · 词条来自 Cambridge Dictionary",
            env!("CARGO_PKG_VERSION")
        ),
        PAD,
        y,
        WIDTH - PAD * 2.0,
        style(12.5, false, Ink::Muted),
    )?;
    y += h + 4.0;
    let (w, h) = b.text(
        Zone::Body,
        "第三方许可",
        PAD,
        y,
        200.0,
        style(12.5, false, Ink::Accent),
    )?;
    b.hit(
        Zone::Body,
        rect(PAD - 4.0, y - 3.0, w + 8.0, h + 6.0),
        Action::Licenses,
    );
    y += h + 12.0;

    b.frame.has_foot = true;
    b.text(
        Zone::Foot,
        if view.recording {
            "Esc 取消 · Backspace 停用快捷键"
        } else {
            "↑↓ 选择 · Enter 修改 · Esc 返回"
        },
        PAD,
        10.0,
        WIDTH - PAD * 2.0,
        style(12.5, false, Ink::Muted),
    )?;
    b.frame.head_h = INPUT_H;
    b.frame.body_h = y;
    Ok(b.frame)
}

/// What the head shows: the word, or what the user is typing in its place.
pub struct Head<'a> {
    /// Typing replaces the word; Some("") shows only the caret.
    pub typing: Option<&'a str>,
    /// The word being looked up, shown while the entry loads.
    pub query: &'a str,
}

pub fn build(dwrite: &IDWriteFactory, content: &Content, head: Head) -> Result<Frame> {
    let mut b = Builder {
        dwrite,
        frame: Frame::default(),
        row: None,
        example: false,
    };
    let width = WIDTH - PAD * 2.0;

    // The word. Typing takes its place, with a caret after it.
    let (word, ink) = match (head.typing, content) {
        (Some(typed), _) => (typed, Ink::Strong),
        (None, Content::Entry(view)) => (view.entry.word.as_str(), Ink::Strong),
        (None, Content::Failure(failure)) => (failure.word.as_str(), Ink::Muted),
        (None, Content::Loading) => (head.query, Ink::Strong),
        (None, Content::Empty) => ("", Ink::Strong),
    };
    let word_style = || style(27.0, true, ink);
    let mut y = HEAD_TOP;
    let word_top = y;
    // The word's width and its piece, for the readings that follow it on its line.
    let mut word_end = PAD;
    let mut word_piece = None;
    if word.is_empty() {
        let (_, h) = b.layout("W", width, word_style())?.1;
        if head.typing.is_some() {
            b.frame.caret = Some(rect(PAD, y + h * 0.15, 1.5, h * 0.75));
        }
        y += h;
    } else {
        let at = b.frame.pieces.len();
        let (w, h) = b.text(Zone::Head, word, PAD, y, width, word_style())?;
        word_end = PAD + w;
        word_piece = Some(at);
        if head.typing.is_some() {
            let layout = &b.frame.pieces[at].layout;
            let (mut cx, mut cy, mut metrics) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
            let end = word.encode_utf16().count() as u32;
            unsafe {
                layout.HitTestTextPosition(
                    end.saturating_sub(1),
                    true,
                    &mut cx,
                    &mut cy,
                    &mut metrics,
                )?
            };
            let line = metrics.height;
            b.frame.caret = Some(rect(PAD + cx + 1.0, y + cy + line * 0.15, 1.5, line * 0.75));
        }
        y += h;
    }

    if let Content::Entry(view) = content {
        // The readings of this part of speech follow the word on its line, on its baseline
        // (2026-11-25: the head no longer stacks three short lines with nothing to their
        // right). When they don't fit there they get a line of their own, which scrolls
        // sideways if they don't all fit that either.
        let chips: Vec<usize> = view.tab_chips().collect();
        if !chips.is_empty() {
            let from = b.mark();
            let mut spans = Vec::new();
            let mut x = 0.0;
            let mut line_h: f32 = 0.0;
            for index in chips {
                let (w, h) = b.reading(x, 0.0, &view.chips[index], view.sounds[index], index)?;
                line_h = line_h.max(h);
                spans.push((x, x + w));
                x += w + 6.0;
            }
            let readings_w = x - 6.0;
            let inline_x = word_end + 6.0;
            match word_piece {
                Some(piece) if inline_x + readings_w <= PAD + width + 6.0 => {
                    // Baselines: the reading's text sits 2 below its chip's top.
                    let reading_base = b.baseline(from.0) + 2.0;
                    let word_base = word_top + b.baseline(piece);
                    b.shift(from, inline_x, word_base - reading_base);
                }
                _ => {
                    y += 2.0;
                    b.shift(from, PAD - 6.0, y);
                    let spans = spans
                        .iter()
                        .map(|(l, r)| (l + PAD - 6.0, r + PAD - 6.0))
                        .collect();
                    let row = rect(PAD - 8.0, y, width + 16.0, line_h);
                    b.strip(Strip::Readings, from, row, spans, view.reading_scroll);
                    y += line_h;
                }
            }
        }
        let notes = [
            view.origin(),
            view.tab_chips()
                .any(|index| view.sounds[index] == Sound::Failed)
                .then(|| "发音暂时无法播放，点击重试。".to_owned()),
            (view.coverage == Coverage::English).then(|| "这个词暂无中文释义。".to_owned()),
        ];
        for note in notes.into_iter().flatten() {
            let (_, h) = b.text(
                Zone::Head,
                &note,
                PAD,
                y + 4.0,
                width,
                style(12.5, false, Ink::Muted),
            )?;
            y += h + 4.0;
        }
        // Parts of speech, only when there is more than one to choose from.
        if view.groups.len() > 1 {
            y += 10.0;
            let from = b.mark();
            let mut spans = Vec::new();
            let mut x = PAD;
            let mut tab_h: f32 = 0.0;
            for (index, group) in view.groups.iter().enumerate() {
                let current = index == view.tab;
                let (w, h) = b.text(
                    Zone::Head,
                    &group.label,
                    x,
                    y + 2.0,
                    200.0,
                    style(
                        13.5,
                        current,
                        if current { Ink::Strong } else { Ink::Muted },
                    ),
                )?;
                tab_h = tab_h.max(h + 4.0);
                b.hit(
                    Zone::Head,
                    rect(x - 6.0, y - 4.0, w + 12.0, h + 12.0),
                    Action::Tab(index),
                );
                spans.push((x, x + w));
                x += w + 18.0;
            }
            // More tabs than fit (`in` has seven) scroll sideways inside their row.
            let row = rect(PAD - 8.0, y - 4.0, width + 16.0, tab_h + 8.0);
            b.strip(Strip::Tabs, from, row, spans, view.tab_scroll);
            y += tab_h;
        }
    }
    b.frame.head_h = y + HEAD_GAP;

    let mut body = 0.0;
    match content {
        Content::Empty => {}
        Content::Loading => {
            // Where the first senses will be, until they come.
            b.frame.loading = true;
            let mut y = LIST_TOP + 6.0;
            for (share, h, gap) in [
                (0.38, 15.0, 0.0),
                (0.86, 12.0, 10.0),
                (0.30, 15.0, 20.0),
                (0.72, 12.0, 10.0),
            ] {
                y += gap;
                b.shape(Zone::Body, rect(PAD, y, width * share, h), 5.0, Fill::Row);
                y += h;
            }
            body = y + 12.0;
        }
        // Blocked by Cloudflare, with WebView2 there: the word above and one button, nothing
        // to read (the prototype's state; E15 in the redesign research).
        Content::Failure(failure) if failure.verify != Verify::Off => {
            // Pressed again while the window is open, it brings the window forward.
            let y = 6.0;
            b.button(
                Zone::Body,
                PAD,
                y,
                "去 Cambridge 验证",
                true,
                Action::Verify,
            )?;
            body = y + 44.0;
        }
        Content::Failure(failure) => {
            let mut y = 4.0;
            let (_, h) = b.text(
                Zone::Body,
                failure.notice.title,
                PAD,
                y,
                width,
                style(14.0, true, Ink::Strong),
            )?;
            y += h + 4.0;
            let (_, h) = b.text(
                Zone::Body,
                failure.notice.message,
                PAD,
                y,
                width,
                style(13.0, false, Ink::Soft),
            )?;
            y += h + 10.0;
            for word in &failure.suggestions {
                let row = rect(8.0, y, WIDTH - 16.0, 36.0);
                b.text(
                    Zone::Body,
                    word,
                    PAD,
                    y + 8.0,
                    width,
                    style(14.0, false, Ink::Strong),
                )?;
                b.hit(Zone::Body, row, Action::Suggestion(word.clone()));
                y += 38.0;
            }
            if failure.can_retry() {
                let mut x = PAD;
                if let Some(url) = &failure.source_url {
                    x += b.button(
                        Zone::Body,
                        x,
                        y,
                        "在浏览器打开",
                        true,
                        Action::Open(url.clone()),
                    )?;
                }
                b.button(Zone::Body, x, y, "重试", false, Action::Retry)?;
                y += 44.0;
            }
            body = y + 4.0;
        }
        Content::Entry(view) => {
            let rows = view.visible();
            let places = places(&rows);
            for (index, definition) in rows.into_iter().enumerate() {
                // Laid out from the row's own top; the frame stacks the rows.
                b.row = Some(index);
                b.example = false;
                let place = places[index];
                let left = if place.indent { PHRASE_INDENT } else { 0.0 };
                let gap = if place.apart { PHRASE_APART } else { 0.0 };
                b.frame.insets.push((left, gap));
                let tx = PAD + left;
                let tw = width - left;
                let mut y = ROW_PAD + gap;
                let translated = !definition.translation.trim().is_empty();
                let meaning = definition.text.trim();
                let phrase = definition.phrase.trim();
                if !phrase.is_empty() {
                    // A fixed phrase leads its row, where the Chinese would be: what the
                    // meaning below explains (PRD 2.4 “短语释义”).
                    let (_, h) = b.phrase(
                        phrase,
                        &definition.labels,
                        &view.entry.word,
                        definition.translation.trim(),
                        tx,
                        y,
                        tw,
                    )?;
                    y += h;
                    // `limits [plural]` under limit says only “limit:”: the phrase and its
                    // label say it all.
                    if !meaning.is_empty() && !refers_back(definition, &view.entry.word) {
                        let (_, h) = b.text(
                            Zone::Body,
                            meaning,
                            tx,
                            y + 2.0,
                            tw,
                            style(13.5, false, Ink::Soft).lines(1.45),
                        )?;
                        y += h + 2.0;
                    }
                } else if translated {
                    let (_, h) = b.text(
                        Zone::Body,
                        &definition.translation,
                        tx,
                        y,
                        tw,
                        style(15.5, true, Ink::Strong).lines(1.35),
                    )?;
                    y += h;
                    if !meaning.is_empty() {
                        let (_, h) = b.text(
                            Zone::Body,
                            meaning,
                            tx,
                            y + 2.0,
                            tw,
                            style(13.5, false, Ink::Soft).lines(1.45),
                        )?;
                        y += h + 2.0;
                    }
                } else {
                    // English only: the meaning is the row's first line.
                    let text = if meaning.is_empty() {
                        "暂无释义"
                    } else {
                        meaning
                    };
                    let (_, h) = b.text(
                        Zone::Body,
                        text,
                        tx,
                        y,
                        tw,
                        style(14.5, false, Ink::Strong).lines(1.45),
                    )?;
                    y += h;
                }
                let text_end = y;
                b.example = true;
                if !definition.examples.is_empty() {
                    y += 8.0;
                    for (number, example) in definition.examples.iter().enumerate() {
                        if number > 0 {
                            y += 6.0;
                        }
                        let ex = tx + EXAMPLE_INDENT;
                        let (_, h) = b.text(
                            Zone::Body,
                            &example.text,
                            ex,
                            y,
                            tw - EXAMPLE_INDENT,
                            style(13.0, false, Ink::Soft).lines(1.45).italic(),
                        )?;
                        y += h;
                        if !example.translation.trim().is_empty() {
                            let (_, h) = b.text(
                                Zone::Body,
                                &example.translation,
                                ex,
                                y,
                                tw - EXAMPLE_INDENT,
                                style(13.0, false, Ink::Muted).lines(1.45),
                            )?;
                            y += h;
                        }
                    }
                }
                b.frame.folds.push(Fold {
                    closed: text_end + ROW_PAD,
                    examples: y - text_end,
                });
            }
            b.row = None;
            b.example = false;
            b.frame.opening =
                view.open
                    .iter()
                    .fold(vec![0.0; b.frame.folds.len()], |mut opening, &index| {
                        if let Some(slot) = opening.get_mut(index) {
                            *slot = 1.0;
                        }
                        opening
                    });
            if view.entry.definitions.is_empty() {
                let mut y = 4.0;
                let (_, h) = b.text(
                    Zone::Body,
                    "暂无释义",
                    PAD,
                    y,
                    width,
                    style(14.0, false, Ink::Soft),
                )?;
                y += h + 10.0;
                b.button(
                    Zone::Body,
                    PAD,
                    y,
                    "在 Cambridge 打开",
                    false,
                    Action::Open(view.entry.source_url.clone()),
                )?;
                body = y + 44.0;
            }
        }
    }
    b.frame.body_h = body;
    Ok(b.frame)
}

fn color(rgb: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 255) as f32 / 255.0,
        g: ((rgb >> 8) & 255) as f32 / 255.0,
        b: (rgb & 255) as f32 / 255.0,
        a,
    }
}

pub struct Paint<'a> {
    pub target: &'a ID2D1HwndRenderTarget,
    pub theme: &'a Theme,
    pub glass: bool,
    /// Glass text's rendering; None leaves the target's own (ClearType on an opaque card).
    pub text: Option<&'a TextParams>,
    pub frame: &'a Frame,
    pub scroll: f32,
    /// The mouse position in the card, while it is over the card.
    pub mouse: Option<(f32, f32)>,
    /// Each sense row's highlight, and how far it is dimmed for another's, 0 to 1.
    pub tints: &'a [f32],
    pub dims: &'a [f32],
    /// The scroll glow's brightness, 0 resting to 1 just scrolled.
    pub glow: f32,
    /// An end the wheel pushed against, and how bright it is.
    pub edge: Option<(Edge, f32)>,
    /// The loading bars' brightness, 0 to 1.
    pub pulse: f32,
    /// While the size changes: its percentage by the bottom-right corner, how strongly it
    /// shows (0 to 1), and whether it is 100%, which shows in the accent colour.
    pub badge: Option<(&'a IDWriteTextLayout, f32, bool)>,
    /// What the glass lays over itself for what is behind it (glass only).
    pub behind: Option<Behind<'a>>,
    /// The scroll glow's and the lit edge's colour, taken from the scene; None for the
    /// theme's own.
    pub glow_colour: Option<u32>,
}

/// The fill thickened and the colour glowing through, cell by cell (`backdrop::layer`):
/// premultiplied blue, green, red and alpha bytes, `cols` across, the first cell's top-left
/// corner at `at` and each `cell` across, in the card's units. `strength` fades it out once
/// the card is dragged off what it was measured on.
pub struct Behind<'a> {
    pub cells: &'a [u8],
    pub cols: usize,
    pub at: (f32, f32),
    pub cell: f32,
    pub strength: f32,
}

/// The size badge's text, laid out once per change.
pub fn badge_layout(dwrite: &IDWriteFactory, text: &str) -> Result<IDWriteTextLayout> {
    let b = Builder {
        dwrite,
        frame: Frame::default(),
        row: None,
        example: false,
    };
    Ok(b.layout(text, 200.0, style(12.5, true, Ink::Strong))?.0)
}

/// Two gradient stops' worth of one colour, for a brush that fades it.
fn stops(rgb: u32, list: &[(f32, f32)]) -> Vec<D2D1_GRADIENT_STOP> {
    list.iter()
        .map(|&(position, a)| D2D1_GRADIENT_STOP {
            position,
            color: color(rgb, a),
        })
        .collect()
}

unsafe fn linear(
    target: &ID2D1HwndRenderTarget,
    list: &[D2D1_GRADIENT_STOP],
    from: Vector2,
    to: Vector2,
) -> Result<ID2D1LinearGradientBrush> {
    let collection =
        target.CreateGradientStopCollection(list, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
    target.CreateLinearGradientBrush(
        &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: from,
            endPoint: to,
        },
        None,
        &collection,
    )
}

/// The cells stretched over the card with linear filtering: each blends into the next, so
/// no grid shows (the prototype blurs its cells).
unsafe fn draw_behind(target: &ID2D1HwndRenderTarget, behind: &Behind) -> Result<()> {
    let cols = behind.cols.max(1);
    let rows = behind.cells.len() / 4 / cols;
    if rows == 0 {
        return Ok(());
    }
    let properties = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    let bitmap = target.CreateBitmap(
        D2D_SIZE_U {
            width: cols as u32,
            height: rows as u32,
        },
        Some(behind.cells.as_ptr() as _),
        cols as u32 * 4,
        &properties,
    )?;
    let (x, y) = behind.at;
    let to = rect(x, y, cols as f32 * behind.cell, rows as f32 * behind.cell);
    target.DrawBitmap(
        &bitmap,
        Some(&to),
        behind.strength,
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
        None,
    );
    Ok(())
}

/// Draws what `draw` paints through a mask: `mask`'s alpha says how much of it shows.
unsafe fn masked(
    target: &ID2D1HwndRenderTarget,
    bounds: D2D_RECT_F,
    mask: ID2D1LinearGradientBrush,
    draw: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let layer = target.CreateLayer(None)?;
    let params = D2D1_LAYER_PARAMETERS {
        contentBounds: bounds,
        geometricMask: ManuallyDrop::new(None),
        maskAntialiasMode: D2D1_ANTIALIAS_MODE_ALIASED,
        maskTransform: Matrix3x2::identity(),
        opacity: 1.0,
        opacityBrush: ManuallyDrop::new(Some(mask.into())),
        layerOptions: D2D1_LAYER_OPTIONS_NONE,
    };
    target.PushLayer(&params, &layer);
    let drawn = draw();
    target.PopLayer();
    drop(ManuallyDrop::into_inner(params.opacityBrush));
    drawn
}

fn rounded(rect: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    }
}

pub fn paint(p: Paint) -> Result<()> {
    let Paint {
        target,
        theme,
        glass,
        text,
        frame,
        scroll,
        mouse,
        tints,
        dims,
        glow,
        edge,
        pulse,
        badge,
        behind,
        glow_colour,
    } = p;
    let glow_colour = glow_colour.unwrap_or(theme.glow);
    // Text lands on whole pixels, so whatever moves with it does too.
    let mut dpi = (96.0, 96.0);
    unsafe { target.GetDpi(&mut dpi.0, &mut dpi.1) };
    let px = dpi.1 / 96.0;
    let snap = |y: f32| (y * px).round() / px;
    let hovered = mouse.and_then(|(x, y)| frame.hovered(x, y, scroll));
    unsafe {
        let brush = |rgb: u32, a: f32| target.CreateSolidColorBrush(&color(rgb, a), None);
        let ink = brush(theme.ink, 1.0)?;
        let ink2 = brush(theme.ink2, 1.0)?;
        let muted = brush(theme.muted, 1.0)?;
        let accent = brush(theme.accent, 1.0)?;
        let on_accent = brush(theme.on_accent, 1.0)?;
        let warn = brush(theme.warn, 1.0)?;
        let row = brush(theme.row.0, theme.row.1)?;
        let tint = brush(theme.accent, 0.14)?;
        let line = brush(theme.line.0, theme.line.1)?;
        // On an opaque card a white tile would vanish into the light fill.
        let hover = if glass {
            brush(theme.hover.0, theme.hover.1)?
        } else {
            brush(theme.row.0, theme.row.1)?
        };
        let ink_of = |value: Ink| match value {
            Ink::Strong => &ink,
            Ink::Soft => &ink2,
            Ink::Muted => &muted,
            Ink::Accent => &accent,
            Ink::OnAccent => &on_accent,
            Ink::Warn => &warn,
        };
        let fill_of = |value: Fill| match value {
            Fill::Row => &row,
            Fill::Accent => &accent,
            Fill::Tint => &tint,
            Fill::Muted => &muted,
            Fill::OnAccent => &on_accent,
        };

        target.BeginDraw();
        target.SetTransform(&Matrix3x2::identity());
        if glass {
            // ClearType needs an opaque background, so glass text is grayscale.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.Clear(Some(&color(0, 0.0)));
            let fill = brush(theme.fill, theme.glass)?;
            target.FillRectangle(&rect(0.0, 0.0, WIDTH + 2.0, 4000.0), &fill);
            if let Some(behind) = behind.filter(|behind| behind.strength > 0.0) {
                draw_behind(target, &behind)?;
            }
            // A soft sheen from the top and a lit top edge: glass catching the light.
            let sheen = linear(
                target,
                &stops(0xffffff, &[(0.0, theme.sheen), (1.0, 0.0)]),
                Vector2 { X: 0.0, Y: 0.0 },
                Vector2 { X: 0.0, Y: 72.0 },
            )?;
            target.FillRectangle(&rect(0.0, 0.0, WIDTH + 2.0, 72.0), &sheen);
            let rim = brush(0xffffff, theme.rim)?;
            target.FillRectangle(&rect(10.0, 0.0, WIDTH - 20.0, 1.0), &rim);
        } else {
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_DEFAULT);
            target.Clear(Some(&color(theme.fill, 1.0)));
        }

        let body_top = frame.head_h;
        let body_h = frame.visible_body();
        let foot_top = body_top + body_h;
        let text_at = |piece: &Piece, y: f32, alpha: f32| {
            if let Some(text) = text {
                target.SetTextRenderingParams(if piece.han { &text.han } else { &text.latin });
            }
            let brush = ink_of(piece.ink);
            if alpha < 1.0 {
                brush.SetOpacity(alpha);
            }
            for (mark, range) in &piece.marks {
                let ink = ink_of(*mark);
                if alpha < 1.0 {
                    ink.SetOpacity(alpha);
                }
                if let Ok(effect) = ink.cast::<windows::core::IUnknown>() {
                    let _ = piece.layout.SetDrawingEffect(&effect, *range);
                }
            }
            target.DrawTextLayout(
                Vector2 { X: piece.x, Y: y },
                &piece.layout,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
            if alpha < 1.0 {
                brush.SetOpacity(1.0);
                for (mark, _) in &piece.marks {
                    ink_of(*mark).SetOpacity(1.0);
                }
            }
        };
        // Everything in `zone` that isn't in a sense row.
        let draw = |zone: Zone, dy: f32| {
            if let Some((_, r)) = hovered.filter(|(hovered, _)| *hovered == zone) {
                target.FillRoundedRectangle(&rounded(moved(r, 0.0, dy), 8.0), &row);
            }
            if zone == Zone::Body {
                if let Some((top, bottom)) = frame.selected {
                    target.FillRoundedRectangle(
                        &rounded(rect(8.0, top + dy, WIDTH - 16.0, bottom - top), 10.0),
                        &row,
                    );
                }
            }
            for shape in frame.shapes.iter().filter(|s| s.zone == zone) {
                let fill = fill_of(shape.fill);
                let alpha = if zone == Zone::Body && frame.loading {
                    0.45 + 0.55 * pulse
                } else {
                    1.0
                };
                fill.SetOpacity(alpha);
                target
                    .FillRoundedRectangle(&rounded(moved(shape.rect, 0.0, dy), shape.radius), fill);
                fill.SetOpacity(1.0);
            }
            for piece in frame
                .pieces
                .iter()
                .filter(|p| p.zone == zone && p.row.is_none())
            {
                text_at(piece, piece.y + dy, 1.0);
            }
        };

        target.PushAxisAlignedClip(
            &rect(0.0, 0.0, WIDTH, frame.head_h),
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        draw(Zone::Head, 0.0);
        for strip in &frame.rows {
            // The edge with more past it fades out, so the row reads as one that scrolls.
            // The fade is a mask on what is in it, not a colour over it: glass shows
            // whatever is behind the card, and no colour would match it.
            let fades = (strip.scroll > 0.5, strip.scroll < strip.max_scroll - 0.5);
            let edge = TAB_FADE / (strip.rect.right - strip.rect.left);
            let alpha = |faded: bool| if faded { 0.0 } else { 1.0 };
            let mask = linear(
                target,
                &stops(
                    0,
                    &[
                        (0.0, alpha(fades.0)),
                        (edge, 1.0),
                        (1.0 - edge, 1.0),
                        (1.0, alpha(fades.1)),
                    ],
                ),
                Vector2 {
                    X: strip.rect.left,
                    Y: 0.0,
                },
                Vector2 {
                    X: strip.rect.right,
                    Y: 0.0,
                },
            )?;
            if strip.max_scroll > 0.0 {
                masked(target, strip.rect, mask, || {
                    draw(Zone::Strip(strip.strip), 0.0);
                    Ok(())
                })?;
            } else {
                draw(Zone::Strip(strip.strip), 0.0);
            }
        }
        if let Some(caret) = frame.caret {
            target.FillRectangle(&caret, &ink);
        }
        target.PopAxisAlignedClip();
        // The settings page keeps its rules under the title and above the foot.
        if frame.has_foot {
            for y in [INPUT_H, foot_top] {
                target.DrawLine(
                    Vector2 { X: 0.0, Y: y },
                    Vector2 { X: WIDTH, Y: y },
                    &line,
                    1.0,
                    None,
                );
            }
        }

        if body_h > 0.0 {
            let view = rect(0.0, body_top, WIDTH, body_h);
            target.PushAxisAlignedClip(&view, D2D1_ANTIALIAS_MODE_ALIASED);
            let dy = snap(body_top - scroll);
            let body = || -> Result<()> {
                draw(Zone::Body, dy);
                let (tops, _) = frame.stacked();
                for (index, &top) in tops.iter().enumerate() {
                    let h = frame.row_height(index);
                    let (left, gap) = frame.inset(index);
                    let area = rect(8.0 + left, top + gap + dy, WIDTH - 16.0 - left, h - gap);
                    if area.bottom < body_top || area.top > foot_top {
                        continue;
                    }
                    let lit = tints.get(index).copied().unwrap_or(0.0);
                    if lit > 0.0 {
                        hover.SetOpacity(lit);
                        target.FillRoundedRectangle(&rounded(area, 10.0), &hover);
                        hover.SetOpacity(1.0);
                    }
                    let alpha = 1.0 - (1.0 - DIMMED) * dims.get(index).copied().unwrap_or(0.0);
                    // Examples show as far as the row is open, and fade in a little ahead
                    // of it.
                    let open = frame.opening.get(index).copied().unwrap_or(0.0);
                    let shown = (open * 1.25).min(1.0);
                    target.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_ALIASED);
                    for piece in frame.pieces.iter().filter(|p| p.row == Some(index)) {
                        if piece.example && shown <= 0.0 {
                            continue;
                        }
                        let y = snap(top + dy + piece.y);
                        if y > foot_top {
                            continue;
                        }
                        text_at(piece, y, alpha * if piece.example { shown } else { 1.0 });
                    }
                    target.PopAxisAlignedClip();
                }
                Ok(())
            };
            // More above or below: the list fades out toward that edge. Only the two thin
            // bands at the edges go through a mask, so the layers stay small.
            let max = frame.max_scroll();
            let bands = [
                (body_top, FADE_TOP.min(body_h / 2.0), scroll > 2.0, true),
                (
                    foot_top - FADE_BOTTOM.min(body_h / 2.0),
                    FADE_BOTTOM.min(body_h / 2.0),
                    scroll < max - 2.0,
                    false,
                ),
            ];
            let middle_top = body_top + bands[0].1;
            target.PushAxisAlignedClip(
                &rect(0.0, middle_top, WIDTH, bands[1].0 - middle_top),
                D2D1_ANTIALIAS_MODE_ALIASED,
            );
            body()?;
            target.PopAxisAlignedClip();
            for (top, height, faded, upper) in bands {
                let band = rect(0.0, top, WIDTH, height);
                target.PushAxisAlignedClip(&band, D2D1_ANTIALIAS_MODE_ALIASED);
                if max > 0.0 && faded {
                    let (from, to) = if upper { (0.0, 1.0) } else { (1.0, 0.0) };
                    let mask = linear(
                        target,
                        &stops(0, &[(0.0, from), (1.0, to)]),
                        Vector2 { X: 0.0, Y: top },
                        Vector2 {
                            X: 0.0,
                            Y: top + height,
                        },
                    )?;
                    masked(target, band, mask, body)?;
                } else {
                    body()?;
                }
                target.PopAxisAlignedClip();
            }
            target.PopAxisAlignedClip();

            // The glow: where the list is, as a soft light at the right edge in place of a
            // scroll bar, brighter just after scrolling.
            if let Some((at, length)) = indicator(scroll, body_h, frame.content_h()) {
                let top = body_top + at;
                let core = rect(WIDTH - 8.0, top, 3.0, length);
                let light = linear(
                    target,
                    &stops(glow_colour, &[(0.0, 0.0), (0.5, 0.8), (1.0, 0.0)]),
                    Vector2 { X: 0.0, Y: top },
                    Vector2 {
                        X: 0.0,
                        Y: top + length,
                    },
                )?;
                let strength = 0.55 + 0.45 * glow;
                for grow in [6.0, 4.0, 2.0] {
                    light.SetOpacity(0.12 * strength);
                    let halo = rect(
                        core.left - grow,
                        core.top - grow,
                        3.0 + grow * 2.0,
                        length + grow * 2.0,
                    );
                    target.FillRoundedRectangle(&rounded(halo, 1.5 + grow), &light);
                }
                light.SetOpacity(strength);
                target.FillRoundedRectangle(&rounded(core, 1.5), &light);
            }
        }

        // The end the wheel pushed against lights up softly.
        if let Some((side, strength)) = edge.filter(|(_, strength)| *strength > 0.0) {
            let height = 28.0;
            let (top, centre) = match side {
                Edge::Top => (body_top - 6.0, body_top - 6.0),
                Edge::Bottom => {
                    let bottom = frame.height() - 4.0;
                    (bottom - height, bottom)
                }
            };
            let list = stops(glow_colour, &[(0.0, 0.3), (0.7, 0.0)]);
            let collection = target.CreateGradientStopCollection(
                &list,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            )?;
            let light = target.CreateRadialGradientBrush(
                &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center: Vector2 {
                        X: WIDTH / 2.0,
                        Y: centre,
                    },
                    gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
                    radiusX: (WIDTH - 20.0) / 2.0 * 1.4,
                    radiusY: height * 1.4,
                },
                None,
                &collection,
            )?;
            light.SetOpacity(strength);
            target.FillRectangle(&rect(10.0, top, WIDTH - 20.0, height), &light);
        }

        if frame.has_foot {
            draw(Zone::Foot, foot_top);
        }

        if let Some((layout, strength, default)) = badge.filter(|(_, s, _)| *s > 0.0) {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let (w, h) = (metrics.width + 16.0, metrics.height + 6.0);
            let pill = rect(WIDTH - 14.0 - w, frame.height() - 12.0 - h, w, h);
            let back = brush(theme.fill, 0.92)?;
            back.SetOpacity(0.92 * strength);
            target.FillRoundedRectangle(&rounded(pill, h / 2.0), &back);
            let ink = if default { &accent } else { &ink2 };
            ink.SetOpacity(strength);
            target.DrawTextLayout(
                Vector2 {
                    X: pill.left + 8.0,
                    Y: pill.top + 3.0,
                },
                layout,
                ink,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
            ink.SetOpacity(1.0);
        }
        target.EndDraw(None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: the word coloured inside a longer word, or the colour landing on the wrong
    // letters when the phrase has a slash or several uses of the word.
    #[test]
    fn the_word_is_found_in_a_phrase_as_a_whole_word() {
        let at = |phrase: &str, word: &str| {
            word_ranges(phrase, word)
                .iter()
                .map(|r| (r.startPosition, r.length))
                .collect::<Vec<_>>()
        };
        assert_eq!(at("set light to something", "light"), [(4, 5)]);
        assert_eq!(at("light eater/drinker/smoker", "light"), [(0, 5)]);
        assert_eq!(
            at("make light work of something/doing something", "light"),
            [(5, 5)]
        );
        assert_eq!(at("Run a tight ship", "run"), [(0, 3)]);
        assert_eq!(at("lightly", "light"), []);
        assert_eq!(at("run and run", "run"), [(0, 3), (8, 3)]);
        assert_eq!(
            at("the runs", "run"),
            [],
            "a different word form stays plain"
        );
    }

    // Catches: a card above the word growing past the word's line (covering it) when another
    // part of speech is longer, a limited card not shrinking when it is shorter, and what
    // doesn't fit not scrolling.
    #[test]
    fn a_limited_card_shrinks_freely_and_scrolls_past_its_limit() {
        let mut frame = Frame {
            head_h: 100.0,
            folds: vec![Fold {
                closed: 60.0,
                examples: 0.0,
            }],
            ..Frame::default()
        };
        frame.set_limit(Some(300.0));
        // Shorter than the limit: its own height, head 100 + list (2 + 60 + 6) + bottom 8.
        assert_eq!(frame.height(), 176.0);
        assert_eq!(frame.max_scroll(), 0.0);
        frame.folds.push(Fold {
            closed: 400.0,
            examples: 0.0,
        });
        assert_eq!(frame.height(), 300.0, "no taller than the limit");
        // List 2 + 60 + 400 + 6 = 468 in 300 - 100 - 8 = 192.
        assert_eq!(frame.max_scroll(), 276.0);
        frame.set_limit(None);
        assert_eq!(
            frame.height(),
            MAX_CARD,
            "unlimited: up to the tallest card"
        );
    }

    // Catches: a card above the word opening only as tall as its first part of speech, so a
    // longer one is squeezed flat under the word line (maintainer, 2026-11-26), and room kept
    // past the limit.
    #[test]
    fn a_card_keeps_room_for_its_longest_part_of_speech() {
        let mut frame = Frame {
            head_h: 100.0,
            folds: vec![Fold {
                closed: 60.0,
                examples: 0.0,
            }],
            ..Frame::default()
        };
        frame.set_least(Some(330.0));
        assert_eq!(frame.height(), 330.0, "room below a short part of speech");
        assert_eq!(frame.max_scroll(), 0.0);
        frame.set_limit(Some(300.0));
        assert_eq!(frame.height(), 300.0, "never past the word line");
        frame.set_limit(None);
        frame.set_least(Some(900.0));
        assert_eq!(frame.height(), MAX_CARD, "never past the tallest card");
    }

    #[test]
    fn the_selected_tab_scrolls_fully_into_view_and_no_further() {
        let frame = Frame {
            rows: vec![
                Row {
                    strip: Strip::Readings,
                    rect: rect(12.0, 40.0, 376.0, 28.0),
                    scroll: 0.0,
                    max_scroll: 0.0,
                    spans: vec![(14.0, 200.0), (202.0, 380.0)],
                },
                Row {
                    strip: Strip::Tabs,
                    rect: rect(12.0, 0.0, 376.0, 30.0),
                    scroll: 0.0,
                    max_scroll: 200.0,
                    spans: vec![(20.0, 80.0), (100.0, 160.0), (420.0, 480.0), (540.0, 580.0)],
                },
            ],
            ..Frame::default()
        };
        // Already in view: stays.
        assert_eq!(frame.reveal_tab(1, 0.0), 0.0);
        // Off to the right: its right edge lands just inside the fade.
        assert_eq!(frame.reveal_tab(2, 0.0), 480.0 - (388.0 - TAB_FADE));
        // The last one can't scroll past the end.
        assert_eq!(frame.reveal_tab(3, 0.0), 200.0);
        // Back to the first: all the way left.
        assert_eq!(frame.reveal_tab(0, 150.0), 0.0);
        assert_eq!(frame.scrolling_strip_at(200.0, 10.0), Some(Strip::Tabs));
        // Readings that fit don't scroll, so a drag there is just a click.
        assert_eq!(frame.scrolling_strip_at(200.0, 50.0), None);
        assert_eq!(frame.max_strip_scroll(Strip::Readings), 0.0);
    }

    #[test]
    fn lines_with_chinese_render_apart_from_latin_ones() {
        assert!(has_han("记录，记载"));
        assert!(has_han("剑桥高阶英语 · 例句 1"));
        assert!(has_han("（数据库的）"));
        assert!(!has_han("the best result ever achieved"));
        assert!(!has_han("/ˈrek.ɔːd/"));
        assert!(!has_han("\u{E71A}"));
    }

    #[test]
    fn rows_move_as_examples_open_and_clicks_find_the_row_under_them() {
        let mut frame = Frame {
            head_h: 100.0,
            folds: vec![
                Fold {
                    closed: 50.0,
                    examples: 40.0,
                },
                Fold {
                    closed: 60.0,
                    examples: 0.0,
                },
            ],
            opening: vec![0.0, 0.0],
            ..Frame::default()
        };
        // 2 + 50 + 60 + 6: all of it shows.
        assert_eq!(frame.visible_body(), 118.0);
        assert_eq!(frame.height(), 100.0 + 118.0 + BOTTOM);
        assert_eq!(frame.sense_at(200.0, 100.0 + 60.0, 0.0), Some(1));
        assert!(
            !frame.clickable(200.0, 100.0 + 60.0, 0.0),
            "nothing to open there"
        );
        assert!(frame.clickable(200.0, 100.0 + 10.0, 0.0));
        assert_eq!(
            frame.sense_at(4.0, 100.0 + 60.0, 0.0),
            None,
            "outside the rows' sides"
        );
        assert_eq!(
            frame.sense_at(200.0, 100.0 + 1.0, 0.0),
            None,
            "the list's top padding"
        );
        frame.set_opening(vec![1.0, 0.0]);
        // The first row's examples pushed the second 40 down.
        assert_eq!(frame.sense_at(200.0, 100.0 + 60.0, 0.0), Some(0));
        assert_eq!(frame.sense_at(200.0, 100.0 + 100.0, 0.0), Some(1));
        assert_eq!(frame.hit(200.0, 100.0 + 100.0, 0.0), Some(Action::Sense(1)));
        assert_eq!(frame.visible_body(), 158.0);
        // Scrolled 30 down, the same point is 30 further into the list.
        assert_eq!(frame.sense_at(200.0, 100.0 + 70.0, 30.0), Some(1));
    }

    #[test]
    fn a_row_that_is_opening_comes_into_view_with_its_examples() {
        let mut frame = Frame {
            head_h: 100.0,
            folds: vec![
                Fold {
                    closed: 100.0,
                    examples: 0.0,
                };
                5
            ],
            opening: vec![0.0; 5],
            ..Frame::default()
        };
        frame.folds[2].examples = 80.0;
        // Row 2 runs 202 to 302 shut, to 382 open; 312 of list in view.
        assert_eq!(
            frame.reveal_sense(2, 0.0, false),
            302.0 + FADE_BOTTOM - 312.0
        );
        assert_eq!(
            frame.reveal_sense(2, 0.0, true),
            382.0 + FADE_BOTTOM - 312.0
        );
        // Taller than the view: its top stays in view rather than its end.
        frame.folds[2].examples = 400.0;
        assert_eq!(frame.reveal_sense(2, 0.0, true), 202.0 - FADE_TOP);
    }

    #[test]
    fn a_long_list_scrolls_inside_the_tallest_card() {
        let frame = Frame {
            head_h: 100.0,
            folds: vec![
                Fold {
                    closed: 100.0,
                    examples: 0.0,
                };
                5
            ],
            opening: vec![0.0; 5],
            ..Frame::default()
        };
        // 420 tall at most: 100 head, 8 under the list, 312 of list in view.
        assert_eq!(frame.height(), MAX_CARD);
        assert_eq!(frame.visible_body(), 312.0);
        assert_eq!(frame.max_scroll(), 2.0 + 500.0 + 6.0 - 312.0);
        // The fourth row (302 to 402) comes into view clear of the bottom fade, no further.
        assert_eq!(
            frame.reveal_sense(3, 0.0, false),
            402.0 + FADE_BOTTOM - 312.0
        );
        assert_eq!(
            frame.reveal_sense(0, 150.0, false),
            0.0,
            "back up to the very top"
        );
        assert_eq!(
            frame.reveal_sense(1, 70.0, false),
            70.0,
            "already clear of the fades: stays"
        );
        assert_eq!(
            frame.reveal_sense(1, 100.0, false),
            102.0 - FADE_TOP,
            "out from under the top fade"
        );
        assert_eq!(
            frame.reveal_sense(4, 0.0, false),
            frame.max_scroll(),
            "the last row: the end"
        );
    }
}
