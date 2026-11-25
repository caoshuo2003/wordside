//! What the card shows and how keys move through it. No drawing and no Windows calls here.
use crate::{
    entry::{identity, word_url, Definition, Entry, LookupError, Pronunciation},
    presentation::{
        capture_notice, lookup_notice, pos_label, pronunciation_chips, Notice, NoticeAction,
        PronunciationChip, INVALID_INPUT,
    },
};
use std::{collections::BTreeSet, ops::Range};

#[derive(Debug, Clone, PartialEq)]
pub struct PosGroup {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Coverage {
    Bilingual,
    Partial,
    English,
    Empty,
}

/// Where one pronunciation chip stands. Only one sound loads or plays at a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sound {
    Idle,
    Loading,
    Playing,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryView {
    pub entry: Entry,
    pub groups: Vec<PosGroup>,
    /// Every reading, grouped by part of speech in tab order; `tab_chips` says which belong
    /// to each tab.
    pub chips: Vec<PronunciationChip>,
    tab_chips: Vec<Range<usize>>,
    pub sounds: Vec<Sound>,
    last_sound: Option<usize>,
    pub coverage: Coverage,
    pub tab: usize,
    /// How far the part-of-speech tabs are scrolled left, when there are more than fit.
    pub tab_scroll: f32,
    /// Likewise the readings, when they are on a line of their own and don't fit it.
    pub reading_scroll: f32,
    /// The sense under the mouse, or the one the arrow keys moved to. None when the card
    /// opens: nothing is highlighted until the user points at something.
    pub active: Option<usize>,
    /// Senses whose examples are open. The first one's are, to begin with.
    pub open: BTreeSet<usize>,
}

/// The page's own line breaks and indentation, which the parser keeps as they are
/// (`form of\n\n        be`), read as single spaces on the card.
fn tidy(text: &mut String) {
    let tidied = text.split_whitespace().collect::<Vec<_>>().join(" ");
    *text = tidied;
}

impl EntryView {
    pub fn new(mut entry: Entry) -> Self {
        for definition in &mut entry.definitions {
            tidy(&mut definition.text);
            tidy(&mut definition.translation);
            for example in &mut definition.examples {
                tidy(&mut example.text);
                tidy(&mut example.translation);
            }
        }
        let mut groups: Vec<PosGroup> = Vec::new();
        for definition in &entry.definitions {
            let (label, key) = pos_label(&definition.pos);
            // Senses Cambridge gives no part of speech would leave a bare count as the tab.
            let label = if label.is_empty() {
                "其他".to_owned()
            } else {
                label
            };
            if !groups.iter().any(|group| group.key == key) {
                groups.push(PosGroup { key, label });
            }
        }
        let translated = entry
            .definitions
            .iter()
            .filter(|d| !d.translation.trim().is_empty())
            .count();
        let coverage = match (entry.definitions.len(), translated) {
            (0, _) => Coverage::Empty,
            (total, done) if total == done => Coverage::Bilingual,
            (_, 0) => Coverage::English,
            _ => Coverage::Partial,
        };
        let (chips, tab_chips) = chips_by_tab(&entry.pronunciation, &groups);
        Self {
            entry,
            groups,
            sounds: vec![Sound::Idle; chips.len()],
            last_sound: None,
            chips,
            tab_chips,
            coverage,
            tab: 0,
            tab_scroll: 0.0,
            reading_scroll: 0.0,
            active: None,
            // Examples start folded: open by default they made the card too long
            // (maintainer, 2026-11-25).
            open: BTreeSet::new(),
        }
    }

    /// Definitions of the current part of speech. Numbers restart for each one.
    pub fn visible(&self) -> Vec<&Definition> {
        let Some(group) = self.groups.get(self.tab) else {
            return Vec::new();
        };
        self.entry
            .definitions
            .iter()
            .filter(|d| pos_label(&d.pos).1 == group.key)
            .collect()
    }

    pub fn origin(&self) -> Option<String> {
        (identity(&self.entry.query) != identity(&self.entry.word))
            .then(|| format!("{} → {}", self.entry.query, self.entry.word))
    }

    pub fn select_tab(&mut self, tab: usize) {
        if tab < self.groups.len() {
            self.tab = tab;
            // Each part of speech has readings of its own.
            self.reading_scroll = 0.0;
            self.active = None;
            self.open = BTreeSet::new();
        }
    }

    fn count(&self) -> usize {
        self.visible().len()
    }

    /// Tab, and Shift+Tab with `back`, wrapping around.
    pub fn next_tab(&mut self, back: bool) {
        let count = self.groups.len();
        if count > 0 {
            self.select_tab((self.tab + if back { count - 1 } else { 1 }) % count);
        }
    }

    /// The mouse is over sense `index`: it is highlighted, nothing else changes.
    pub fn hover(&mut self, index: usize) {
        if index < self.count() {
            self.active = Some(index);
        }
    }

