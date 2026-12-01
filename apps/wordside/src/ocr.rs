//! Hover lookup's reading (PRD 2.4 “悬空取词”, the 2026-11-28 final design): a small grab of
//! the screen around the pointer goes to Windows' own OCR (`Windows.Media.Ocr`), and the
//! word under the pointer is picked from what it finds. The grab lives only in memory and
//! is dropped once read; nothing of it reaches the diagnostics file.
use crate::capture::ScreenRect;
use windows::{
    core::HSTRING,
    Globalization::Language,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Security::Cryptography::CryptographicBuffer,
    Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, SRCCOPY,
    },
};

/// A word OCR found, its rectangle in screen pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub rect: ScreenRect,
    /// Read again in an enlarged strip (round 5): letters may have come out as digits.
    pub again: bool,
}

/// A grab of the screen: BGRA rows from the top, `width` × `height`, taken at `left`, `top`.
pub struct Grab {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}

/// Runs `ask` on a thread of its own in the multithreaded apartment and waits for it, so
/// Windows' OCR is asked from the same kind of thread everywhere (the reader's), never from
/// the window's. (The crash of 2026-11-30 was the apartment ending; `app::run` keeps it.)
pub fn off_window<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    std::thread::spawn(move || {
        let _ = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        ask()
    })
    .join()
    .ok()
}

/// Whether Windows can read English here: an English recognizer is installed. Asked off
/// the calling thread (a few milliseconds).
pub fn available() -> bool {
    off_window(english_installed).unwrap_or(false)
}

fn english_installed() -> bool {
    OcrEngine::AvailableRecognizerLanguages()
        .ok()
        .is_some_and(|languages| {
            (0..languages.Size().unwrap_or(0)).any(|index| {
                languages
                    .GetAt(index)
                    .and_then(|language| language.LanguageTag())
                    .is_ok_and(|tag| tag.to_string().to_ascii_lowercase().starts_with("en"))
            })
        })
}

/// An English recognizer: the first installed English language, preferring en-US.
pub fn engine() -> Option<OcrEngine> {
    let languages = OcrEngine::AvailableRecognizerLanguages().ok()?;
    let tags: Vec<String> = (0..languages.Size().ok()?)
        .filter_map(|index| languages.GetAt(index).ok()?.LanguageTag().ok())
        .map(|tag| tag.to_string())
        .filter(|tag| tag.to_ascii_lowercase().starts_with("en"))
        .collect();
    let tag = tags
        .iter()
        .find(|tag| tag.eq_ignore_ascii_case("en-US"))
        .or(tags.first())?;
    let language = Language::CreateLanguage(&HSTRING::from(tag.as_str())).ok()?;
    OcrEngine::TryCreateFromLanguage(&language).ok()
}

/// Copies the screen in `region` (left, top, right, bottom), layered windows included.
/// Windows that exclude themselves from capture (hover's ring and highlight) stay out.
pub fn grab(region: (i32, i32, i32, i32)) -> Option<Grab> {
    let (left, top, right, bottom) = region;
    let (width, height) = (right - left, bottom - top);
    if width <= 0 || height <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let memory = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let grabbed = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0)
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
                    SRCCOPY | CAPTUREBLT,
                );
                let pixels = (copied.is_ok() && !bits.is_null()).then(|| {
                    let mut pixels = std::slice::from_raw_parts(
                        bits as *const u8,
                        width as usize * height as usize * 4,
                    )
                    .to_vec();
                    // A DIB leaves the alpha byte at 0; OCR wants opaque pixels.
                    for pixel in pixels.as_chunks_mut::<4>().0 {
                        pixel[3] = 255;
                    }
                    pixels
                });
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap.into());
                pixels
            });
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        grabbed.map(|pixels| Grab {
            left,
            top,
            width,
            height,
            pixels,
        })
    }
}

/// Every word OCR finds in `grab`, with its rectangle on the screen. Blocks for the
/// recognition (1–12 ms in the 11-25 experiment), so it runs off the window's thread.
pub fn read(engine: &OcrEngine, grab: &Grab) -> windows::core::Result<Vec<Word>> {
    let buffer = CryptographicBuffer::CreateFromByteArray(&grab.pixels)?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        grab.width,
        grab.height,
    )?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    let mut words = Vec::new();
    let lines = result.Lines()?;
    for line in 0..lines.Size()? {
        let found = lines.GetAt(line)?.Words()?;
        for index in 0..found.Size()? {
            let word = found.GetAt(index)?;
            let r = word.BoundingRect()?;
            words.push(Word {
                again: false,
                text: word.Text()?.to_string(),
                rect: ScreenRect {
                    left: grab.left + r.X.floor() as i32,
                    top: grab.top + r.Y.floor() as i32,
                    right: grab.left + (r.X + r.Width).ceil() as i32,
                    bottom: grab.top + (r.Y + r.Height).ceil() as i32,
                },
            });
        }
    }
    Ok(words)
}

/// `--wordside-ocr-probe left top right bottom [language]` (development): reads that part of the screen
/// and prints each word with its rectangle and how long it took.
pub fn probe(args: &[String]) {
    let numbers: Vec<i32> = args.iter().filter_map(|arg| arg.parse().ok()).collect();
    let [left, top, right, bottom] = numbers[..] else {
        println!("usage: --wordside-ocr-probe left top right bottom [language]");
        return;
    };
    // As in `app::run`: the multithreaded apartment `available` asks in must outlast its
    // thread, or the engine below uses a gone object and the probe dies without a word.
    let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    println!("english recognizer: {}", available());
    let started = std::time::Instant::now();
    // A recognizer language other than English can be named last, to compare.
    let named = args
        .iter()
        .find(|arg| arg.parse::<i32>().is_err() && *arg != "again" && !arg.starts_with('x'))
        .and_then(|tag| Language::CreateLanguage(&HSTRING::from(tag.as_str())).ok())
        .and_then(|language| OcrEngine::TryCreateFromLanguage(&language).ok());
    let Some(engine) = named.or_else(engine) else {
        println!("no engine");
        return;
    };
    println!("engine: {} ms", started.elapsed().as_millis());
    let Some(grab) = grab((left, top, right, bottom)) else {
        println!("no grab");
        return;
    };
    let started = std::time::Instant::now();
    // `again` (or `x3`, `x2.6`): read the whole region as hover lookup reads a strip again
    // (round 5), enlarged by `zoom`, or by the number given.
    let given = args
        .iter()
        .find_map(|arg| arg.strip_prefix('x')?.parse::<f32>().ok());
    let again = (given.is_some() || args.iter().any(|arg| arg == "again")).then(|| {
        let region = ScreenRect {
            left,
            top,
            right,
            bottom,
        };
        let factor = given.unwrap_or_else(|| zoom((right - left, bottom - top), largest()));
        println!("again: factor {factor}, largest {}", largest());
        reread(&engine, &grab, region, factor)
    });
    match again.unwrap_or_else(|| read(&engine, &grab)) {
        Ok(words) => {
            println!("read: {} ms", started.elapsed().as_millis());
            for word in words {
                let r = word.rect;
                println!(
                    "{} [{}, {}, {}, {}]",
                    word.text, r.left, r.top, r.right, r.bottom
                );
            }
        }
        Err(error) => println!("error: {error}"),
    }
}

