//! Hover lookup (PRD 2.4 “悬空取词”; final designs of 2026-11-28, round 1, and of 2026-11-30,
//! rounds 2 and 3): the lookup shortcut turns the pointer into an I-beam with a small loop
//! the moment it is pressed, grey until it points at a word read;
//! resting on a word for 0.3 s reads and highlights it, a line runs under it for 0.9 s and
//! the card opens (1.2 s in all), or a click opens it. A word joined by `-`, `/`, `_` or a
//! capital gives the part under the pointer, and a press dragged across the line selects
//! letters like any selection. This part is the rules alone: what to do on each event,
//! tested here. The windows, hooks and the reading itself are elsewhere and only follow its
//! answers.
use crate::{
    capture::ScreenRect,
    ocr::{self, Seen, Tone},
};
use std::time::{Duration, Instant};

/// Resting this long reads the word under the pointer; the highlight shows then.
pub const STILL: Duration = Duration::from_millis(300);
/// The line under the word runs this long, then the card opens.
pub const LINE: Duration = Duration::from_millis(900);
/// After the pointer leaves a word, its highlight waits this long, then fades.
pub const LINGER: Duration = Duration::from_millis(400);
/// Moving less than this (DIPs) still counts as resting.
const STILL_REACH: f32 = 2.0;
/// The word's own rectangle grows by this much (DIPs) each way for “still on the word”.
const WORD_MARGIN: f32 = 3.0;
/// Leaving a part of a word takes this much (DIPs) past its edges, so the pointer near
/// where two parts meet doesn't flick between them.
const PART_MARGIN: f32 = 2.0;
/// A press that moves further than this (DIPs) is a drag.
const DRAG: f32 = 3.0;
/// A drag selects within one line, at most this many words and characters.
const DRAG_WORDS: usize = 5;
const DRAG_CHARS: usize = 80;

/// Whether a capture with this failure leaves hover lookup going: nothing selected, or
/// nothing the program would give (an image, a video, a scanned page), or no answer in
/// time, or a clipboard that could not be kept (so nothing was copied or read, and hover
/// lookup never touches the clipboard). Failures that mean the text is protected or
/// something went wrong (the clipboard not put back) keep their own notice.
pub fn enters(code: &str) -> bool {
    matches!(
        code,
        "no_selection"
            | "unreported_selection"
            | "unsupported"
            | "copy_unavailable"
            | "clipboard_unavailable"
            | "timeout"
    )
}

/// What the shortcut's press does (round 2): the pointer comes at the press, before the
/// capture it starts has read anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    /// Hovering already: hover lookup ends now (an open card stays).
    Exit,
    /// Hover lookup starts now; the capture's result is still to come.
    Enter,
    /// No English OCR: nothing at the press; the result is shown as ever.
    Wait,
}

/// What to do with the shortcut's capture result when it comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// As ever: the word's card, the failure's notice, or (nothing selected) hover lookup
    /// or the typing card. Automatic captures always get this.
    Show,
    /// Nothing selected: hover lookup, already going, goes on; nothing shows.
    Stay,
    /// A selection, or a failure with its own notice: hover lookup ends, then as ever.
    ExitAndShow,
    /// Hover lookup acted first, or ended: the result is not wanted.
    Drop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Pending {
    #[default]
    Idle,
    /// Hover lookup started at the press; the result counts.
    Hovering,
    /// No hover lookup at the press; the result counts as ever.
    Waiting,
    /// The result is to be dropped.
    Void,
}

/// The lookup shortcut and the capture each press starts.
#[derive(Debug, Default)]
pub struct Shortcut {
    pending: Pending,
}

/// A highlight: the deep part, and under it the pad of the whole word when the part is
/// less than the word.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub deep: ScreenRect,
    pub pad: Option<ScreenRect>,
    pub tone: Tone,
}

/// What a card is opened for: the text looked up, its rectangle (screen pixels) and tone.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub text: String,
    pub rect: ScreenRect,
    pub tone: Tone,
    /// Read again in an enlarged strip (round 5): see `queries`.
    pub again: bool,
}

/// What looking a found word up asks the dictionary for, in turn (the first it has is
/// shown): with `1` and `0` between letters as `l` and `o` first (round 5 did it only for a
/// word read again, and after the word as read; 12-01: OCR's digits in a word are letters),
/// then the word as hover lookup read it, never put through the selection's rule again
/// (`macOS/Windows`, `page_down`, `e.g.` would fail it); then a selection's fallbacks.
pub fn queries(found: &Found) -> Vec<String> {
    let mut words: Vec<String> = ocr::fix_digits(&found.text).into_iter().collect();
    words.push(found.text.clone());
    for word in crate::selection_input::fallback_words(&found.text) {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words
}

/// What a reading came back with.
#[derive(Clone, Debug, PartialEq)]
pub enum Reading {
    /// The line of the word under the pointer.
    Word(Seen),
    /// No word there, or a password box under the pointer (R-08): nothing was read.
    Nothing,
}

/// What the window side has to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Do {
    /// Read the word at this point (screen pixels); the answer comes back with `serial`.
    Read { at: (i32, i32), serial: u64 },
    /// Highlight this; with `line`, the line starts running under the deep part. `slide`:
    /// the same word, so the deep part slides over and the pad stays.
    Highlight { mark: Mark, line: bool, slide: bool },
    /// A drag's selection, letter edge to letter edge (empty when they meet).
    Select { rect: ScreenRect, tone: Tone },
    /// The line stops (the highlight stays).
    StopLine,
    /// The highlight (or the selection) fades out.
    Unhighlight,
    /// The pointer goes faint and small (true) or back to normal (false).
    Faint(bool),
    /// The pointer's ink: black while it points at what is highlighted or drags (true),
    /// grey while still looking (false). Sent only when it changes (round 3).
    Ink(bool),
    /// Open the card for this.
    Open(Found),
    /// Put the card away.
    CloseCard,
    /// Start typing a word with this letter, in a card at the pointer.
    Type(char),
    /// Leave hover lookup (the card, if open, stays).
    Exit,
}

/// A key while hovering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    /// Esc. (The lookup shortcut again ends hover lookup through the app, which hears it.)
    Esc,
    /// A letter without Ctrl, Alt or the Windows key: typing.
    Letter(char),
    /// Anything else (paging, arrows, space): the program under the pointer gets it.
    Other,
}

/// Characters `from..to` of word `word` of the line read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    word: usize,
    from: usize,
    to: usize,
}

/// The left button held down on a word.
#[derive(Clone, Copy, Debug)]
struct Held {
    at: (i32, i32),
    /// Moved further than 3: a drag, from this letter edge (word, edge) to that one.
    drag: Option<((usize, usize), (usize, usize))>,
    /// Esc during the drag: the release does nothing.
    dropped: bool,
}