    /// The mouse left the senses.
    pub fn leave(&mut self) {
        self.active = None;
    }

    /// ↓ and ↑. With nothing highlighted, either starts from the first sense.
    pub fn move_selection(&mut self, delta: i32) {
        let count = self.count() as i32;
        if count > 0 {
            self.active = Some(match self.active {
                None => 0,
                Some(at) => (at as i32 + delta).clamp(0, count - 1) as usize,
            });
        }
    }

    /// A click opens that sense's examples, or closes them if they are open.
    pub fn click_sense(&mut self, index: usize) {
        if index < self.count() {
            self.active = Some(index);
            if !self.open.remove(&index) {
                self.open.insert(index);
            }
        }
    }

    /// The highlighted sense, or the first; None without senses.
    fn current(&mut self) -> Option<usize> {
        if self.count() == 0 {
            return None;
        }
        let at = self.active.unwrap_or(0);
        self.active = Some(at);
        Some(at)
    }

    /// → opens and ← closes the highlighted sense's examples, the first sense's when
    /// nothing is highlighted.
    pub fn set_expanded(&mut self, open: bool) {
        if let Some(at) = self.current() {
            if open {
                self.open.insert(at);
            } else {
                self.open.remove(&at);
            }
        }
    }

    /// Every sense of the current part of speech with its examples open: the tallest this
    /// part of speech gets, for the room a card above the word keeps (maintainer, 2026-11-26).
    pub fn open_all(&mut self) {
        self.open = (0..self.count()).collect();
    }

    /// Enter: as a click on the highlighted sense, or on the first.
    pub fn toggle_current(&mut self) {
        if let Some(at) = self.current() {
            self.click_sense(at);
        }
    }

    pub fn sound_url(&self, index: usize) -> Option<&str> {
        self.chips
            .get(index)
            .map(|chip| chip.url.as_str())
            .filter(|url| !url.is_empty())
    }

    /// The readings shown with the current part of speech, as indexes into `chips`.
    pub fn tab_chips(&self) -> Range<usize> {
        self.tab_chips.get(self.tab).cloned().unwrap_or(0..0)
    }

    /// Ctrl+P: the next shown reading with a sound after the one played last, wrapping around.
    pub fn next_sound(&self) -> Option<usize> {
        let shown: Vec<usize> = self.tab_chips().collect();
        let start = self
            .last_sound
            .and_then(|last| shown.iter().position(|&index| index == last))
            .map_or(0, |position| position + 1);
        (0..shown.len())
            .map(|step| shown[(start + step) % shown.len()])
            .find(|&index| self.sound_url(index).is_some())
    }

    /// A chip that starts loading stops whatever else was loading or playing.
    pub fn set_sound(&mut self, index: usize, sound: Sound) {
        if sound == Sound::Loading {
            self.stop_sounds();
            self.last_sound = Some(index);
        }
        if let Some(slot) = self.sounds.get_mut(index) {
            *slot = sound;
        }
    }

    pub fn stop_sounds(&mut self) {
        for sound in &mut self.sounds {
            if matches!(sound, Sound::Loading | Sound::Playing) {
                *sound = Sound::Idle;
            }
        }
    }
}

/// Readings per part of speech, the way Cambridge lists them under each heading. Readings
/// whose part of speech has no tab go with the first tab, and a tab without readings of its
/// own shows the first tab's, so none is ever out of reach.
fn chips_by_tab(
    list: &[Pronunciation],
    groups: &[PosGroup],
) -> (Vec<PronunciationChip>, Vec<Range<usize>>) {
    if groups.is_empty() {
        let all = pronunciation_chips(list);
        let count = all.len();
        return (all, std::iter::once(0..count).collect());
    }
    let key = |item: &Pronunciation| pos_label(&item.pos).1;
    let mut chips = Vec::new();
    let mut ranges = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        let items: Vec<Pronunciation> = list
            .iter()
            .filter(|item| {
                let own = key(item);
                own == group.key || (index == 0 && !groups.iter().any(|other| other.key == own))
            })
            .cloned()
            .collect();
        let start = chips.len();
        chips.extend(pronunciation_chips(&items));
        ranges.push(start..chips.len());
    }
    let first = ranges[0].clone();
    for range in &mut ranges {
        if range.start == range.end {
            *range = first.clone();
        }
    }
    (chips, ranges)
}

/// The "去 Cambridge 验证" button of a blocked lookup (0.4.0 M2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// Not offered: another failure, or no WebView2 runtime (the 0.3.x buttons stay).
    Off,
    Offer,
    /// Pressed; the verification window is open.
    Waiting,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FailureView {
    pub notice: Notice,
    pub suggestions: Vec<String>,
    pub word: String,
    pub source_url: Option<String>,
    blocked: bool,
    pub verify: Verify,
}