// ---- Picking the word (pure, tested) ------------------------------------------------------

/// How far a word may be from the pointer and still count, in DIPs.
const NEAR: f32 = 4.0;

/// The word under `point`: the one whose rectangle holds it, else the nearest within 4 DIPs.
/// What OCR read goes by the rule for a selection (`selection_input::selected_word`):
/// punctuation and Chinese at either end go, and what is left must be English letters,
/// digits, apostrophes and hyphens, so letters the English recognizer made of Chinese
/// (`fÜihhabitE2fi`) are no word. Words broken at a line end are not joined.
/// (Hover lookup goes through `seen`, which picks by the same rule; this is that rule alone.)
#[cfg(test)]
pub fn pick(words: &[Word], point: (i32, i32), scale: f32) -> Option<Word> {
    let word = &words[nearest(words, point, scale)?];
    word_text(&word.text).map(|text| Word {
        again: false,
        text,
        rect: word.rect,
    })
}

/// What a word OCR read is looked up as: its core (`core`) by `lookup`'s rule.
fn word_text(text: &str) -> Option<String> {
    let (start, end) = core(text)?;
    lookup(
        &text
            .chars()
            .skip(start)
            .take(end - start)
            .collect::<String>(),
    )
}

/// The word holding `point`, else the nearest within 4 DIPs.
pub(crate) fn nearest(words: &[Word], point: (i32, i32), scale: f32) -> Option<usize> {
    nearest_rect(words.iter().map(|word| word.rect), point, scale)
}

/// The rectangle holding `point`, else the nearest within 4 DIPs.
fn nearest_rect(
    rects: impl Iterator<Item = ScreenRect>,
    point: (i32, i32),
    scale: f32,
) -> Option<usize> {
    let reach = NEAR * scale;
    let distance = |rect: &ScreenRect| {
        let (x, y) = point;
        let dx = (rect.left - x).max(x - rect.right).max(0) as f32;
        let dy = (rect.top - y).max(y - rect.bottom).max(0) as f32;
        let inside = (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y);
        if inside {
            0.0
        } else {
            (dx * dx + dy * dy).sqrt().max(f32::MIN_POSITIVE)
        }
    };
    rects
        .enumerate()
        .map(|(index, rect)| (distance(&rect), index))
        .filter(|(far, _)| *far <= reach)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, index)| index)
}

/// How a highlight is drawn over the word: by how light the word's own rectangle is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Average brightness above 0.6: the ink-coloured highlight.
    Light,
    /// Below 0.4: the paper-coloured one.
    Dark,
    /// In between: both, ink with a paper rim.
    Middle,
}

/// The tone of `rect` (screen pixels) within `grab`, by the card's rule (0.4 / 0.6).
pub fn tone(grab: &Grab, rect: ScreenRect) -> Tone {
    let left = (rect.left - grab.left).clamp(0, grab.width);
    let right = (rect.right - grab.left).clamp(0, grab.width);
    let top = (rect.top - grab.top).clamp(0, grab.height);
    let bottom = (rect.bottom - grab.top).clamp(0, grab.height);
    let (mut sum, mut count) = (0.0f32, 0u32);
    for y in top..bottom {
        for x in left..right {
            let at = ((y * grab.width + x) * 4) as usize;
            let [b, g, r] = [grab.pixels[at], grab.pixels[at + 1], grab.pixels[at + 2]];
            sum += crate::backdrop::luma([r, g, b]);
            count += 1;
        }
    }
    if count == 0 {
        return Tone::Middle;
    }
    match sum / count as f32 {
        mean if mean < 0.4 => Tone::Dark,
        mean if mean > 0.6 => Tone::Light,
        _ => Tone::Middle,
    }
}

// ---- Parts, letter edges and the line (pure, tested; round 2 final design) ---------------

/// A part of a word (`self` of `self-driving`, `Down` of `PageDown`): characters
/// `start..end`. `alone` when it can be looked up by itself (two English letters or more).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub start: usize,
    pub end: usize,
    pub alone: bool,
}

/// The characters of `text` that can be looked up: what is left once punctuation and
/// Chinese go from both ends, as from a selection. `None` when nothing is left.
pub fn core(text: &str) -> Option<(usize, usize)> {
    use crate::selection_input::stray;
    // Round 4: an abbreviation keeps its last full stop.
    if let Some(span) = abbreviation(text) {
        return Some(span);
    }
    let chars: Vec<char> = text.chars().collect();
    let start = chars.iter().position(|&c| !stray(c))?;
    let end = chars.iter().rposition(|&c| !stray(c))? + 1;
    Some((start, end))
}

/// Where a word divides: `-`, `/` and `_` (which belong to no part); a lower-case letter or
/// digit before a capital; and the last of two or more capitals before a lower-case letter
/// (`XMLHttp` → XML | Http). Apostrophes and full stops don't divide, digits stay with the
/// part before them, and a word in capitals stays whole.
pub fn parts(text: &str) -> Vec<Part> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    let close = |from: usize, to: usize, parts: &mut Vec<Part>| {
        let letters = chars[from..to]
            .iter()
            .filter(|c| c.is_ascii_alphabetic())
            .count();
        parts.push(Part {
            start: from,
            end: to,
            alone: letters >= 2,
        });
    };
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, '-' | '/' | '_') {
            if let Some(from) = start.take() {
                close(from, i, &mut parts);
            }
            continue;
        }
        if let Some(from) = start {
            let before = chars[i - 1];
            let after = chars.get(i + 1).copied();
            let camel =
                c.is_ascii_uppercase() && (before.is_ascii_lowercase() || before.is_ascii_digit());
            let capitals = c.is_ascii_uppercase()
                && before.is_ascii_uppercase()
                && after.is_some_and(|a| a.is_ascii_lowercase());
            if camel || capitals {
                close(from, i, &mut parts);
                start = Some(i);
            }
        } else {
            start = Some(i);
        }
    }
    if let Some(from) = start {
        close(from, chars.len(), &mut parts);
    }
    parts
}

/// What looking `text` up sends: the selection's rule (`selection_input::selected_word`),
/// except that `/` and `_` may stay inside, as in `macOS/Windows` or `page_down`.
pub fn lookup(text: &str) -> Option<String> {
    use crate::selection_input::selected_word;
    let text = text
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{2010}', '\u{2011}'], "-");
    // Round 4: an abbreviation goes as it is, full stops and all; the selection's rule
    // would refuse it.
    if let Some((start, end)) = abbreviation(&text) {
        return Some(text.chars().skip(start).take(end - start).collect());
    }
    if !text.contains(['/', '_']) {
        return selected_word(&text);
    }
    // Checked as if `/` and `_` were hyphens, then sent with them.
    let (start, end) = core(&text)?;
    let text: String = text.chars().skip(start).take(end - start).collect();
    let probe = text.replace(['/', '_'], "-");
    (selected_word(&probe)? == probe).then_some(text)
}