/// The state of one stay in hover lookup.
#[derive(Debug)]
pub struct Hover {
    scale: f32,
    /// Where the pointer came to rest and since when.
    rest: Option<((i32, i32), Instant)>,
    /// This rest has been read (or is being read).
    asked: bool,
    serial: u64,
    /// The last line read, and the part of it highlighted.
    seen: Option<Seen>,
    spot: Option<Spot>,
    /// A drag's selection, kept after its release opened the card.
    chosen: Option<ScreenRect>,
    /// The line is running, since then.
    line: Option<Instant>,
    /// The pointer left the highlighted word then.
    left: Option<Instant>,
    /// The pointer is faint, since the pointer rested here.
    faint: Option<(i32, i32)>,
    card: bool,
    held: Option<Held>,
    /// Where the pointer is now, and whether its ink is black.
    pointer: (i32, i32),
    ink: bool,
}

impl Shortcut {
    /// The shortcut was pressed (`hovering` now, English OCR `ocr`).
    pub fn pressed(&mut self, hovering: bool, ocr: bool) -> Press {
        if hovering {
            self.pending = Pending::Void;
            Press::Exit
        } else if ocr {
            self.pending = Pending::Hovering;
            Press::Enter
        } else {
            self.pending = Pending::Waiting;
            Press::Wait
        }
    }

    /// Hover lookup acted first (a card, typing) or ended: the result is not wanted.
    pub fn void(&mut self) {
        if self.pending == Pending::Hovering {
            self.pending = Pending::Void;
        }
    }

    /// A capture started; false when its result is not wanted (the card stays as it is).
    pub fn started(&self, manual: bool) -> bool {
        !(manual && self.pending == Pending::Void)
    }

    /// A capture's result: a word (`None`) or a failure's code.
    pub fn result(&mut self, manual: bool, failure: Option<&str>) -> Answer {
        if !manual {
            return Answer::Show;
        }
        match std::mem::take(&mut self.pending) {
            Pending::Void => Answer::Drop,
            Pending::Hovering if failure.is_some_and(enters) => Answer::Stay,
            Pending::Hovering => Answer::ExitAndShow,
            Pending::Idle | Pending::Waiting => Answer::Show,
        }
    }
}

/// Characters `from..to` of `text`.
fn chars(text: &str, from: usize, to: usize) -> String {
    text.chars()
        .skip(from)
        .take(to.saturating_sub(from))
        .collect()
}

fn grown(r: ScreenRect, by: i32) -> ScreenRect {
    ScreenRect {
        left: r.left - by,
        top: r.top - by,
        right: r.right + by,
        bottom: r.bottom + by,
    }
}

fn holds(r: ScreenRect, at: (i32, i32)) -> bool {
    (r.left..=r.right).contains(&at.0) && (r.top..=r.bottom).contains(&at.1)
}