impl FailureView {
    pub fn from_error(error: &LookupError, word: &str) -> Self {
        let notice = lookup_notice(error);
        let source_url = (notice.action == NoticeAction::Retry).then(|| word_url(word, "en-cn"));
        Self {
            notice,
            suggestions: error.suggestions.clone(),
            word: word.to_owned(),
            source_url,
            blocked: error.code == "CAMBRIDGE_BLOCKED",
            verify: Verify::Off,
        }
    }

    /// Offers verification for a blocked lookup when WebView2 is `available`.
    pub fn offer_verify(&mut self, available: bool) {
        if self.blocked && available && !self.word.is_empty() {
            self.verify = Verify::Offer;
        }
    }

    /// A capture that found nothing to look up. The input row stays for typing the word.
    pub fn capture(code: &str) -> Self {
        Self {
            notice: capture_notice(code),
            suggestions: Vec::new(),
            word: String::new(),
            source_url: None,
            blocked: false,
            verify: Verify::Off,
        }
    }

    pub fn invalid_input() -> Self {
        Self {
            notice: INVALID_INPUT,
            suggestions: Vec::new(),
            word: String::new(),
            source_url: None,
            blocked: false,
            verify: Verify::Off,
        }
    }

    pub fn can_retry(&self) -> bool {
        self.notice.action == NoticeAction::Retry
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Empty,
    Loading,
    Entry(Box<EntryView>),
    Failure(FailureView),
}

/// Where a meaning row sits in the list (PRD 2.4 “短语释义”).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Place {
    /// A phrase under an ordinary meaning of its group: indented, so it reads as belonging
    /// to that meaning.
    pub indent: bool,
    /// A phrase that is a meaning of its own (its group has no ordinary meaning before it):
    /// a little apart from the rows above.
    pub apart: bool,
}

/// How each of `rows` (the shown part of speech, in order) sits.
pub fn places(rows: &[&Definition]) -> Vec<Place> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            if row.phrase.is_empty() {
                return Place::default();
            }
            let before = &rows[..index];
            let indent = before
                .iter()
                .any(|other| other.group == row.group && other.phrase.is_empty());
            let first_of_group = before.last().is_none_or(|other| other.group != row.group);
            Place {
                indent,
                apart: !indent && index > 0 && first_of_group,
            }
        })
        .collect()
}

/// A phrase label in Chinese, for the common ones; any other stays as the page gives it.
pub fn label_text(label: &str) -> String {
    match label.trim().to_lowercase().as_str() {
        "plural" => "复数",
        "singular" => "单数",
        "uncountable" => "不可数",
        "countable" => "可数",
        "informal" => "非正式",
        "formal" => "正式",
        "old-fashioned" => "过时",
        "slang" => "俚语",
        "disapproving" => "贬义",
        "approving" => "褒义",
        "humorous" => "幽默",
        "literary" => "书面",
        "specialized" => "专业",
        "offensive" => "冒犯",
        "uk" => "英式",
        "us" => "美式",
        "mainly uk" => "主要英式",
        "mainly us" => "主要美式",
        other => return other.to_owned(),
    }
    .to_owned()
}

/// A meaning that is only the word itself (`limit:` under `limits [plural]`): Cambridge's way
/// of saying the phrase means what the word means here. Not worth a line of its own.
pub fn refers_back(definition: &Definition, word: &str) -> bool {
    let text = definition.text.trim().trim_end_matches(':').trim();
    !definition.phrase.is_empty() && !text.is_empty() && text.eq_ignore_ascii_case(word.trim())
}