/// The screen x of each edge between the characters of `text`, spread over `left..right` by
/// how wide each character tends to be: `chars + 1` edges, the first `left`, the last `right`.
pub fn estimate(left: i32, right: i32, text: &str) -> Vec<i32> {
    let weights: Vec<f32> = text.chars().map(width).collect();
    let total: f32 = weights.iter().sum();
    let span = (right - left) as f32;
    let mut edges = vec![left];
    let mut sum = 0.0;
    for weight in &weights {
        sum += weight;
        edges.push(left + (span * sum / total.max(f32::MIN_POSITIVE)).round() as i32);
    }
    if let Some(last) = edges.last_mut() {
        *last = right;
    }
    edges
}

/// How wide a character tends to be, a lower-case letter being 1 (round 2 values table).
fn width(c: char) -> f32 {
    match c {
        'i' | 'l' | 'j' | '\'' | '\u{2019}' | '.' | ',' | ':' | ';' | '|' | '!' => 0.5,
        // Round 4: the symbols of paths and code.
        '\\' | '"' | '(' | ')' | '[' | ']' | '{' | '}' => 0.5,
        'f' | 't' | 'r' | '-' | '/' => 0.65,
        'm' | 'w' => 1.4,
        '@' => 1.5,
        'M' | 'W' => 1.6,
        c if c.is_ascii_uppercase() => 1.25,
        _ => 1.0,
    }
}

/// Moves each inner edge to the emptiest column within half a character of it (half the
/// estimated width on each side), when that column holds at most a quarter of the word's
/// darkest column; otherwise the estimate stays. `ink[i]` is the column at `left + i`.
pub fn snap(ink: &[f32], left: i32, edges: &[i32]) -> Vec<i32> {
    let darkest = ink.iter().copied().fold(0.0f32, f32::max);
    let mut out = edges.to_vec();
    if darkest <= 0.0 || edges.len() < 3 {
        return out;
    }
    for k in 1..edges.len() - 1 {
        let (before, here, after) = (edges[k - 1], edges[k], edges[k + 1]);
        let low = (here - (here - before) / 2 - left).max(0);
        let high = (here + (after - here) / 2 - left).min(ink.len() as i32 - 1);
        let emptiest = (low..=high)
            .map(|column| (ink[column as usize], (column + left - here).abs(), column))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        if let Some((level, _, column)) = emptiest {
            if level <= darkest * 0.25 {
                out[k] = column + left;
            }
        }
        // Edges never cross.
        out[k] = out[k].max(out[k - 1] + 1).min(after - 1).max(out[k - 1]);
    }
    out
}

/// How much ink each column of `rect` holds in `grab`: how far its pixels are from the
/// background (the lightest pixel on a light word, the darkest on a dark one, the mean
/// between), summed down the column.
pub fn columns(grab: &Grab, rect: ScreenRect, tone: Tone) -> Vec<f32> {
    let left = (rect.left - grab.left).clamp(0, grab.width);
    let right = (rect.right - grab.left).clamp(0, grab.width);
    let top = (rect.top - grab.top).clamp(0, grab.height);
    let bottom = (rect.bottom - grab.top).clamp(0, grab.height);
    let luma = |x: i32, y: i32| {
        let at = ((y * grab.width + x) * 4) as usize;
        let [b, g, r] = [grab.pixels[at], grab.pixels[at + 1], grab.pixels[at + 2]];
        crate::backdrop::luma([r, g, b])
    };
    let all: Vec<f32> = (top..bottom)
        .flat_map(|y| (left..right).map(move |x| (x, y)))
        .map(|(x, y)| luma(x, y))
        .collect();
    if all.is_empty() {
        return vec![0.0; (rect.right - rect.left).max(0) as usize];
    }
    let background = match tone {
        Tone::Light => all.iter().copied().fold(0.0, f32::max),
        Tone::Dark => all.iter().copied().fold(1.0, f32::min),
        Tone::Middle => all.iter().sum::<f32>() / all.len() as f32,
    };
    // Columns outside the grab count as empty.
    (rect.left..rect.right)
        .map(|sx| {
            let x = sx - grab.left;
            if x < left || x >= right {
                return 0.0;
            }
            (top..bottom).map(|y| (luma(x, y) - background).abs()).sum()
        })
        .collect()
}

/// A word of the line hover lookup reads: OCR's text, its rectangle, and the screen x of
/// each edge between its characters. Round 4: a piece of what OCR read as one word, cut at
/// its symbols (`pieces`); `word` says which word OCR read it in, and `short` marks a piece
/// with fewer than two English letters, which is no word.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub text: String,
    pub rect: ScreenRect,
    pub edges: Vec<i32>,
    pub word: usize,
    pub short: bool,
    /// Read again in an enlarged strip (round 5).
    pub again: bool,
}

// ---- Reading again (round 5 final design) -------------------------------------------------

/// The strip read again when nothing was read at the pointer: 500 × 50 DIPs around it,
/// enlarged 3 times.
const STRIP: (f32, f32) = (500.0, 50.0);
const ZOOM: f32 = 3.0;

/// Where to read again around `at` (screen pixels, on a screen of `scale`): the strip
/// centred on it, moved inside `grabbed` (what the rest grabbed), and no bigger than it.
pub fn strip(at: (i32, i32), scale: f32, grabbed: ScreenRect) -> ScreenRect {
    let span = |centre: i32, size: f32, low: i32, high: i32| {
        let size = ((size * scale).round() as i32).min(high - low);
        let start = (centre - size / 2).clamp(low, high - size);
        (start, start + size)
    };
    let (left, right) = span(at.0, STRIP.0, grabbed.left, grabbed.right);
    let (top, bottom) = span(at.1, STRIP.1, grabbed.top, grabbed.bottom);
    ScreenRect {
        left,
        top,
        right,
        bottom,
    }
}

/// How many times to enlarge a strip of `size` pixels: 3, or less so that its longer side
/// is at most `max` (OCR's largest picture).
pub fn zoom(size: (i32, i32), max: u32) -> f32 {
    let longer = size.0.max(size.1).max(1) as f32;
    ZOOM.min(max as f32 / longer)
}

/// A rectangle OCR found in the strip enlarged `factor` times, back on the screen.
pub fn placed(rect: ScreenRect, strip: ScreenRect, factor: f32) -> ScreenRect {
    let at = |v: i32| v as f32 / factor;
    ScreenRect {
        left: strip.left + at(rect.left).floor() as i32,
        top: strip.top + at(rect.top).floor() as i32,
        right: strip.left + at(rect.right).ceil() as i32,
        bottom: strip.top + at(rect.bottom).ceil() as i32,
    }
}