impl Hover {
    /// Starts hovering with the pointer at `at`, on a screen of this `scale`; a card may
    /// already be open.
    pub fn new(at: (i32, i32), scale: f32, card: bool, now: Instant) -> Self {
        Self {
            scale,
            rest: Some((at, now)),
            asked: false,
            serial: 0,
            seen: None,
            spot: None,
            chosen: None,
            line: None,
            left: None,
            faint: None,
            card,
            held: None,
            pointer: at,
            ink: false,
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// The card opened or went away (by any route). An open card stops the line: only a
    /// click changes its word.
    pub fn card(&mut self, open: bool) -> Vec<Do> {
        let out = self.card_inner(open);
        self.inked(out)
    }

    pub fn moved(&mut self, at: (i32, i32), now: Instant) -> Vec<Do> {
        self.pointer = at;
        let out = self.moved_inner(at, now);
        self.inked(out)
    }

    /// Time passing: reads after a rest, the line running out, a highlight left behind.
    pub fn tick(&mut self, now: Instant) -> Vec<Do> {
        let out = self.tick_inner(now);
        self.inked(out)
    }

    pub fn read(&mut self, serial: u64, reading: Reading, now: Instant) -> Vec<Do> {
        let out = self.read_inner(serial, reading, now);
        self.inked(out)
    }

    /// The left button went down at `at` (not on the card). The program never gets it, nor
    /// its release. On a word of the line read: that part is highlighted, and the release
    /// opens it, unless the press drags. Elsewhere: the card goes, or hover lookup ends.
    pub fn press(&mut self, at: (i32, i32)) -> Vec<Do> {
        self.pointer = at;
        let out = self.press_inner(at);
        self.inked(out)
    }

    /// The left button came up: a click opens what it pressed; a drag looks up its letters.
    pub fn release(&mut self, at: (i32, i32)) -> Vec<Do> {
        self.pointer = at;
        let out = self.release_inner(at);
        self.inked(out)
    }

    /// A key; true when hover lookup takes it (the program doesn't get it).
    pub fn key(&mut self, key: Key, now: Instant) -> (bool, Vec<Do>) {
        let (taken, out) = self.key_inner(key, now);
        (taken, self.inked(out))
    }

    /// A wheel turn: the program gets it; the highlight goes, and the next rest reads again.
    pub fn wheel(&mut self, now: Instant) -> Vec<Do> {
        let out = self.wheel_inner(now);
        self.inked(out)
    }

    /// Adds `Do::Ink` when the pointer's ink changes (round 3): black while it is on what
    /// is highlighted (the test resting and leaving use) and that is not being left, or
    /// while a drag selects; grey otherwise, and always while faint.
    fn inked(&mut self, mut out: Vec<Do>) -> Vec<Do> {
        let dragging = self
            .held
            .is_some_and(|held| held.drag.is_some() && !held.dropped);
        let black = self.faint.is_none()
            && (dragging
                || ((self.spot.is_some() || self.chosen.is_some())
                    && self.left.is_none()
                    && self.on_target(self.pointer)));
        if black != self.ink {
            self.ink = black;
            out.push(Do::Ink(black));
        }
        out
    }

    fn card_inner(&mut self, open: bool) -> Vec<Do> {
        self.card = open;
        if open && self.line.take().is_some() {
            vec![Do::StopLine]
        } else {
            vec![]
        }
    }

    fn moved_inner(&mut self, at: (i32, i32), now: Instant) -> Vec<Do> {
        let mut out = Vec::new();
        if self.faint.is_some_and(|from| self.far(from, at)) {
            self.faint = None;
            out.push(Do::Faint(false));
        }
        if self.held.is_some() {
            out.extend(self.drag(at));
            return out;
        }
        if self.on_target(at) {
            self.left = None;
        } else if self.on_word(at) {
            // Another part of the same word: the line stops; the next rest moves over.
            if self.line.take().is_some() {
                out.push(Do::StopLine);
            }
            self.left = None;
        } else if (self.spot.is_some() || self.chosen.is_some()) && self.left.is_none() {
            if self.line.take().is_some() {
                out.push(Do::StopLine);
            }
            self.left = Some(now);
        }
        if self.rest.is_none_or(|(from, _)| self.far(from, at)) {
            self.rest = Some((at, now));
            self.asked = false;
            // Whatever is being read belongs to where the pointer was.
            self.serial += 1;
        }
        out
    }

    /// Time passing: reads after a rest, the line running out, a highlight left behind.
    fn tick_inner(&mut self, now: Instant) -> Vec<Do> {
        let mut out = Vec::new();
        if self.held.is_some() {
            return out;
        }
        if self.line.is_some_and(|since| now >= since + LINE) {
            self.line = None;
            if let Some(found) = self.spot.and_then(|spot| self.found(spot)) {
                out.push(Do::Open(found));
            }
        }
        if self.left.is_some_and(|since| now >= since + LINGER) {
            self.left = None;
            self.spot = None;
            self.chosen = None;
            out.push(Do::Unhighlight);
        }
        if let Some((at, since)) = self.rest {
            if !self.asked && now >= since + STILL && !self.on_target(at) {
                self.asked = true;
                match self.spot.filter(|_| self.on_word(at)) {
                    // Another part of the word read: no new reading, the highlight moves.
                    Some(spot) => {
                        if let Some(next) = self.spot_at(spot.word, at.0) {
                            if next != spot {
                                self.spot = Some(next);
                                self.line = (!self.card).then_some(now);
                                out.push(Do::Highlight {
                                    mark: self.mark(next),
                                    line: !self.card,
                                    slide: true,
                                });
                            }
                        }
                    }
                    None => out.push(Do::Read {
                        at,
                        serial: self.serial,
                    }),
                }
            }
        }
        out
    }

    fn read_inner(&mut self, serial: u64, reading: Reading, now: Instant) -> Vec<Do> {
        if serial != self.serial || !self.asked {
            return vec![];
        }
        let at = self.rest.map_or((0, 0), |(at, _)| at);
        let spot = match reading {
            Reading::Word(seen) => {
                let word = seen.at;
                self.seen = Some(seen);
                self.spot_at(word, at.0)
            }
            Reading::Nothing => None,
        };
        match spot {
            Some(spot) => {
                self.spot = Some(spot);
                self.chosen = None;
                self.left = None;
                self.line = (!self.card).then_some(now);
                vec![Do::Highlight {
                    mark: self.mark(spot),
                    line: !self.card,
                    slide: false,
                }]
            }
            None => {
                self.faint = Some(at);
                vec![Do::Faint(true)]
            }
        }
    }

    /// The left button went down at `at` (not on the card). The program never gets it, nor
    /// its release. On a word of the line read: that part is highlighted, and the release
    /// opens it, unless the press drags. Elsewhere: the card goes, or hover lookup ends.
    fn press_inner(&mut self, at: (i32, i32)) -> Vec<Do> {
        let target = self
            .word_under(at)
            .and_then(|word| self.spot_at(word, at.0));
        let Some(spot) = target else {
            return if self.card {
                vec![Do::CloseCard]
            } else {
                vec![Do::Exit]
            };
        };
        let mut out = Vec::new();
        if self.line.take().is_some() {
            out.push(Do::StopLine);
        }
        let before = self.spot;
        if before != Some(spot) || self.chosen.is_some() {
            out.push(Do::Highlight {
                mark: self.mark(spot),
                line: false,
                slide: before.is_some_and(|b| b.word == spot.word) && self.chosen.is_none(),
            });
        }
        self.spot = Some(spot);
        self.chosen = None;
        self.left = None;
        self.held = Some(Held {
            at,
            drag: None,
            dropped: false,
        });
        out
    }

    /// The left button came up: a click opens what it pressed; a drag looks up its letters.
    fn release_inner(&mut self, at: (i32, i32)) -> Vec<Do> {
        let _ = at;
        let Some(held) = self.held.take() else {
            return vec![];
        };
        if held.dropped {
            return vec![];
        }
        match held.drag {
            Some((from, to)) => {
                let tone = self.seen.as_ref().map_or(Tone::Middle, |seen| seen.tone);
                let picked = self
                    .selection(from, to)
                    .filter(|_| !self.across_a_symbol(from, to))
                    .and_then(|(text, rect)| Some((ocr::lookup(&text)?, rect)));
                self.spot = None;
                match picked {
                    Some((text, rect)) => {
                        self.chosen = Some(rect);
                        let again = self.seen.as_ref().is_some_and(|seen| {
                            let (a, b) = (from.0.min(to.0), from.0.max(to.0));
                            seen.words[a..=b].iter().any(|token| token.again)
                        });
                        vec![Do::Open(Found {
                            text,
                            rect,
                            tone,
                            again,
                        })]
                    }
                    None => {
                        self.chosen = None;
                        vec![Do::Unhighlight]
                    }
                }
            }
            None => self
                .spot
                .and_then(|spot| self.found(spot))
                .map(Do::Open)
                .into_iter()
                .collect(),
        }
    }

    /// A key; true when hover lookup takes it (the program doesn't get it).
    fn key_inner(&mut self, key: Key, now: Instant) -> (bool, Vec<Do>) {
        if key == Key::Esc {
            if let Some(held) = self.held.as_mut().filter(|held| held.drag.is_some()) {
                // Back to how it was at the press, and the release does nothing.
                held.drag = None;
                held.dropped = true;
                let out = self
                    .spot
                    .map(|spot| Do::Highlight {
                        mark: self.mark(spot),
                        line: false,
                        slide: false,
                    })
                    .into_iter()
                    .collect();
                return (true, out);
            }
        }
        if let Some(held) = self.held.as_mut() {
            held.dropped = true;
        }
        match key {
            Key::Esc if self.card => (true, vec![Do::CloseCard]),
            Key::Esc => (true, vec![Do::Exit]),
            Key::Letter(letter) => {
                let mut out = Vec::new();
                if self.line.take().is_some() {
                    out.push(Do::StopLine);
                }
                out.push(Do::Type(letter));
                (true, out)
            }
            Key::Other => (false, self.clear(now)),
        }
    }

    /// A wheel turn: the program gets it; the highlight goes, and the next rest reads again.
    fn wheel_inner(&mut self, now: Instant) -> Vec<Do> {
        self.clear(now)
    }

    /// When the next `tick` has something to do, if anything waits.
    pub fn next(&self) -> Option<Instant> {
        if self.held.is_some() {
            return None;
        }
        let read = self
            .rest
            .filter(|&(at, _)| !self.asked && !self.on_target(at))
            .map(|(_, since)| since + STILL);
        [
            read,
            self.line.map(|since| since + LINE),
            self.left.map(|since| since + LINGER),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The page moved under the pointer: what was read there no longer holds.
    fn clear(&mut self, now: Instant) -> Vec<Do> {
        let mut out = Vec::new();
        if self.line.take().is_some() {
            out.push(Do::StopLine);
        }
        if self.spot.take().is_some() | self.chosen.take().is_some() {
            out.push(Do::Unhighlight);
        }
        self.seen = None;
        self.held = None;
        self.left = None;
        if let Some((at, _)) = self.rest {
            self.rest = Some((at, now));
        }
        self.asked = false;
        self.serial += 1;
        out
    }

    /// The button held and the pointer at `at`: past 3 it is a drag, and its selection
    /// runs from the letter edge nearest the press to the one nearest the pointer.
    fn drag(&mut self, at: (i32, i32)) -> Vec<Do> {
        let Some(held) = self.held else {
            return vec![];
        };
        if held.dropped {
            return vec![];
        }
        let reach = DRAG * self.scale;
        let (dx, dy) = ((at.0 - held.at.0) as f32, (at.1 - held.at.1) as f32);
        if held.drag.is_none() && (dx * dx + dy * dy).sqrt() <= reach {
            return vec![];
        }
        let (Some(from), Some(mut to)) = (self.edge_near(held.at.0), self.edge_near(at.0)) else {
            return vec![];
        };
        // One line, five words at most.
        if to.0 > from.0 + (DRAG_WORDS - 1) {
            let word = from.0 + DRAG_WORDS - 1;
            to = (word, self.length(word));
        } else if to.0 + (DRAG_WORDS - 1) < from.0 {
            to = (from.0 - (DRAG_WORDS - 1), 0);
        }
        if held.drag.is_some_and(|(_, old)| old == to) {
            return vec![];
        }
        // Past 80 characters it grows no more.
        let Some((_, rect)) = self.selection(from, to) else {
            return vec![];
        };
        if let Some(held) = self.held.as_mut() {
            held.drag = Some((from, to));
        }
        let tone = self.seen.as_ref().map_or(Tone::Middle, |seen| seen.tone);
        vec![Do::Select { rect, tone }]
    }

    /// The letter edge of the line nearest to `x`: (word, edge).
    fn edge_near(&self, x: i32) -> Option<(usize, usize)> {
        let seen = self.seen.as_ref()?;
        seen.words
            .iter()
            .enumerate()
            .flat_map(|(word, token)| {
                token
                    .edges
                    .iter()
                    .enumerate()
                    .map(move |(edge, &ex)| ((ex - x).abs(), (word, edge)))
            })
            .min_by_key(|&(far, _)| far)
            .map(|(_, place)| place)
    }

    /// Whether the letters between two edges lie on both sides of a symbol inside one word
    /// OCR read (round 4: `Users\developer`), which is no word to look up.
    fn across_a_symbol(&self, a: (usize, usize), b: (usize, usize)) -> bool {
        let Some(seen) = self.seen.as_ref() else {
            return false;
        };
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        // The pieces giving the selection a character, left to right.
        let giving: Vec<usize> = (from.0..=to.0)
            .filter(|&k| {
                let start = if k == from.0 { from.1 } else { 0 };
                let end = if k == to.0 { to.1 } else { self.length(k) };
                end > start
            })
            .collect();
        giving
            .windows(2)
            .any(|pair| seen.words[pair[0]].word == seen.words[pair[1]].word)
    }

    fn length(&self, word: usize) -> usize {
        self.seen
            .as_ref()
            .and_then(|seen| seen.words.get(word))
            .map_or(0, |token| token.edges.len().saturating_sub(1))
    }

    /// The text between two letter edges (words joined by one space) and its rectangle;
    /// `None` past 80 characters.
    fn selection(&self, a: (usize, usize), b: (usize, usize)) -> Option<(String, ScreenRect)> {
        let seen = self.seen.as_ref()?;
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        let mut parts = Vec::new();
        let (mut top, mut bottom) = (i32::MAX, i32::MIN);
        for word in from.0..=to.0 {
            let token = seen.words.get(word)?;
            let start = if word == from.0 { from.1 } else { 0 };
            let end = if word == to.0 {
                to.1
            } else {
                token.edges.len() - 1
            };
            parts.push(chars(&token.text, start, end));
            top = top.min(token.rect.top);
            bottom = bottom.max(token.rect.bottom);
        }
        let text = parts.join(" ");
        if text.chars().count() > DRAG_CHARS {
            return None;
        }
        let left = seen.words[from.0].edges[from.1];
        let right = seen.words[to.0].edges[to.1];
        Some((
            text,
            ScreenRect {
                left,
                top,
                right,
                bottom,
            },
        ))
    }

    /// The word of the line under `at` (its rectangle grown by 3), the highlighted first.
    fn word_under(&self, at: (i32, i32)) -> Option<usize> {
        let seen = self.seen.as_ref()?;
        let margin = (WORD_MARGIN * self.scale).round() as i32;
        let on = |word: usize| {
            seen.words
                .get(word)
                .is_some_and(|token| holds(grown(token.rect, margin), at))
        };
        self.spot
            .map(|spot| spot.word)
            .filter(|&word| on(word))
            .or_else(|| (0..seen.words.len()).find(|&word| on(word)))
    }

    /// The core of a word (what can be looked up) and its parts.
    fn shape(&self, word: usize) -> Option<(usize, usize, Vec<ocr::Part>)> {
        let token = self.seen.as_ref()?.words.get(word)?;
        // Round 4: a piece of a path too short to be a word (the C of `C:\`).
        if token.short {
            return None;
        }
        let (start, end) = ocr::core(&token.text)?;
        let core = chars(&token.text, start, end);
        ocr::lookup(&core)?;
        Some((start, end, ocr::parts(&core)))
    }

    /// What `x` points at in `word`: the part under it when the word has parts and that
    /// part has two letters or more, else the whole word. `None` for no word.
    fn spot_at(&self, word: usize, x: i32) -> Option<Spot> {
        let (start, end, parts) = self.shape(word)?;
        let whole = Spot {
            word,
            from: start,
            to: end,
        };
        if parts.len() < 2 {
            return Some(whole);
        }
        let edges = &self.seen.as_ref()?.words[word].edges;
        let index = (1..parts.len())
            .filter(|&i| x >= (edges[start + parts[i - 1].end] + edges[start + parts[i].start]) / 2)
            .count();
        let part = parts[index];
        let spot = Spot {
            word,
            from: start + part.start,
            to: start + part.end,
        };
        let text = &self.seen.as_ref()?.words[word].text;
        Some(
            if part.alone && ocr::lookup(&chars(text, spot.from, spot.to)).is_some() {
                spot
            } else {
                whole
            },
        )
    }

    /// The rectangle of a spot: its letter edges across, its word's height.
    fn rect_of(&self, spot: Spot) -> Option<ScreenRect> {
        let token = self.seen.as_ref()?.words.get(spot.word)?;
        Some(ScreenRect {
            left: token.edges[spot.from],
            top: token.rect.top,
            right: token.edges[spot.to],
            bottom: token.rect.bottom,
        })
    }

    /// The whole word a spot is in (its core).
    fn whole_of(&self, spot: Spot) -> Option<Spot> {
        let (start, end, _) = self.shape(spot.word)?;
        Some(Spot {
            word: spot.word,
            from: start,
            to: end,
        })
    }

    fn mark(&self, spot: Spot) -> Mark {
        let empty = ScreenRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let whole = self.whole_of(spot).unwrap_or(spot);
        Mark {
            deep: self.rect_of(spot).unwrap_or(empty),
            pad: (whole != spot).then(|| self.rect_of(whole)).flatten(),
            tone: self.seen.as_ref().map_or(Tone::Middle, |seen| seen.tone),
        }
    }

    fn found(&self, spot: Spot) -> Option<Found> {
        let token = self.seen.as_ref()?.words.get(spot.word)?;
        Some(Found {
            text: ocr::lookup(&chars(&token.text, spot.from, spot.to))?,
            rect: self.rect_of(spot)?,
            tone: self.seen.as_ref()?.tone,
            again: token.again,
        })
    }

    fn far(&self, from: (i32, i32), to: (i32, i32)) -> bool {
        let (dx, dy) = ((to.0 - from.0) as f32, (to.1 - from.1) as f32);
        (dx * dx + dy * dy).sqrt() > STILL_REACH * self.scale
    }

    /// Whether `at` is on what is highlighted: a whole word or a selection grown by 3; a
    /// part from where it meets its neighbours, 2 further either way, and its word's height
    /// grown by 3.
    fn on_target(&self, at: (i32, i32)) -> bool {
        let margin = (WORD_MARGIN * self.scale).round() as i32;
        if let Some(chosen) = self.chosen {
            return holds(grown(chosen, margin), at);
        }
        let Some(spot) = self.spot else {
            return false;
        };
        let (Some(whole), Some(word)) = (
            self.whole_of(spot),
            self.whole_of(spot).and_then(|w| self.rect_of(w)),
        ) else {
            return false;
        };
        if whole == spot {
            return holds(grown(word, margin), at);
        }
        let (Some((start, _, parts)), Some(seen)) = (self.shape(spot.word), self.seen.as_ref())
        else {
            return false;
        };
        let edges = &seen.words[spot.word].edges;
        let index = parts
            .iter()
            .position(|part| start + part.start == spot.from)
            .unwrap_or(0);
        let meet = |i: usize| (edges[start + parts[i - 1].end] + edges[start + parts[i].start]) / 2;
        let left = if index == 0 { word.left } else { meet(index) };
        let right = if index + 1 == parts.len() {
            word.right
        } else {
            meet(index + 1)
        };
        let side = (PART_MARGIN * self.scale).round() as i32;
        (left - side..=right + side).contains(&at.0)
            && (word.top - margin..=word.bottom + margin).contains(&at.1)
    }

    /// Whether `at` is on the highlighted word (or selection), grown by 3.
    fn on_word(&self, at: (i32, i32)) -> bool {
        let margin = (WORD_MARGIN * self.scale).round() as i32;
        if let Some(chosen) = self.chosen {
            return holds(grown(chosen, margin), at);
        }
        self.spot
            .and_then(|spot| self.whole_of(spot))
            .and_then(|whole| self.rect_of(whole))
            .is_some_and(|word| holds(grown(word, margin), at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::Token;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }
    /// A word at `left` on the line at 100–120, 10 pixels a character.
    fn token(text: &str, left: i32) -> Token {
        let n = text.chars().count() as i32;
        Token {
            text: text.into(),
            rect: rect(left, 100, left + 10 * n, 120),
            edges: (0..=n).map(|i| left + 10 * i).collect(),
            word: 0,
            short: false,
            again: false,
        }
    }
    /// A line of words at these places, the pointer on word `at`.
    fn line(words: &[(&str, i32)], at: usize) -> Reading {
        Reading::Word(Seen {
            words: words
                .iter()
                .enumerate()
                .map(|(i, &(text, left))| Token {
                    word: i,
                    ..token(text, left)
                })
                .collect(),
            at,
            tone: Tone::Light,
        })
    }
    fn found(text: &str, left: i32, right: i32) -> Found {
        Found {
            again: false,
            text: text.into(),
            rect: rect(left, 100, right, 120),
            tone: Tone::Light,
        }
    }
    fn whole(left: i32, right: i32) -> Mark {
        Mark {
            deep: rect(left, 100, right, 120),
            pad: None,
            tone: Tone::Light,
        }
    }
    fn part(left: i32, right: i32, word: (i32, i32)) -> Mark {
        Mark {
            deep: rect(left, 100, right, 120),
            pad: Some(rect(word.0, 100, word.1, 120)),
            tone: Tone::Light,
        }
    }
    fn ms(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }
    fn serial(actions: &[Do]) -> u64 {
        actions
            .iter()
            .find_map(|action| match action {
                Do::Read { serial, .. } => Some(*serial),
                _ => None,
            })
            .expect("a read")
    }
    /// Enters at `at`, rests, and has `reading` read there at 0.31 s.
    fn rested(at: (i32, i32), reading: Reading, card: bool) -> (Hover, Instant) {
        let t = Instant::now();
        let mut h = Hover::new(at, 1.0, card, t);
        let s = serial(&h.tick(ms(t, 300)));
        h.read(s, reading, ms(t, 310));
        (h, t)
    }
    /// Enters at (50, 110), rests, and has `habit` (40–90) read and highlighted.
    fn on_habit(card: bool) -> (Hover, Instant) {
        rested((50, 110), line(&[("habit", 40)], 0), card)
    }

    // Catches: the shortcut's capture result shown after hover lookup already acted (or
    // ended), dropped when it should show, or a dropped result outliving its one capture;
    // hover lookup not ending on a selection or a protected box; a timeout ending it.
    #[test]
    fn the_shortcut_starts_hover_lookup_at_the_press() {
        let mut s = Shortcut::default();
        // With English OCR: hover lookup at the press; nothing selected keeps it going.
        assert_eq!(s.pressed(false, true), Press::Enter);
        assert!(s.started(true));
        assert_eq!(
            s.result(false, None),
            Answer::Show,
            "automatic captures pass"
        );
        assert_eq!(s.result(true, Some("no_selection")), Answer::Stay);
        // A selection: out of hover lookup, and its card.
        s.pressed(false, true);
        assert_eq!(s.result(true, None), Answer::ExitAndShow);
        // A failure with its own notice: out, and the notice. A timeout is nothing selected.
        s.pressed(false, true);
        assert_eq!(s.result(true, Some("protected")), Answer::ExitAndShow);
        s.pressed(false, true);
        assert_eq!(s.result(true, Some("timeout")), Answer::Stay);
        // Hover lookup acted first: the start leaves the card, the result goes.
        s.pressed(false, true);
        s.void();
        assert!(!s.started(true));
        assert!(s.started(false));
        assert_eq!(s.result(true, None), Answer::Drop);
        // Only that one result.
        assert_eq!(s.result(true, None), Answer::Show);
        // Pressed while hovering: out now, and what its capture brings goes.
        assert_eq!(s.pressed(true, true), Press::Exit);
        assert_eq!(s.result(true, Some("no_selection")), Answer::Drop);
        // No English OCR: nothing at the press, and the result as ever.
        assert_eq!(s.pressed(false, false), Press::Wait);
        s.void();
        assert_eq!(s.result(true, Some("no_selection")), Answer::Show);
    }

    // Catches: hover lookup taking over a failure that has its own notice (a password box),
    // or ending where nothing selected could be read (round 2: a timeout too).
    #[test]
    fn which_failures_go_to_hover_lookup() {
        for code in [
            "no_selection",
            "unreported_selection",
            "unsupported",
            "copy_unavailable",
            "timeout",
            // The clipboard could not be kept, so nothing was copied and nothing read
            // (12-01: a copied file left the shortcut stuck on this notice).
            "clipboard_unavailable",
        ] {
            assert!(enters(code), "{code}");
        }
        for code in [
            "protected",
            "source_changed",
            "invalid_selection",
            "access_denied",
            "clipboard_restore_failed",
            "read_error",
        ] {
            assert!(!enters(code), "{code}");
        }
    }

    // Catches: reading before the 0.3 s rest, or reading over and over while resting.
    #[test]
    fn a_rest_of_0_3_s_reads_once() {
        let t = Instant::now();
        let mut h = Hover::new((50, 110), 1.0, false, t);
        assert_eq!(h.tick(ms(t, 299)), vec![]);
        assert_eq!(h.next(), Some(ms(t, 300)));
        let asked = h.tick(ms(t, 300));
        assert!(matches!(asked[..], [Do::Read { at: (50, 110), .. }]));
        assert_eq!(h.tick(ms(t, 600)), vec![]);
    }

    // Catches: a jitter of 2 restarting the wait, or a real move (3) not restarting it.
    #[test]
    fn moving_2_still_rests_3_does_not() {
        let t = Instant::now();
        let mut h = Hover::new((50, 110), 1.0, false, t);
        h.moved((52, 110), ms(t, 100));
        assert_eq!(h.tick(ms(t, 300)).len(), 1);
        let mut h = Hover::new((50, 110), 1.0, false, t);
        h.moved((53, 110), ms(t, 100));
        assert_eq!(h.tick(ms(t, 300)), vec![]);
        assert_eq!(h.tick(ms(t, 400)).len(), 1);
        // At 200 % the reach is 4.
        let mut h = Hover::new((50, 110), 2.0, false, t);
        h.moved((54, 110), ms(t, 100));
        assert_eq!(h.tick(ms(t, 300)).len(), 1);
    }

    // Catches: the line missing, the card opening before 1.2 s, or not at all.
    #[test]
    fn the_line_runs_0_9_s_then_the_card_opens() {
        let t = Instant::now();
        let mut h = Hover::new((50, 110), 1.0, false, t);
        let s = serial(&h.tick(ms(t, 300)));
        let shown = h.read(s, line(&[("habit", 40)], 0), ms(t, 300));
        assert_eq!(
            shown,
            vec![
                Do::Highlight {
                    mark: whole(40, 90),
                    line: true,
                    slide: false
                },
                Do::Ink(true)
            ]
        );
        assert_eq!(h.tick(ms(t, 1199)), vec![]);
        assert_eq!(h.next(), Some(ms(t, 1200)));
        assert_eq!(h.tick(ms(t, 1200)), vec![Do::Open(found("habit", 40, 90))]);
        h.card(true);
        assert_eq!(h.tick(ms(t, 3000)), vec![]);
    }

    // Catches: an answer for a place the pointer has left being shown.
    #[test]
    fn a_late_reading_is_dropped() {
        let t = Instant::now();
        let mut h = Hover::new((50, 110), 1.0, false, t);
        let s = serial(&h.tick(ms(t, 300)));
        h.moved((200, 110), ms(t, 305));
        assert_eq!(h.read(s, line(&[("habit", 40)], 0), ms(t, 310)), vec![]);
    }

    // Catches: moving inside the word stopping the line, or leaving it not stopping it;
    // the highlight going at once instead of after 0.4 s.
    #[test]
    fn leaving_the_word_stops_the_line_and_fades_later() {
        let (mut h, t) = on_habit(false);
        // Inside, and within the 3 around it: the line keeps running.
        assert_eq!(h.moved((70, 110), ms(t, 400)), vec![]);
        assert_eq!(h.moved((92, 98), ms(t, 500)), vec![]);
        assert_eq!(h.tick(ms(t, 800)), vec![]);
        // Out: the line stops now, the highlight 0.4 s later; resting there reads afresh.
        assert_eq!(
            h.moved((94, 110), ms(t, 900)),
            vec![Do::StopLine, Do::Ink(false)]
        );
        assert_eq!(h.tick(ms(t, 1199)), vec![]);
        assert!(matches!(h.tick(ms(t, 1200))[..], [Do::Read { .. }]));
        assert_eq!(h.tick(ms(t, 1299)), vec![]);
        assert_eq!(h.tick(ms(t, 1300)), vec![Do::Unhighlight]);
        // No card at 1.2 s from the start.
        assert_eq!(h.tick(ms(t, 1500)), vec![]);
    }

    // Catches: a reading while resting on the highlighted word replacing the line.
    #[test]
    fn resting_again_on_the_same_word_reads_nothing_new() {
        let (mut h, t) = on_habit(false);
        h.moved((75, 110), ms(t, 400));
        assert_eq!(h.tick(ms(t, 700)), vec![]);
    }

    // Catches: a second word opening its own card while one is open (only a click may).
    #[test]
    fn with_a_card_open_another_word_only_highlights() {
        let (mut h, t) = on_habit(false);
        h.tick(ms(t, 1200));
        h.card(true);
        h.moved((300, 110), ms(t, 1300));
        let s = serial(&h.tick(ms(t, 1600)));
        let shown = h.read(s, line(&[("facts", 280)], 0), ms(t, 1610));
        assert_eq!(
            shown,
            vec![
                Do::Highlight {
                    mark: whole(280, 330),
                    line: false,
                    slide: false
                },
                Do::Ink(true)
            ]
        );
        // Resting on it: no line, so no card of its own, and the old word's fade is over.
        assert_eq!(h.tick(ms(t, 5000)), vec![]);
        // A click on it switches the card.
        assert_eq!(h.press((300, 110)), vec![]);
        assert_eq!(
            h.release((300, 110)),
            vec![Do::Open(found("facts", 280, 330))]
        );
    }

    // Catches: a click opening at the press (a drag could not start), or opening the old word.
    #[test]
    fn a_click_on_the_word_opens_it_on_release() {
        let (mut h, t) = on_habit(false);
        assert_eq!(h.press((60, 110)), vec![Do::StopLine]);
        assert_eq!(h.release((61, 111)), vec![Do::Open(found("habit", 40, 90))]);
        h.card(true);
        assert_eq!(h.tick(ms(t, 2000)), vec![]);
    }

    // Catches: a click on nothing ignored, or exiting while a card is open (it goes first).
    #[test]
    fn a_click_on_nothing_closes_the_card_then_exits() {
        let (mut h, t) = on_habit(false);
        h.tick(ms(t, 1200));
        h.card(true);
        assert_eq!(h.press((500, 500)), vec![Do::CloseCard, Do::Ink(false)]);
        h.card(false);
        assert_eq!(h.press((500, 500)), vec![Do::Exit]);
    }

    // Catches: the pointer not going faint where nothing is read, or not coming back on a move.
    #[test]
    fn nothing_there_makes_the_ring_faint_until_it_moves() {
        let t = Instant::now();
        let mut h = Hover::new((500, 500), 1.0, false, t);
        let s = serial(&h.tick(ms(t, 300)));
        assert_eq!(
            h.read(s, Reading::Nothing, ms(t, 305)),
            vec![Do::Faint(true)]
        );
        assert_eq!(h.moved((502, 500), ms(t, 400)), vec![]);
        assert_eq!(h.moved((503, 500), ms(t, 450)), vec![Do::Faint(false)]);
        assert_eq!(h.tick(ms(t, 600)), vec![]);
        assert_eq!(h.tick(ms(t, 750)).len(), 1);
    }

    // Catches: Esc exiting with a card open, or Esc reaching the program.
    #[test]
    fn esc_closes_the_card_first_then_exits() {
        let (mut h, t) = on_habit(false);
        h.tick(ms(t, 1200));
        h.card(true);
        assert_eq!(h.key(Key::Esc, ms(t, 1300)), (true, vec![Do::CloseCard]));
        h.card(false);
        assert_eq!(h.key(Key::Esc, ms(t, 1400)), (true, vec![Do::Exit]));
    }

    // Catches: letters reaching the program instead of typing, or paging keys swallowed.
    #[test]
    fn letters_type_other_keys_go_through_and_clear() {
        let (mut h, t) = on_habit(false);
        assert_eq!(
            h.key(Key::Letter('h'), ms(t, 400)),
            (true, vec![Do::StopLine, Do::Type('h')])
        );
        let (mut h, t) = on_habit(false);
        assert_eq!(
            h.key(Key::Other, ms(t, 400)),
            (false, vec![Do::StopLine, Do::Unhighlight, Do::Ink(false)])
        );
        // Then the next rest reads again, from the time of the key.
        assert_eq!(h.tick(ms(t, 699)), vec![]);
        assert_eq!(h.tick(ms(t, 700)).len(), 1);
    }

    // Catches: the wheel leaving a stale highlight on a page that moved, or not reading again.
    #[test]
    fn the_wheel_clears_and_reads_again_after_a_rest() {
        let (mut h, t) = on_habit(false);
        assert_eq!(
            h.wheel(ms(t, 500)),
            vec![Do::StopLine, Do::Unhighlight, Do::Ink(false)]
        );
        assert_eq!(h.tick(ms(t, 799)), vec![]);
        assert_eq!(h.tick(ms(t, 800)).len(), 1);
        // A wheel with nothing highlighted clears nothing.
        assert_eq!(h.wheel(ms(t, 900)), vec![]);
    }

    // Catches: the whole compound highlighted and looked up instead of the part under the
    // pointer, the pad missing, or the line under the whole word. `self-driving` at 0–120:
    // self 0–40, the hyphen 40–50, driving 50–120.
    #[test]
    fn a_compound_word_gives_the_part_under_the_pointer() {
        let (mut h, t) = rested((20, 110), line(&[("self-driving", 0)], 0), false);
        let t2 = Instant::now();
        let mut fresh = Hover::new((20, 110), 1.0, false, t2);
        let s = serial(&fresh.tick(ms(t2, 300)));
        assert_eq!(
            fresh.read(s, line(&[("self-driving", 0)], 0), ms(t2, 300)),
            vec![
                Do::Highlight {
                    mark: part(0, 40, (0, 120)),
                    line: true,
                    slide: false
                },
                Do::Ink(true)
            ]
        );
        assert_eq!(h.tick(ms(t, 1210)), vec![Do::Open(found("self", 0, 40))]);
    }

    // Catches: a move to the next part reading the screen again, the line running on, the
    // switch coming before the 0.3 s rest, or the pointer near where parts meet (within 2
    // of 45, the hyphen's middle) flicking between them.
    #[test]
    fn another_part_of_the_word_takes_a_rest_and_slides_over() {
        let (mut h, t) = rested((20, 110), line(&[("self-driving", 0)], 0), false);
        // Up to 47 is still self.
        assert_eq!(h.moved((44, 110), ms(t, 400)), vec![]);
        assert_eq!(h.moved((47, 110), ms(t, 420)), vec![]);
        // 50 is past it, still on the word: the line stops, the highlight stays.
        assert_eq!(
            h.moved((50, 110), ms(t, 450)),
            vec![Do::StopLine, Do::Ink(false)]
        );
        assert_eq!(h.tick(ms(t, 749)), vec![]);
        assert_eq!(
            h.tick(ms(t, 750)),
            vec![
                Do::Highlight {
                    mark: part(50, 120, (0, 120)),
                    line: true,
                    slide: true
                },
                Do::Ink(true)
            ]
        );
        assert_eq!(
            h.tick(ms(t, 1650)),
            vec![Do::Open(found("driving", 50, 120))]
        );
    }

    // Catches: a one-letter part (T of T-shirt) looked up by itself.
    #[test]
    fn a_one_letter_part_gives_the_whole_word() {
        let t = Instant::now();
        let mut h = Hover::new((5, 110), 1.0, false, t);
        let s = serial(&h.tick(ms(t, 300)));
        assert_eq!(
            h.read(s, line(&[("T-shirt", 0)], 0), ms(t, 300)),
            vec![
                Do::Highlight {
                    mark: whole(0, 70),
                    line: true,
                    slide: false
                },
                Do::Ink(true)
            ]
        );
        assert_eq!(h.tick(ms(t, 1200)), vec![Do::Open(found("T-shirt", 0, 70))]);
    }

    // Round 3 (black while pointing at what is highlighted, grey otherwise). Catches: the
    // pointer staying grey on a word read, staying black after leaving its part, grey on a
    // word highlighted while the card is open, or turning grey mid-drag.
    #[test]
    fn the_pointer_turns_black_on_the_word_read() {
        let t = Instant::now();
        let mut h = Hover::new((50, 110), 1.0, false, t);
        let s = serial(&h.tick(ms(t, 300)));
        let shown = h.read(s, line(&[("habit", 40)], 0), ms(t, 300));
        assert_eq!(shown.last(), Some(&Do::Ink(true)));
        // Only on a change: moving inside the word sends nothing.
        assert_eq!(h.moved((70, 110), ms(t, 400)), vec![]);
    }

    #[test]
    fn leaving_the_part_turns_the_pointer_grey_at_once() {
        let (mut h, t) = rested((20, 110), line(&[("self-driving", 0)], 0), false);
        // Onto driving, still on the word: grey now, though the highlight stays.
        assert_eq!(
            h.moved((50, 110), ms(t, 450)),
            vec![Do::StopLine, Do::Ink(false)]
        );
        // The highlight slides over after a rest: black again.
        assert_eq!(h.tick(ms(t, 750)).last(), Some(&Do::Ink(true)));
        // Off the word: grey at once, the highlight goes 0.4 s later.
        assert_eq!(
            h.moved((300, 110), ms(t, 800)),
            vec![Do::StopLine, Do::Ink(false)]
        );
        assert!(matches!(h.tick(ms(t, 1100))[..], [Do::Read { .. }]));
        assert_eq!(h.tick(ms(t, 1200)), vec![Do::Unhighlight]);
    }

    #[test]
    fn with_a_card_open_the_word_highlighted_is_black() {
        let (mut h, t) = on_habit(false);
        h.tick(ms(t, 1200));
        h.card(true);
        assert_eq!(h.moved((300, 110), ms(t, 1300)), vec![Do::Ink(false)]);
        let s = serial(&h.tick(ms(t, 1600)));
        let shown = h.read(s, line(&[("facts", 280)], 0), ms(t, 1610));
        assert_eq!(shown.last(), Some(&Do::Ink(true)));
    }

    #[test]
    fn a_drag_is_black_until_released_off_its_letters() {
        let (mut h, _) = on_lookafter();
        h.press((71, 110));
        // Dragged off the word it started on: still black.
        assert_eq!(
            h.moved((2, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(0, 100, 70, 120),
                tone: Tone::Light
            }]
        );
        // Down below the line: the selection follows across; still black.
        assert_eq!(
            h.moved((110, 300), Instant::now()),
            vec![Do::Select {
                rect: rect(70, 100, 110, 120),
                tone: Tone::Light
            }]
        );
        // Released there, off the letters it selected: the card, and grey.
        assert_eq!(
            h.release((110, 300)),
            vec![Do::Open(found("look", 70, 110)), Do::Ink(false)]
        );
    }

    /// `Please lookafter the` at 0–60, 70–160, 170–200, resting on lookafter.
    fn on_lookafter() -> (Hover, Instant) {
        rested(
            (100, 110),
            line(&[("Please", 0), ("lookafter", 70), ("the", 170)], 1),
            false,
        )
    }

    // Catches: a move of 3 taken as a drag, the selection not snapping to letter edges,
    // the line running on during a drag, or the release not looking up what was selected
    // (look, from OCR's one word lookafter).
    #[test]
    fn a_drag_selects_letters() {
        let (mut h, _) = on_lookafter();
        assert_eq!(h.press((71, 110)), vec![Do::StopLine]);
        assert_eq!(h.moved((74, 110), Instant::now()), vec![]);
        assert_eq!(
            h.moved((76, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(70, 100, 80, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(
            h.moved((108, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(70, 100, 110, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(
            h.release((108, 110)),
            vec![Do::Open(found("look", 70, 110))]
        );
    }

    // Catches: a drag held to its first word, or leftwards drags selecting the wrong span.
    #[test]
    fn a_drag_crosses_words_both_ways() {
        let (mut h, _) = on_lookafter();
        h.press((199, 110));
        assert_eq!(
            h.moved((2, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(0, 100, 200, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(
            h.release((2, 110)),
            vec![Do::Open(found("Please lookafter the", 0, 200))]
        );
    }

    // Catches: a drag growing past five words.
    #[test]
    fn a_drag_stops_at_five_words() {
        let words = [
            ("aa", 0),
            ("bb", 30),
            ("cc", 60),
            ("dd", 90),
            ("ee", 120),
            ("ff", 150),
            ("gg", 180),
        ];
        let (mut h, _) = rested((10, 110), line(&words, 0), false);
        h.press((1, 110));
        assert_eq!(
            h.moved((200, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(0, 100, 140, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(
            h.release((200, 110)),
            vec![Do::Open(found("aa bb cc dd ee", 0, 140)), Do::Ink(false)]
        );
    }

    // Catches: Esc during a drag exiting, or the release after it still looking up.
    #[test]
    fn esc_during_a_drag_goes_back_to_the_press() {
        let (mut h, t) = on_lookafter();
        h.press((71, 110));
        h.moved((108, 110), Instant::now());
        assert_eq!(
            h.key(Key::Esc, ms(t, 2000)),
            (
                true,
                vec![Do::Highlight {
                    mark: whole(70, 160),
                    line: false,
                    slide: false
                }]
            )
        );
        assert_eq!(h.release((108, 110)), vec![]);
    }

    /// `ab=cd` read as one word and cut into ab (0–20) and cd (30–50); `x=yz` likewise.
    fn cut(pieces: &[(&str, i32, bool)], at: usize) -> Reading {
        Reading::Word(Seen {
            words: pieces
                .iter()
                .map(|&(text, left, short)| Token {
                    short,
                    ..token(text, left)
                })
                .collect(),
            at,
            tone: Tone::Light,
        })
    }

    // Round 4. Catches: a drag across a symbol inside what OCR read as one word
    // (Users\developer) looked up as two words; a drag across two words OCR read apart
    // still looked up.
    #[test]
    fn a_drag_across_a_symbol_in_one_word_looks_nothing_up() {
        let (mut h, _) = rested(
            (10, 110),
            cut(&[("ab", 0, false), ("cd", 30, false)], 0),
            false,
        );
        h.press((1, 110));
        assert_eq!(
            h.moved((49, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(0, 100, 50, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(h.release((49, 110)), vec![Do::Unhighlight, Do::Ink(false)]);
        // The same two read as two words: looked up together.
        let (mut h, _) = rested((10, 110), line(&[("ab", 0), ("cd", 30)], 0), false);
        h.press((1, 110));
        h.moved((49, 110), Instant::now());
        assert_eq!(h.release((49, 110)), vec![Do::Open(found("ab cd", 0, 50))]);
    }

    // Round 4. Catches: a piece too short to be a word (the x of x=yz) highlighted or
    // opened by a press, instead of counting as nothing there.
    #[test]
    fn a_piece_too_short_is_no_word() {
        let (mut h, _) = rested(
            (35, 110),
            cut(&[("x", 0, true), ("yz", 20, false)], 1),
            false,
        );
        assert_eq!(h.press((5, 110)), vec![Do::Exit, Do::Ink(false)]);
    }

    // Round 5 (and a bug since round 2). Catches: a word read again not asked for with its
    // digits as letters after itself; the word put through the selection's rule, which
    // refuses `macOS/Windows`, `page_down` and `e.g.` (the card said the input was invalid).
    #[test]
    fn what_a_found_word_asks_for() {
        let at = |text: &str, again: bool| Found {
            text: text.into(),
            rect: rect(0, 0, 10, 10),
            tone: Tone::Light,
            again,
        };
        // 12-01: digits between letters are letters first, read again or not (the first
        // reading gave `deve10per` and the card looked up only that).
        for again in [true, false] {
            assert_eq!(queries(&at("deve10per", again)), ["developer", "deve10per"]);
        }
        assert_eq!(queries(&at("l10n", false)), ["llon", "l10n"]);
        // A digit not between letters stays (then the selection's fallback, `mp`).
        assert_eq!(queries(&at("mp3", false)), ["mp3", "mp"]);
        for kept in ["macOS/Windows", "page_down", "e.g."] {
            assert_eq!(queries(&at(kept, false))[0], kept);
            assert_eq!(crate::selection_input::selected_word(kept), None, "{kept}");
        }
        // A selection's fallbacks still follow (the clause with a word in it).
        assert_eq!(queries(&at("habit, ab", false)), ["habit, ab", "habit"]);
    }

    // Round 5. Catches: the mark of a word read again lost between its piece and the card.
    #[test]
    fn a_word_read_again_keeps_its_mark_to_the_card() {
        let reading = Reading::Word(Seen {
            words: vec![Token {
                again: true,
                ..token("deve10per", 40)
            }],
            at: 0,
            tone: Tone::Light,
        });
        let (mut h, t) = rested((50, 110), reading, false);
        assert_eq!(
            h.tick(ms(t, 1210)),
            vec![Do::Open(Found {
                again: true,
                ..found("deve10per", 40, 130)
            })]
        );
    }

    // Catches: a drag over no English letter looked up, or ending hover lookup.
    #[test]
    fn a_drag_over_no_letters_looks_nothing_up() {
        let (mut h, _) = rested((20, 110), line(&[("habit", 0), ("—", 60)], 0), false);
        h.press((49, 110));
        assert_eq!(
            h.moved((68, 110), Instant::now()),
            vec![Do::Select {
                rect: rect(50, 100, 70, 120),
                tone: Tone::Light
            }]
        );
        assert_eq!(h.release((68, 110)), vec![Do::Unhighlight, Do::Ink(false)]);
    }
}