/// What “复制这条释义” puts on the clipboard: the phrase, the translation, then the English
/// meaning, one per line; whichever is missing is left out.
pub fn sense_text(definition: &Definition) -> String {
    [
        definition.phrase.trim(),
        definition.translation.trim(),
        definition.text.trim(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\r\n")
}

/// The appearance choices, in the order the settings page shows them.
pub const THEMES: [(&str, &str); 3] = [("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")];

pub fn theme_index(theme: &str) -> usize {
    THEMES.iter().position(|(id, _)| *id == theme).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingsKey {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Escape,
}

/// What a key or click on the settings page asks the app to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingsChange {
    Nothing,
    Close,
    ToggleAuto,
    Record,
    StopRecording,
    Theme(&'static str),
}

/// The settings page: auto lookup, the lookup shortcut and the appearance, one per row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingsView {
    pub row: usize,
    /// Waiting for the user to press a new shortcut.
    pub recording: bool,
    /// Why the last change didn't take, shown under the shortcut row.
    pub notice: Option<String>,
}

impl SettingsView {
    pub const ROWS: usize = 3;

    pub fn key(&mut self, key: SettingsKey, theme: &str) -> SettingsChange {
        if self.recording {
            return match key {
                SettingsKey::Escape => SettingsChange::StopRecording,
                _ => SettingsChange::Nothing,
            };
        }
        let current = theme_index(theme);
        match key {
            SettingsKey::Up => {
                self.row = self.row.saturating_sub(1);
                SettingsChange::Nothing
            }
            SettingsKey::Down => {
                self.row = (self.row + 1).min(Self::ROWS - 1);
                SettingsChange::Nothing
            }
            SettingsKey::Escape => SettingsChange::Close,
            SettingsKey::Enter => match self.row {
                0 => SettingsChange::ToggleAuto,
                1 => SettingsChange::Record,
                _ => SettingsChange::Theme(THEMES[(current + 1) % THEMES.len()].0),
            },
            SettingsKey::Left if self.row == 2 && current > 0 => {
                SettingsChange::Theme(THEMES[current - 1].0)
            }
            SettingsKey::Right if self.row == 2 && current + 1 < THEMES.len() => {
                SettingsChange::Theme(THEMES[current + 1].0)
            }
            SettingsKey::Left | SettingsKey::Right => SettingsChange::Nothing,
        }
    }
}

/// The shortcut text for a key pressed while recording, for `shortcut::parse` to judge.
/// None while only modifiers are down, so the user can keep building the combination.
pub fn pressed_combo(ctrl: bool, alt: bool, shift: bool, key: u16) -> Option<String> {
    let name = match key {
        // Shift, Ctrl, Alt and both Windows keys.
        0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5 => return None,
        0x30..=0x39 | 0x41..=0x5A => char::from(key as u8).to_string(),
        0x70..=0x87 => format!("F{}", key - 0x6F),
        other => format!("Key{other}"),
    };
    let mut parts = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    parts.push(&name);
    Some(parts.join("+"))
}

/// The only outside links the app opens: Cambridge pages over HTTPS.
pub fn allowed_link(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str() == Some("dictionary.cambridge.org")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::read_api_entry;
    use serde_json::json;

    fn definition(pos: &str, translation: &str) -> serde_json::Value {
        json!({"pos":pos,"text":"meaning","translation":translation,"example":[]})
    }
    fn view(definitions: Vec<serde_json::Value>) -> EntryView {
        EntryView::new(read_api_entry(&json!({"entry":{"word":"run","pos":[],"definition":definitions,"pronunciation":[]}}), "run", "en-cn").unwrap())
    }

    #[test]
    fn page_line_breaks_inside_a_sense_read_as_spaces() {
        let card = view(vec![json!({
            "pos": "verb",
            "text": "we/you/they form of\n\n        be",
            "translation": " （主语为we、you和they时）\n是 ",
            "example": [{"text": "Are you\n   hungry?", "translation": "你饿吗？\n"}]
        })]);
        let sense = &card.entry.definitions[0];
        assert_eq!(sense.text, "we/you/they form of be");
        assert_eq!(sense.translation, "（主语为we、you和they时） 是");
        assert_eq!(sense.examples[0].text, "Are you hungry?");
        assert_eq!(sense.examples[0].translation, "你饿吗？");
    }

    fn labels(card: &EntryView) -> Vec<&str> {
        card.groups.iter().map(|g| g.label.as_str()).collect()
    }

    #[test]
    fn senses_are_grouped_by_part_of_speech_ignoring_grammar_codes() {
        let mut card = view(vec![
            definition("verb", "跑"),
            definition("noun [ C ]", "跑步"),
            definition("verb [ I ]", "经营"),
        ]);
        assert_eq!(labels(&card), ["动词", "名词"]);
        assert_eq!(card.visible().len(), 2);
        card.next_tab(false);
        assert_eq!(card.visible().len(), 1);
    }

    #[test]
    fn senses_without_a_part_of_speech_get_a_named_tab() {
        // As for "com-": a prefix sense and one Cambridge leaves unlabelled.
        let mut card = view(vec![definition("prefix", "共；同"), definition("", "公司")]);
        assert_eq!(labels(&card), ["前缀", "其他"]);
        card.next_tab(false);
        assert_eq!(card.visible()[0].translation, "公司");
    }

    fn three() -> EntryView {
        view(vec![
            definition("verb", "跑"),
            definition("verb", "经营"),
            definition("verb", "流"),
        ])
    }

    #[test]
    fn a_card_opens_with_nothing_highlighted_and_every_example_folded() {
        let card = three();
        assert_eq!(card.active, None);
        assert_eq!(
            card.open,
            BTreeSet::new(),
            "examples start folded (2026-11-25)"
        );
    }

    #[test]
    fn pointing_only_highlights_and_leaving_clears_it() {
        let mut card = three();
        card.hover(2);
        assert_eq!(card.active, Some(2));
        assert_eq!(card.open, BTreeSet::new(), "hovering opens nothing");
        card.hover(1);
        assert_eq!(card.active, Some(1));
        card.leave();
        assert_eq!(card.active, None);
        card.hover(7);
        assert_eq!(card.active, None, "no such sense");
    }

    #[test]
    fn a_click_toggles_that_sense_alone() {
        let mut card = three();
        card.click_sense(2);
        assert_eq!(card.open, BTreeSet::from([2]));
        assert_eq!(card.active, Some(2));
        card.click_sense(0);
        assert_eq!(card.open, BTreeSet::from([0, 2]), "others stay as they are");
        card.click_sense(2);
        assert_eq!(card.open, BTreeSet::from([0]));
        card.click_sense(0);
        assert_eq!(card.open, BTreeSet::new(), "all shut is allowed");
        card.click_sense(9);
        assert_eq!(card.open, BTreeSet::new(), "no such sense");
    }

    #[test]
    fn the_arrows_start_from_the_first_sense_and_stay_inside_the_list() {
        let mut card = three();
        card.move_selection(1);
        assert_eq!(
            card.active,
            Some(0),
            "↓ with nothing highlighted: the first"
        );
        card.move_selection(1);
        card.move_selection(1);
        card.move_selection(1);
        assert_eq!(card.active, Some(2), "stops at the last");
        card.leave();
        card.move_selection(-1);
        assert_eq!(
            card.active,
            Some(0),
            "↑ with nothing highlighted: the first too"
        );
        card.move_selection(-1);
        assert_eq!(card.active, Some(0));
        let mut empty = view(vec![]);
        empty.move_selection(1);
        assert_eq!(empty.active, None, "nothing to highlight");
    }

    // Catches: the room kept for a card above the word counting only some senses' examples,
    // or senses of another part of speech.
    #[test]
    fn open_all_opens_every_sense_of_the_current_part_of_speech() {
        let mut card = three();
        card.open_all();
        assert_eq!(card.open, BTreeSet::from([0, 1, 2]));
        let mut mixed = view(vec![
            definition("noun", "跑步"),
            definition("verb", "跑"),
            definition("verb", "经营"),
        ]);
        mixed.open_all();
        assert_eq!(
            mixed.open,
            BTreeSet::from([0]),
            "the noun tab has one sense"
        );
        mixed.select_tab(1);
        mixed.open_all();
        assert_eq!(mixed.open, BTreeSet::from([0, 1]), "the verb tab has two");
        let mut empty = view(vec![]);
        empty.open_all();
        assert!(empty.open.is_empty());
    }

    #[test]
    fn right_left_and_enter_act_on_the_highlighted_sense_or_the_first() {
        let mut card = three();
        card.set_expanded(false);
        assert_eq!(
            (card.active, card.open.clone()),
            (Some(0), BTreeSet::new()),
            "← with nothing highlighted closes the first"
        );
        card.set_expanded(true);
        assert_eq!(card.open, BTreeSet::from([0]));
        card.hover(1);
        card.set_expanded(true);
        card.set_expanded(true);
        assert_eq!(card.open, BTreeSet::from([0, 1]), "→ twice is still open");
        card.toggle_current();
        assert_eq!(card.open, BTreeSet::from([0]));
        card.toggle_current();
        assert_eq!(card.open, BTreeSet::from([0, 1]));
        let mut empty = view(vec![]);
        empty.set_expanded(true);
        empty.toggle_current();
        assert_eq!(
            (empty.active, empty.open.len()),
            (None, 0),
            "an entry without senses keeps its default"
        );
    }

    #[test]
    fn another_part_of_speech_starts_as_a_new_card() {
        let mut card = view(vec![
            definition("verb", "跑"),
            definition("verb", "经营"),
            definition("noun", "跑步"),
            definition("adjective", "快的"),
        ]);
        card.hover(1);
        card.click_sense(1);
        card.next_tab(false);
        assert_eq!(card.visible()[0].translation, "跑步");
        assert_eq!((card.active, card.open.clone()), (None, BTreeSet::new()));
        card.next_tab(true);
        assert_eq!(card.tab, 0, "Shift+Tab goes back");
        card.next_tab(true);
        assert_eq!(card.tab, 2, "and wraps around");
        card.next_tab(false);
        assert_eq!(card.tab, 0, "Tab wraps too");
        card.select_tab(9);
        assert_eq!(card.tab, 0, "no such tab");
    }

    #[test]
    fn coverage_follows_available_translations() {
        assert_eq!(
            view(vec![definition("verb", "跑")]).coverage,
            Coverage::Bilingual
        );
        assert_eq!(
            view(vec![definition("verb", "跑"), definition("verb", " ")]).coverage,
            Coverage::Partial
        );
        assert_eq!(
            view(vec![definition("verb", "")]).coverage,
            Coverage::English
        );
        assert_eq!(view(vec![]).coverage, Coverage::Empty);
    }

    #[test]
    fn a_different_headword_is_shown_as_the_query_arrow() {
        let mut card = view(vec![]);
        assert_eq!(card.origin(), None);
        card.entry.query = "ran".into();
        assert_eq!(card.origin().unwrap(), "ran → run");
    }

    fn voiced(urls: &[&str]) -> EntryView {
        let pronunciation: Vec<_> = urls
            .iter()
            .enumerate()
            .map(|(index, url)| json!({"pos":"noun","lang":"uk","pron":format!("/p{index}/"),"url":url}))
            .collect();
        EntryView::new(read_api_entry(&json!({"entry":{"word":"run","pos":[],"definition":[],"pronunciation":pronunciation}}), "run", "en-cn").unwrap())
    }

    fn spoken(pronunciation: serde_json::Value, definitions: Vec<serde_json::Value>) -> EntryView {
        EntryView::new(read_api_entry(&json!({"entry":{"word":"record","pos":[],"definition":definitions,"pronunciation":pronunciation}}), "record", "en-cn").unwrap())
    }
    fn shown(card: &EntryView) -> Vec<(String, String)> {
        card.tab_chips()
            .map(|index| {
                (
                    card.chips[index].lang.clone(),
                    card.chips[index].pron.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn readings_follow_the_part_of_speech_tab() {
        let site = "https://dictionary.cambridge.org/media/";
        let mut card = spoken(
            json!([
                {"pos":"noun","lang":"uk","pron":"/ˈrek.ɔːd/","url":format!("{site}n-uk.mp3")},
                {"pos":"noun","lang":"us","pron":"/ˈrek.ɚd/","url":format!("{site}n-us.mp3")},
                {"pos":"verb","lang":"uk","pron":"/rɪˈkɔːd/","url":format!("{site}v-uk.mp3")},
                {"pos":"verb","lang":"us","pron":"/rɪˈkɔːrd/","url":format!("{site}v-us.mp3")}
            ]),
            vec![
                definition("noun [ C ]", "记录"),
                definition("verb [ T ]", "录音"),
            ],
        );
        assert_eq!(
            shown(&card),
            [
                ("英".into(), "/ˈrek.ɔːd/".into()),
                ("美".into(), "/ˈrek.ɚd/".into())
            ]
        );
        card.next_tab(false);
        assert_eq!(
            shown(&card),
            [
                ("英".into(), "/rɪˈkɔːd/".into()),
                ("美".into(), "/rɪˈkɔːrd/".into())
            ]
        );
        assert_eq!(card.chips.len(), 4, "every reading is still there");
    }

    #[test]
    fn no_reading_is_out_of_reach_when_parts_of_speech_disagree() {
        let site = "https://dictionary.cambridge.org/media/";
        // Readings only under "adjective", which has no definitions; definitions under two tabs.
        let card = spoken(
            json!([{"pos":"adjective","lang":"uk","pron":"/a/","url":format!("{site}a.mp3")}]),
            vec![definition("noun", "名"), definition("verb", "动")],
        );
        let mut card = card;
        assert_eq!(
            shown(&card),
            [("英".into(), "/a/".into())],
            "orphans join the first tab"
        );
        card.next_tab(false);
        assert_eq!(
            shown(&card),
            [("英".into(), "/a/".into())],
            "an empty tab shows the first tab's"
        );
    }

    #[test]
    fn ctrl_p_stays_within_the_shown_readings() {
        let site = "https://dictionary.cambridge.org/media/";
        let mut card = spoken(
            json!([
                {"pos":"noun","lang":"uk","pron":"/n1/","url":format!("{site}1.mp3")},
                {"pos":"noun","lang":"us","pron":"/n2/","url":format!("{site}2.mp3")},
                {"pos":"verb","lang":"uk","pron":"/v1/","url":format!("{site}3.mp3")}
            ]),
            vec![definition("noun", "名"), definition("verb", "动")],
        );
        assert_eq!(card.next_sound(), Some(0));
        card.set_sound(0, Sound::Loading);
        assert_eq!(card.next_sound(), Some(1));
        card.set_sound(1, Sound::Loading);
        assert_eq!(card.next_sound(), Some(0), "wraps within the noun readings");
        card.next_tab(false);
        assert_eq!(card.next_sound(), Some(2));
    }

    #[test]
    fn ctrl_p_cycles_through_chips_that_have_a_sound() {
        let base = "https://dictionary.cambridge.org/media/";
        let mut card = voiced(&[&format!("{base}a.mp3"), "", &format!("{base}c.mp3")]);
        assert_eq!(card.next_sound(), Some(0));
        card.set_sound(0, Sound::Loading);
        assert_eq!(
            card.next_sound(),
            Some(2),
            "a chip without a sound is skipped"
        );
        card.set_sound(2, Sound::Loading);
        assert_eq!(card.next_sound(), Some(0));
        assert_eq!(voiced(&[""]).next_sound(), None, "no reading has a sound");
        assert_eq!(voiced(&[]).next_sound(), None);
    }

    #[test]
    fn only_one_sound_loads_or_plays_and_failures_stay_visible() {
        let base = "https://dictionary.cambridge.org/media/";
        let mut card = voiced(&[
            &format!("{base}a.mp3"),
            &format!("{base}b.mp3"),
            &format!("{base}c.mp3"),
        ]);
        card.set_sound(0, Sound::Failed);
        card.set_sound(1, Sound::Playing);
        card.set_sound(2, Sound::Loading);
        assert_eq!(card.sounds, [Sound::Failed, Sound::Idle, Sound::Loading]);
        card.stop_sounds();
        assert_eq!(card.sounds, [Sound::Failed, Sound::Idle, Sound::Idle]);
    }

    #[test]
    fn only_retryable_failures_offer_the_browser() {
        let blocked = FailureView::from_error(&LookupError::other("CAMBRIDGE_BLOCKED"), "term");
        assert!(blocked.can_retry());
        assert!(blocked.source_url.unwrap().ends_with("/term"));
        let missing = LookupError {
            not_found: true,
            suggestions: vec!["terminal".into()],
            code: "WORD_NOT_FOUND".into(),
            status: Some(404),
        };
        let failure = FailureView::from_error(&missing, "termnal");
        assert!(!failure.can_retry() && failure.source_url.is_none());
        assert_eq!(failure.suggestions, ["terminal"]);
    }

    /// Blocked by Cloudflare: one button to verify, when WebView2 can run it; without the
    /// runtime the 0.3.x way (open in the browser, retry). Other failures never offer it.
    #[test]
    fn only_a_blocked_lookup_offers_verification() {
        let mut blocked = FailureView::from_error(&LookupError::other("CAMBRIDGE_BLOCKED"), "term");
        assert_eq!(blocked.verify, Verify::Off);
        blocked.offer_verify(true);
        assert_eq!(blocked.verify, Verify::Offer);
        let mut old = FailureView::from_error(&LookupError::other("CAMBRIDGE_BLOCKED"), "term");
        old.offer_verify(false);
        assert_eq!(old.verify, Verify::Off);
        assert!(old.can_retry() && old.source_url.is_some());
        for code in [
            "CAMBRIDGE_UNAVAILABLE",
            "CAMBRIDGE_TIMEOUT",
            "INVALID_CAMBRIDGE_PAGE",
        ] {
            let mut other = FailureView::from_error(&LookupError::other(code), "term");
            other.offer_verify(true);
            assert_eq!(other.verify, Verify::Off, "{code}");
        }
        let mut capture = FailureView::capture("no_selection");
        capture.offer_verify(true);
        assert_eq!(capture.verify, Verify::Off);
    }

    fn phrased(rows: &[(&str, usize)]) -> Vec<Definition> {
        rows.iter()
            .map(|(phrase, group)| Definition {
                pos: "noun".into(),
                source: String::new(),
                text: "meaning".into(),
                translation: String::new(),
                examples: Vec::new(),
                phrase: (*phrase).into(),
                labels: Vec::new(),
                group: *group,
            })
            .collect()
    }

    // Catches: a phrase not shown under the meaning it belongs to, a phrase that is a meaning
    // of its own run into the row above, and ordinary rows moved.
    #[test]
    fn phrases_sit_under_their_meaning_or_apart_when_they_stand_alone() {
        // light (noun) and run (verb), shaped as on the pages the maintainer saved.
        let rows = phrased(&[
            ("", 0),
            ("", 0),
            ("", 1),
            ("set light to something", 1),
            ("run for office", 2),
            ("a run of something", 3),
            ("the runs", 3),
        ]);
        let refs: Vec<&Definition> = rows.iter().collect();
        let got: Vec<(bool, bool)> = places(&refs).iter().map(|p| (p.indent, p.apart)).collect();
        assert_eq!(
            got,
            [
                (false, false),
                (false, false),
                (false, false),
                (true, false),
                (false, true),
                (false, true),
                (false, false),
            ]
        );
        // A phrase first in the list is not pushed down.
        let first = phrased(&[("a run of something", 0)]);
        assert_eq!(
            places(&first.iter().collect::<Vec<_>>()),
            [Place::default()]
        );
    }

    // Catches: a label shown in English when it has a common Chinese name, an unknown one
    // lost, and `limit:` under `limits` shown as if it were a meaning.
    #[test]
    fn labels_read_in_chinese_and_a_meaning_that_points_back_is_left_out() {
        assert_eq!(label_text("plural"), "复数");
        assert_eq!(label_text("Informal"), "非正式");
        assert_eq!(label_text("Australian English"), "australian english");
        let mut rows = phrased(&[("limits", 0)]);
        rows[0].text = "limit: ".into();
        assert!(refers_back(&rows[0], "limit"));
        rows[0].text = "the outer edges of an area".into();
        assert!(!refers_back(&rows[0], "limit"));
        let mut plain = phrased(&[("", 0)]);
        plain[0].text = "limit".into();
        assert!(!refers_back(&plain[0], "limit"), "only phrases point back");
    }

    #[test]
    fn a_copied_phrase_starts_with_the_phrase() {
        let mut rows = phrased(&[("make light of something", 0)]);
        rows[0].translation = "轻视".into();
        assert_eq!(
            sense_text(&rows[0]),
            "make light of something\r\n轻视\r\nmeaning"
        );
    }

    #[test]
    fn a_copied_sense_is_the_translation_then_the_meaning() {
        let card = view(vec![
            definition("verb", " 跑 "),
            json!({"pos":"verb","text":"","translation":"经营","example":[]}),
            definition("verb", ""),
        ]);
        let senses = card.visible();
        assert_eq!(sense_text(senses[0]), "跑\r\nmeaning");
        assert_eq!(sense_text(senses[1]), "经营");
        assert_eq!(sense_text(senses[2]), "meaning");
    }

    #[test]
    fn the_settings_page_moves_by_row_and_each_row_has_its_change() {
        let mut page = SettingsView::default();
        assert_eq!(page.key(SettingsKey::Up, "system"), SettingsChange::Nothing);
        assert_eq!(page.row, 0);
        assert_eq!(
            page.key(SettingsKey::Enter, "system"),
            SettingsChange::ToggleAuto
        );
        page.key(SettingsKey::Down, "system");
        assert_eq!(
            page.key(SettingsKey::Enter, "system"),
            SettingsChange::Record
        );
        page.key(SettingsKey::Down, "system");
        page.key(SettingsKey::Down, "system");
        assert_eq!(page.row, 2, "the last row stays selected");
        assert_eq!(
            page.key(SettingsKey::Escape, "system"),
            SettingsChange::Close
        );
    }

    #[test]
    fn the_appearance_row_steps_through_the_choices() {
        let mut page = SettingsView {
            row: 2,
            ..Default::default()
        };
        assert_eq!(
            page.key(SettingsKey::Right, "system"),
            SettingsChange::Theme("light")
        );
        assert_eq!(
            page.key(SettingsKey::Left, "light"),
            SettingsChange::Theme("system")
        );
        assert_eq!(
            page.key(SettingsKey::Left, "system"),
            SettingsChange::Nothing
        );
        assert_eq!(
            page.key(SettingsKey::Right, "dark"),
            SettingsChange::Nothing
        );
        assert_eq!(
            page.key(SettingsKey::Enter, "dark"),
            SettingsChange::Theme("system"),
            "Enter wraps"
        );
        page.row = 0;
        assert_eq!(
            page.key(SettingsKey::Right, "system"),
            SettingsChange::Nothing
        );
    }

    #[test]
    fn while_recording_only_escape_does_anything() {
        let mut page = SettingsView {
            row: 1,
            recording: true,
            notice: None,
        };
        for key in [
            SettingsKey::Up,
            SettingsKey::Down,
            SettingsKey::Enter,
            SettingsKey::Left,
        ] {
            assert_eq!(page.key(key, "system"), SettingsChange::Nothing);
        }
        assert_eq!(page.row, 1);
        assert_eq!(
            page.key(SettingsKey::Escape, "system"),
            SettingsChange::StopRecording
        );
    }

    #[test]
    fn a_recorded_combination_reads_like_the_settings_file() {
        assert_eq!(
            pressed_combo(true, true, false, 0x41).unwrap(),
            "Ctrl+Alt+A"
        );
        assert_eq!(
            pressed_combo(false, true, true, 0x37).unwrap(),
            "Alt+Shift+7"
        );
        assert_eq!(pressed_combo(true, false, false, 0x7B).unwrap(), "Ctrl+F12");
        assert_eq!(
            pressed_combo(true, false, false, 0xBC).unwrap(),
            "Ctrl+Key188"
        );
        for modifier in [0x10, 0x11, 0x12, 0x5B, 0xA2] {
            assert_eq!(pressed_combo(true, false, false, modifier), None);
        }
        // What the parser then makes of them, as 0.2.0 does.
        assert_eq!(
            crate::capture::shortcut::parse(&pressed_combo(true, true, false, 0x44).unwrap())
                .unwrap()
                .unwrap()
                .text,
            "Ctrl+Alt+D"
        );
        for refused in [
            pressed_combo(true, false, false, 0x7B),
            pressed_combo(false, false, true, 0x44),
            pressed_combo(true, false, false, 0xBC),
        ] {
            assert!(crate::capture::shortcut::parse(&refused.unwrap()).is_err());
        }
    }

    #[test]
    fn only_cambridge_links_over_https_may_open() {
        assert!(allowed_link(
            "https://dictionary.cambridge.org/dictionary/english/run"
        ));
        for url in [
            "http://dictionary.cambridge.org/x",
            "https://example.com/",
            "https://dictionary.cambridge.org.evil.test/",
            "file:///c:/x",
            "nonsense",
        ] {
            assert!(!allowed_link(url), "{url}");
        }
    }
}