/// The first reading with what was read again: words whose centre lies in the strip give
/// way to those read again (marked `again`); the rest stay.
pub fn merge(first: Vec<Word>, again: Vec<Word>, strip: ScreenRect) -> Vec<Word> {
    let inside = |r: &ScreenRect| {
        let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        (strip.left..strip.right).contains(&x) && (strip.top..strip.bottom).contains(&y)
    };
    first
        .into_iter()
        .filter(|word| !inside(&word.rect))
        .chain(again.into_iter().map(|word| Word {
            again: true,
            ..word
        }))
        .collect()
}

/// A word with `1` or `0` between two letters (one or several in a row) as `l` and `o`:
/// `deve10per` → `developer`. `None` when there are none. Round 5 used it for a word read
/// again; since 12-01 for every word hover lookup reads.
pub fn fix_digits(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = chars.clone();
    let mut changed = false;
    let mut i = 0;
    while i < chars.len() {
        if !matches!(chars[i], '0' | '1') {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && matches!(chars[i], '0' | '1') {
            i += 1;
        }
        let letter = |at: Option<usize>| {
            at.and_then(|at| chars.get(at))
                .is_some_and(char::is_ascii_alphabetic)
        };
        if letter(start.checked_sub(1)) && letter(Some(i)) {
            for k in start..i {
                out[k] = if chars[k] == '1' { 'l' } else { 'o' };
            }
            changed = true;
        }
    }
    changed.then(|| out.into_iter().collect())
}

/// Reads `strip` of `grab` again, enlarged `factor` times (bilinear), and gives what it
/// finds on the screen, marked `again`. The enlarged picture stays in memory and goes with
/// this call; nothing new is grabbed.
pub fn reread(
    engine: &OcrEngine,
    grab: &Grab,
    strip: ScreenRect,
    factor: f32,
) -> windows::core::Result<Vec<Word>> {
    let (x0, y0) = (strip.left - grab.left, strip.top - grab.top);
    let (w, h) = (strip.right - strip.left, strip.bottom - strip.top);
    if x0 < 0 || y0 < 0 || w <= 0 || h <= 0 || x0 + w > grab.width || y0 + h > grab.height {
        return Ok(Vec::new());
    }
    let (zw, zh) = (
        ((w as f32 * factor).round() as i32).max(1),
        ((h as f32 * factor).round() as i32).max(1),
    );
    let at = |x: i32, y: i32, c: i32| {
        grab.pixels[(((y0 + y) * grab.width + x0 + x) * 4 + c) as usize] as f32
    };
    let mut pixels = vec![0u8; (zw * zh * 4) as usize];
    for y in 0..zh {
        let fy = ((y as f32 + 0.5) / factor - 0.5).clamp(0.0, (h - 1) as f32);
        let (ya, ty) = (fy.floor() as i32, fy.fract());
        let yb = (ya + 1).min(h - 1);
        for x in 0..zw {
            let fx = ((x as f32 + 0.5) / factor - 0.5).clamp(0.0, (w - 1) as f32);
            let (xa, tx) = (fx.floor() as i32, fx.fract());
            let xb = (xa + 1).min(w - 1);
            for c in 0..4 {
                let v = at(xa, ya, c) * (1.0 - tx) * (1.0 - ty)
                    + at(xb, ya, c) * tx * (1.0 - ty)
                    + at(xa, yb, c) * (1.0 - tx) * ty
                    + at(xb, yb, c) * tx * ty;
                pixels[((y * zw + x) * 4 + c) as usize] = v.round() as u8;
            }
        }
    }
    let enlarged = Grab {
        left: 0,
        top: 0,
        width: zw,
        height: zh,
        pixels,
    };
    Ok(read(engine, &enlarged)?
        .into_iter()
        .map(|word| Word {
            rect: placed(word.rect, strip, factor),
            again: true,
            ..word
        })
        .collect())
}

/// OCR's largest picture side (`OcrEngine.MaxImageDimension`).
pub fn largest() -> u32 {
    OcrEngine::MaxImageDimension().unwrap_or(2600)
}

// ---- Pieces: paths and code (pure, tested; round 4 final design) -----------------------

/// A piece of what OCR read as one word: characters `start..end`, between its symbols.
/// `short` when the word was cut and this piece has fewer than two English letters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub start: usize,
    pub end: usize,
    pub short: bool,
}

/// What OCR read as one word, cut at its symbols as at spaces (round 4, 2026-11-30): a
/// symbol is anything but a letter of any script, a digit, `-`, `/`, `_` and an apostrophe
/// between two letters, so `"C:\Users\developer` gives C, Users and developer. An
/// abbreviation (`e.g.`) stays whole. When the word was cut, a piece with fewer than two
/// English letters (`C`, `v0`) is no word; a word not cut keeps round 2's rules (a lone
/// `a` or `I` in a sentence is a word).
///
/// This is hover lookup's own rule. A selection still never yields a word from inside a
/// path, log or command (`selection_input::selected_word`); the maintainer agreed to the
/// exception for hover lookup on 2026-11-30.
pub fn pieces(text: &str) -> Vec<Piece> {
    if let Some((start, end)) = abbreviation(text) {
        return vec![Piece {
            start,
            end,
            short: false,
        }];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut runs = Vec::new();
    let mut start = None;
    for i in 0..chars.len() {
        if symbol(&chars, i) {
            if let Some(from) = start.take() {
                runs.push((from, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(from) = start {
        runs.push((from, chars.len()));
    }
    let cut = runs.len() > 1;
    runs.into_iter()
        .map(|(start, end)| Piece {
            start,
            end,
            short: cut
                && chars[start..end]
                    .iter()
                    .filter(|c| c.is_ascii_alphabetic())
                    .count()
                    < 2,
        })
        .collect()
}

/// Whether character `i` is a symbol (see `pieces`).
fn symbol(chars: &[char], i: usize) -> bool {
    let c = chars[i];
    if c.is_alphanumeric() || matches!(c, '-' | '/' | '_') {
        return false;
    }
    let letter = |at: Option<usize>| {
        at.and_then(|at| chars.get(at))
            .is_some_and(|c| c.is_alphabetic())
    };
    !(matches!(c, '\'' | '\u{2019}') && letter(i.checked_sub(1)) && letter(Some(i + 1)))
}

/// An abbreviation: with symbols gone from its start, and all but full stops from its end,
/// two or more single English letters joined by full stops (`e.g.`, `U.S.`, `a.m.`, `e.g`).
/// Its characters.
fn abbreviation(text: &str) -> Option<(usize, usize)> {
    use crate::selection_input::stray;
    let chars: Vec<char> = text.chars().collect();
    let start = chars.iter().position(|&c| !stray(c))?;
    let end = chars.iter().rposition(|&c| !stray(c) || c == '.')? + 1;
    let body = chars.get(start..end)?;
    let mut letters = 0;
    let mut i = 0;
    loop {
        if !body.get(i).is_some_and(char::is_ascii_alphabetic) {
            return None;
        }
        letters += 1;
        i += 1;
        match body.get(i) {
            None => break,
            Some('.') if i + 1 == body.len() => break,
            Some('.') => i += 1,
            Some(_) => return None,
        }
    }
    (letters >= 2).then_some((start, end))
}

/// Of two estimates of a word's letter edges, the one whose inner edges fall on less ink
/// (round 4: a monospaced word is spread evenly, which the width table gets ever more
/// wrong along a long path); a tie keeps the width table. `ink[i]` is column `left + i`.
pub fn better(ink: &[f32], left: i32, table: &[i32], even: &[i32]) -> Vec<i32> {
    let on = |edges: &[i32]| -> f32 {
        edges
            .get(1..edges.len().saturating_sub(1))
            .unwrap_or(&[])
            .iter()
            .map(|&x| {
                usize::try_from(x - left)
                    .ok()
                    .and_then(|at| ink.get(at))
                    .copied()
                    .unwrap_or(0.0)
            })
            .sum()
    };
    if on(even) < on(table) {
        even.to_vec()
    } else {
        table.to_vec()
    }
}

/// What one reading found: the words of the line under the pointer, left to right, which
/// of them the pointer is on, and how light that word's background is.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub words: Vec<Token>,
    pub at: usize,
    pub tone: Tone,
}

/// The line of the word under `point`: the words whose middle lies within that word's
/// height, with their letter edges (estimated, then snapped to `grab`), each cut into its
/// pieces (round 4). The piece holding `point`, else the nearest within 4 DIPs, must be a
/// word by `pick`'s rule.
pub fn seen(words: &[Word], grab: Option<&Grab>, point: (i32, i32), scale: f32) -> Option<Seen> {
    let index = nearest(words, point, scale)?;
    let pointed = words[index].rect;
    let tone = grab.map_or(Tone::Middle, |grab| tone(grab, pointed));
    let mut line: Vec<usize> = (0..words.len())
        .filter(|&i| {
            let r = words[i].rect;
            (pointed.top..pointed.bottom).contains(&((r.top + r.bottom) / 2))
        })
        .collect();
    line.sort_by_key(|&i| words[i].rect.left);
    let mut tokens = Vec::new();
    for i in line {
        let word = &words[i];
        let r = word.rect;
        let table = estimate(r.left, r.right, &word.text);
        let edges = match grab {
            Some(grab) => {
                let ink = columns(grab, r, tone);
                let n = word.text.chars().count().max(1) as f32;
                let even: Vec<i32> = (0..table.len())
                    .map(|k| r.left + ((r.right - r.left) as f32 * k as f32 / n).round() as i32)
                    .collect();
                snap(&ink, r.left, &better(&ink, r.left, &table, &even))
            }
            None => table,
        };
        let cut = pieces(&word.text);
        if cut.len() < 2 {
            tokens.push(Token {
                text: word.text.clone(),
                rect: r,
                edges,
                word: i,
                short: false,
                again: word.again,
            });
            continue;
        }
        for piece in cut {
            tokens.push(Token {
                text: word
                    .text
                    .chars()
                    .skip(piece.start)
                    .take(piece.end - piece.start)
                    .collect(),
                rect: ScreenRect {
                    left: edges[piece.start],
                    top: r.top,
                    right: edges[piece.end],
                    bottom: r.bottom,
                },
                edges: edges[piece.start..=piece.end].to_vec(),
                word: i,
                short: piece.short,
                again: word.again,
            });
        }
    }
    let at = nearest_rect(tokens.iter().map(|token| token.rect), point, scale)?;
    if tokens[at].short {
        return None;
    }
    word_text(&tokens[at].text)?;
    Some(Seen {
        words: tokens,
        at,
        tone,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, left: i32, top: i32, right: i32, bottom: i32) -> Word {
        Word {
            again: false,
            text: text.into(),
            rect: ScreenRect {
                left,
                top,
                right,
                bottom,
            },
        }
    }
    fn line() -> Vec<Word> {
        // The probe's own reading of “The habit is less about” at 200 %.
        vec![
            w("The", 449, 379, 538, 420),
            w("habit,", 552, 379, 674, 421),
            w("“is”", 688, 380, 724, 420),
            w("42", 739, 379, 824, 420),
            w("about", 841, 379, 974, 421),
        ]
    }

    // Catches: the wrong word taken when the pointer is inside one.
    #[test]
    fn the_word_holding_the_pointer() {
        let found = pick(&line(), (600, 400), 1.0).unwrap();
        assert_eq!(found.text, "habit");
        assert_eq!(found.rect, line()[1].rect);
        // Edges count: the left and top edges, and the last pixel inside.
        assert_eq!(pick(&line(), (552, 379), 1.0).unwrap().text, "habit");
        assert_eq!(pick(&line(), (673, 420), 1.0).unwrap().text, "habit");
    }

    // Catches: a miss in the gap between words, or a reach wider than 4 DIPs (8 at 200 %).
    #[test]
    fn the_nearest_within_4() {
        // 678 is 4 right of habit (674) and 10 left of is (688).
        assert_eq!(pick(&line(), (678, 400), 1.0).unwrap().text, "habit");
        // 679 is 5 from habit, 9 from is: too far at 100 %.
        assert_eq!(pick(&line(), (679, 400), 1.0), None);
        // At 200 % the reach is 8: 682 is 8 from habit, 6 from is, so is.
        assert_eq!(pick(&line(), (682, 400), 2.0).unwrap().text, "is");
        // Above the line: 4 over the top of about.
        assert_eq!(pick(&line(), (900, 375), 1.0).unwrap().text, "about");
        assert_eq!(pick(&line(), (900, 374), 1.0), None);
    }

    // Catches: punctuation kept (habit, → “habit,”) or a number taken as a word.
    #[test]
    fn punctuation_goes_and_numbers_are_no_word() {
        assert_eq!(pick(&line(), (700, 400), 1.0).unwrap().text, "is");
        assert_eq!(pick(&line(), (780, 400), 1.0), None);
        let odd = vec![w("—", 0, 0, 10, 10), w("don't.", 20, 0, 60, 10)];
        assert_eq!(pick(&odd, (5, 5), 1.0), None);
        // An apostrophe inside stays.
        assert_eq!(pick(&odd, (30, 5), 1.0).unwrap().text, "don't");
    }

    // Catches: Chinese read by the English recognizer as letters glued to an English word
    // (the probe's own reading of “他说habit是习惯” in 9 pt YaHei, 2026-11-28) taken as a
    // word, so the card looked up garbage and the highlight covered Chinese; and a path.
    // OCR words go by the same rule as a selection (`selection_input::selected_word`).
    #[test]
    fn a_word_with_letters_no_english_word_has_is_no_word() {
        let words = vec![
            w("fÜihhabitE2fi,", 0, 0, 190, 28),
            w("macOS/Windows", 200, 0, 400, 28),
            w("café", 410, 0, 470, 28),
        ];
        assert_eq!(pick(&words, (100, 10), 1.0), None);
        // Round 2: `/` stays inside a word OCR read (its parts are looked up apart).
        assert_eq!(pick(&words, (300, 10), 1.0).unwrap().text, "macOS/Windows");
        assert_eq!(pick(&words, (440, 10), 1.0), None);
        // Chinese at a word's ends goes, as from a selection; the word stays.
        let glued = vec![w("习惯habit。", 0, 0, 120, 28)];
        assert_eq!(pick(&glued, (60, 10), 1.0).unwrap().text, "habit");
        // Curly apostrophes and hyphens become the plain ones a lookup takes.
        let curly = vec![
            w("don\u{2019}t", 0, 0, 60, 28),
            w("well\u{2010}being", 70, 0, 170, 28),
        ];
        assert_eq!(pick(&curly, (30, 10), 1.0).unwrap().text, "don't");
        assert_eq!(pick(&curly, (120, 10), 1.0).unwrap().text, "well-being");
    }

    // Catches: a hyphenated line break joined into one word.
    #[test]
    fn a_word_broken_at_the_line_end_stays_broken() {
        let words = vec![w("collec-", 0, 0, 60, 20), w("ting", 0, 30, 40, 50)];
        assert_eq!(pick(&words, (10, 10), 1.0).unwrap().text, "collec");
        assert_eq!(pick(&words, (10, 40), 1.0).unwrap().text, "ting");
    }

    fn grab(colour: [u8; 3]) -> Grab {
        let [r, g, b] = colour;
        Grab {
            left: 100,
            top: 100,
            width: 20,
            height: 10,
            pixels: [b, g, r, 255].repeat(200),
        }
    }

    // Catches: the tone read off the wrong place, or the 0.4 / 0.6 bounds the wrong way.
    #[test]
    fn the_tone_of_the_word() {
        let rect = ScreenRect {
            left: 105,
            top: 102,
            right: 110,
            bottom: 108,
        };
        assert_eq!(tone(&grab([255, 255, 255]), rect), Tone::Light);
        assert_eq!(tone(&grab([20, 20, 20]), rect), Tone::Dark);
        assert_eq!(tone(&grab([128, 128, 128]), rect), Tone::Middle);
        // 0.62 light, 0.38 dark (luma of grey = its level / 255).
        assert_eq!(tone(&grab([158, 158, 158]), rect), Tone::Light);
        assert_eq!(tone(&grab([97, 97, 97]), rect), Tone::Dark);
        // Half white, half black inside a rect six wide: the average, 0.5.
        let mut half = grab([0, 0, 0]);
        for y in 0..10 {
            for x in 0..8 {
                let at = (y * 20 + x) * 4;
                half.pixels[at..at + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        let six = ScreenRect {
            left: 105,
            top: 102,
            right: 111,
            bottom: 108,
        };
        assert_eq!(tone(&half, six), Tone::Middle);
        // The same grab under a rect only over the white part: light.
        assert_eq!(
            tone(
                &half,
                ScreenRect {
                    left: 100,
                    top: 100,
                    right: 108,
                    bottom: 110
                }
            ),
            Tone::Light
        );
        // A rect partly outside the grab only counts what is inside.
        let edge = ScreenRect {
            left: 90,
            top: 90,
            right: 105,
            bottom: 105,
        };
        assert_eq!(tone(&grab([255, 255, 255]), edge), Tone::Light);
    }

    fn p(start: usize, end: usize, alone: bool) -> Part {
        Part { start, end, alone }
    }

    // Catches: a word divided in the wrong place, a separator counted into a part, or a
    // one-letter part offered alone. Every row of the final design's “在哪分段” table.
    #[test]
    fn where_words_divide() {
        let t = |text: &str| parts(text);
        assert_eq!(t("self-driving"), vec![p(0, 4, true), p(5, 12, true)]);
        assert_eq!(
            t("state-of-the-art"),
            vec![
                p(0, 5, true),
                p(6, 8, true),
                p(9, 12, true),
                p(13, 16, true)
            ]
        );
        assert_eq!(
            t("macOS/Windows"),
            vec![p(0, 3, true), p(3, 5, true), p(6, 13, true)]
        );
        assert_eq!(t("PageDown"), vec![p(0, 4, true), p(4, 8, true)]);
        assert_eq!(
            t("getUserName"),
            vec![p(0, 3, true), p(3, 7, true), p(7, 11, true)]
        );
        assert_eq!(
            t("XMLHttpRequest"),
            vec![p(0, 3, true), p(3, 7, true), p(7, 14, true)]
        );
        assert_eq!(t("page_down"), vec![p(0, 4, true), p(5, 9, true)]);
        assert_eq!(t("MAX_SIZE"), vec![p(0, 3, true), p(4, 8, true)]);
        assert_eq!(t("base64Encode"), vec![p(0, 6, true), p(6, 12, true)]);
        assert_eq!(t("T-shirt"), vec![p(0, 1, false), p(2, 7, true)]);
        assert_eq!(t("e-mail"), vec![p(0, 1, false), p(2, 6, true)]);
        assert_eq!(t("iPhone"), vec![p(0, 1, false), p(1, 6, true)]);
        assert_eq!(t("COVID-19"), vec![p(0, 5, true), p(6, 8, false)]);
        for whole in ["NASA", "habit", "don't", "lookafter", "U.S"] {
            let n = whole.chars().count();
            assert_eq!(t(whole), vec![p(0, n, true)], "{whole}");
        }
    }

    // Catches: punctuation or Chinese kept at a word's ends, or a word with nothing left.
    #[test]
    fn the_core_of_a_word() {
        assert_eq!(core("(habit),"), Some((1, 6)));
        assert_eq!(core("习惯habit。"), Some((2, 7)));
        assert_eq!(core("self-driving"), Some((0, 12)));
        assert_eq!(core("—"), None);
        assert_eq!(core(""), None);
    }

    // Catches: `/` or `_` refusing a whole word (the round 1 rule), the selection's rule
    // not applied (garbage, numbers), or curly marks sent as they are.
    #[test]
    fn what_is_looked_up() {
        assert_eq!(lookup("macOS/Windows").as_deref(), Some("macOS/Windows"));
        assert_eq!(lookup("page_down").as_deref(), Some("page_down"));
        assert_eq!(lookup("state-of-the").as_deref(), Some("state-of-the"));
        assert_eq!(lookup("look after").as_deref(), Some("look after"));
        assert_eq!(lookup("(habit)").as_deref(), Some("habit"));
        assert_eq!(lookup("don\u{2019}t").as_deref(), Some("don't"));
        assert_eq!(lookup("(a/b)").as_deref(), Some("a/b"));
        assert_eq!(lookup("fÜihhabitE2fi"), None);
        assert_eq!(lookup("42"), None);
        assert_eq!(lookup("/"), None);
    }

    // Catches: edges spread evenly instead of by width, or off the word's ends. Expected
    // values worked by hand from the weights (m 1.4, i 0.5, M 1.6, l 0.5, A 1.25, - 0.65).
    #[test]
    fn letter_edges_by_width() {
        assert_eq!(estimate(0, 100, "ab"), vec![0, 50, 100]);
        // 1.4 + 0.5 = 1.9 over 190: the edge at 140.
        assert_eq!(estimate(0, 190, "mi"), vec![0, 140, 190]);
        // 1.6 + 0.5 = 2.1 over 210 from 100: 100 per unit.
        assert_eq!(estimate(100, 310, "Ml"), vec![100, 260, 310]);
        // 1.25 + 0.65 + 1 = 2.9 over 290.
        assert_eq!(estimate(0, 290, "A-b"), vec![0, 125, 190, 290]);
        assert_eq!(estimate(0, 30, "x"), vec![0, 30]);
    }

    // Catches: an edge not moved onto a gap, moved onto a column that still has ink, or
    // moved further than half a letter.
    #[test]
    fn edges_snap_to_the_gap() {
        let even = |level: f32| vec![level; 100];
        // A gap at 60, within 25 of the estimate at 50: taken.
        let mut ink = even(10.0);
        ink[60] = 1.0;
        assert_eq!(snap(&ink, 0, &[0, 50, 100]), vec![0, 60, 100]);
        // The same with the word at 400 on the screen.
        assert_eq!(snap(&ink, 400, &[400, 450, 500]), vec![400, 460, 500]);
        // No column under a quarter of the darkest: the estimate stays.
        let mut faint = even(10.0);
        faint[55] = 3.0;
        assert_eq!(snap(&faint, 0, &[0, 50, 100]), vec![0, 50, 100]);
        // A gap 30 away is beyond half a letter (25): not taken.
        let mut far = even(10.0);
        far[80] = 0.0;
        assert_eq!(snap(&far, 0, &[0, 50, 100]), vec![0, 50, 100]);
        // Two empty columns: the one nearer the estimate.
        let mut two = even(10.0);
        two[40] = 0.0;
        two[58] = 0.0;
        assert_eq!(snap(&two, 0, &[0, 50, 100]), vec![0, 58, 100]);
    }

    // Catches: ink measured from the wrong background, so dark text on light and light
    // text on dark don't both show their gaps.
    #[test]
    fn ink_by_column() {
        // Columns 0 and 2 white, column 1 black, three rows; on a light word.
        let mut light = Grab {
            left: 10,
            top: 10,
            width: 3,
            height: 3,
            pixels: [255, 255, 255, 255].repeat(9),
        };
        for y in 0..3 {
            let at = (y * 3 + 1) * 4;
            light.pixels[at..at + 3].copy_from_slice(&[0, 0, 0]);
        }
        let rect = ScreenRect {
            left: 10,
            top: 10,
            right: 13,
            bottom: 13,
        };
        assert_eq!(columns(&light, rect, Tone::Light), vec![0.0, 3.0, 0.0]);
        // The same pixels read as a dark word: the black column is the background.
        assert_eq!(columns(&light, rect, Tone::Dark), vec![3.0, 0.0, 3.0]);
    }

    // Catches: words of another line taken into the line, the line out of order, or the
    // pointed word's place in it lost.
    #[test]
    fn the_line_under_the_pointer() {
        let words = vec![
            w("the", 270, 2, 320, 20),
            w("Please", 0, 0, 100, 20),
            w("twins", 0, 40, 80, 60),
            w("lookafter", 110, 0, 260, 22),
        ];
        let found = seen(&words, None, (150, 10), 1.0).unwrap();
        let texts: Vec<&str> = found.words.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["Please", "lookafter", "the"]);
        assert_eq!(found.at, 1);
        let look = &found.words[1];
        assert_eq!(look.edges.len(), 10);
        assert_eq!((look.edges[0], look.edges[9]), (110, 260));
        assert!(seen(&words, None, (500, 10), 1.0).is_none());
    }

    fn q(start: usize, end: usize, short: bool) -> Piece {
        Piece { start, end, short }
    }

    // Round 4. Catches: a path or code read as one word not cut at its symbols, a symbol
    // counted into a piece, a piece with fewer than two English letters offered, an
    // abbreviation cut up, or a round 2 word cut differently. Every row of the final
    // design's “在哪切” table; indexes counted by hand.
    #[test]
    fn where_paths_and_code_are_cut() {
        assert_eq!(
            pieces(r#""C:\Users\developer\Projects\apps\WordSide\.cache\target-"#),
            vec![
                q(1, 2, true),
                q(4, 9, false),
                q(10, 19, false),
                q(20, 28, false),
                q(29, 33, false),
                q(34, 42, false),
                q(44, 49, false),
                q(50, 57, false),
            ]
        );
        assert_eq!(
            pieces(r#"$env:WORDSIDE_HOVER_TIMING="1""#),
            vec![q(1, 4, false), q(5, 26, false), q(28, 29, true)]
        );
        assert_eq!(
            pieces("wordside.exe"),
            vec![q(0, 8, false), q(9, 12, false)]
        );
        assert_eq!(pieces("hover.rs"), vec![q(0, 5, false), q(6, 8, false)]);
        assert_eq!(
            pieces("v0.4.0"),
            vec![q(0, 2, true), q(3, 4, true), q(5, 6, true)]
        );
        assert_eq!(pieces("3.14"), vec![q(0, 1, true), q(2, 4, true)]);
        // `/` divides parts, not pieces: com/docs stays one piece.
        assert_eq!(
            pieces("https://example.com/docs"),
            vec![q(0, 5, false), q(6, 15, false), q(16, 24, false)]
        );
        assert_eq!(pieces("foo(bar)"), vec![q(0, 3, false), q(4, 7, false)]);
        assert_eq!(pieces("a=b"), vec![q(0, 1, true), q(2, 3, true)]);
        // Abbreviations stay whole, their last full stop with them.
        for abbreviation in ["e.g.", "i.e.", "U.S.", "a.m."] {
            assert_eq!(pieces(abbreviation), vec![q(0, 4, false)], "{abbreviation}");
        }
        assert_eq!(pieces("(e.g.,"), vec![q(1, 5, false)]);
        // Not cut: one piece, and a lone letter in a sentence is still a word.
        assert_eq!(pieces(r#""quoted""#), vec![q(1, 7, false)]);
        assert_eq!(pieces("facts."), vec![q(0, 5, false)]);
        assert_eq!(pieces("I,"), vec![q(0, 1, false)]);
        for whole in [
            "don't",
            "it\u{2019}s",
            "self-driving",
            "macOS/Windows",
            "PageDown",
            "page_down",
            "T-shirt",
            "iPhone",
            "COVID-19",
            "NASA",
            "fÜihhabitE2fi",
            "café",
        ] {
            let n = whole.chars().count();
            assert_eq!(pieces(whole), vec![q(0, n, false)], "{whole}");
        }
        assert_eq!(pieces("—"), vec![]);
    }

    // Round 4. Catches: an abbreviation's last full stop dropped, or it refused by the
    // selection's rule; a path still refused whole.
    #[test]
    fn abbreviations_are_looked_up_as_they_are() {
        assert_eq!(core("(e.g.,"), Some((1, 5)));
        assert_eq!(lookup("e.g.").as_deref(), Some("e.g."));
        assert_eq!(lookup("U.S.").as_deref(), Some("U.S."));
        assert_eq!(lookup("a.m.").as_deref(), Some("a.m."));
        assert_eq!(lookup("developer").as_deref(), Some("developer"));
        assert_eq!(lookup(r"C:\Users"), None);
        // Round 2's cores are as they were.
        assert_eq!(core("(habit),"), Some((1, 6)));
        assert_eq!(core("facts."), Some((0, 5)));
    }

    // Round 4. Catches: the piece under the pointer not found in a word OCR read whole
    // (`ab=cd` at 0–50, five characters of 10), a point on the symbol taken beyond 4, or
    // a piece too short offered. Pieces keep the word they came from.
    #[test]
    fn the_piece_under_the_pointer() {
        let words = vec![w("ab=cd", 0, 0, 50, 20)];
        let found = seen(&words, None, (35, 10), 1.0).unwrap();
        let texts: Vec<&str> = found.words.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["ab", "cd"]);
        assert_eq!(found.at, 1);
        let cd = &found.words[1];
        assert_eq!(cd.edges, vec![30, 40, 50]);
        assert_eq!(
            cd.rect,
            ScreenRect {
                left: 30,
                top: 0,
                right: 50,
                bottom: 20
            }
        );
        assert_eq!((found.words[0].word, cd.word), (0, 0));
        // On the `=` (20–30): 27 is 3 from cd, 7 from ab.
        assert_eq!(seen(&words, None, (27, 10), 1.0).unwrap().at, 1);
        // 25 is 5 from both: nothing within 4.
        assert!(seen(&words, None, (25, 10), 1.0).is_none());
        // `x=yz` (40 wide): x is too short, yz is a word.
        let words = vec![w("x=yz", 0, 0, 40, 20)];
        assert!(seen(&words, None, (5, 10), 1.0).is_none());
        let found = seen(&words, None, (35, 10), 1.0).unwrap();
        assert_eq!(found.words[found.at].text, "yz");
        assert!(found.words[0].short);
        // An abbreviation is one piece.
        let words = vec![w("e.g.", 0, 0, 30, 20)];
        let found = seen(&words, None, (10, 10), 1.0).unwrap();
        assert_eq!(found.words[found.at].text, "e.g.");
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }

    // Round 5. Catches: the strip not centred on the pointer, not moved inside what was
    // grabbed at an edge, or bigger than it. The grab is 1280 × 320 around (600, 400), as
    // at 200 %.
    #[test]
    fn the_strip_read_again() {
        let grabbed = rect(-40, 240, 1240, 560);
        // 500 × 50 DIPs at 200 %: 1000 × 100.
        assert_eq!(strip((600, 400), 2.0, grabbed), rect(100, 350, 1100, 450));
        assert_eq!(strip((600, 400), 1.0, grabbed), rect(350, 375, 850, 425));
        // Near the top left: moved right and down, inside.
        assert_eq!(strip((0, 250), 2.0, grabbed), rect(-40, 240, 960, 340));
        // Near the bottom right: moved left and up.
        assert_eq!(strip((1230, 555), 2.0, grabbed), rect(240, 460, 1240, 560));
        // A grab smaller than the strip: the grab.
        assert_eq!(
            strip((150, 20), 1.0, rect(0, 0, 300, 40)),
            rect(0, 0, 300, 40)
        );
    }

    // Round 5. Catches: an enlargement past OCR's largest picture (it then reads nothing),
    // or less than 3 when it fits.
    #[test]
    fn how_far_to_enlarge() {
        assert_eq!(zoom((500, 50), 2600), 3.0);
        assert_eq!(zoom((1000, 100), 4000), 3.0);
        // 3000 would pass 2600: 2.6.
        assert_eq!(zoom((1000, 100), 2600), 2.6);
    }

    // Round 5. Catches: words read again left in the enlarged picture's pixels, or put
    // back off by the strip's corner.
    #[test]
    fn words_read_again_go_back_on_the_screen() {
        let strip = rect(100, 350, 1100, 450);
        assert_eq!(
            placed(rect(30, 60, 330, 120), strip, 3.0),
            rect(110, 370, 210, 390)
        );
        assert_eq!(
            placed(rect(13, 26, 260, 52), strip, 2.6),
            rect(105, 360, 200, 370)
        );
    }

    // Round 5. Catches: words outside the strip dropped, words inside it kept beside what
    // was read again, or what was read again not marked.
    #[test]
    fn what_was_read_again_takes_the_strip() {
        let strip = rect(100, 350, 1100, 450);
        // The: centre (30, 370), outside. ects: centre (250, 370), inside.
        let first = vec![w("The", 0, 360, 60, 380), w("ects", 200, 360, 300, 380)];
        let mut again = w("deve10per", 400, 360, 560, 380);
        again.again = true;
        let merged = merge(first, vec![again], strip);
        let texts: Vec<(&str, bool)> = merged.iter().map(|w| (w.text.as_str(), w.again)).collect();
        assert_eq!(texts, [("The", false), ("deve10per", true)]);
    }

    // Round 5. Catches: a 1 or 0 not between two letters changed (k8s, i18n, 123), one
    // between letters left (deve10per), or a word with nothing to change given back.
    #[test]
    fn digits_read_for_letters() {
        assert_eq!(fix_digits("deve10per").as_deref(), Some("developer"));
        assert_eq!(fix_digits("x1y0z").as_deref(), Some("xlyoz"));
        // Why only words read again: l10n would change too.
        assert_eq!(fix_digits("l10n").as_deref(), Some("llon"));
        for none in ["k8s", "i18n", "abc", "123", "mp3", "COVID-19", "1st"] {
            assert_eq!(fix_digits(none), None, "{none}");
        }
    }

    // Round 5. Catches: the mark of a word read again lost on the way to its piece.
    #[test]
    fn pieces_keep_the_mark() {
        let mut word = w("ab=cd", 0, 0, 50, 20);
        word.again = true;
        let found = seen(&[word], None, (35, 10), 1.0).unwrap();
        assert!(found.words.iter().all(|t| t.again));
        let found = seen(&[w("habit", 0, 0, 50, 20)], None, (10, 10), 1.0).unwrap();
        assert!(!found.words[0].again);
    }

    // Round 4. Catches: a monospaced word's edges taken by the width table when spreading
    // them evenly falls on its gaps, or the other way round; a tie leaving the table.
    #[test]
    fn monospaced_words_take_the_emptier_estimate() {
        let table = [0, 30, 100];
        let even = [0, 50, 100];
        let mut ink = vec![10.0; 100];
        ink[50] = 0.0;
        assert_eq!(better(&ink, 0, &table, &even), even.to_vec());
        let mut ink = vec![10.0; 100];
        ink[30] = 0.0;
        assert_eq!(better(&ink, 0, &table, &even), table.to_vec());
        // On the screen at 400.
        let mut ink = vec![10.0; 100];
        ink[50] = 0.0;
        let (table, even) = ([400, 430, 500], [400, 450, 500]);
        assert_eq!(better(&ink, 400, &table, &even), even.to_vec());
        assert_eq!(
            better(&[10.0; 100], 400, &table, &even),
            table.to_vec(),
            "a tie keeps the table"
        );
    }
}
