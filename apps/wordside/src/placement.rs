//! Where the card goes for a captured word: right under the word's line, or under the text
//! field it was typed in; above when there is no room below; by the point the capture used
//! when the source didn't say where the word is. Pure: screen pixels in, screen pixels out.
use crate::capture::Anchor;

/// Space between the line (or field) and the card, in device-independent pixels.
pub const GAP: f32 = 10.0;
/// With only a point to go on, the line is taken to reach this far above and below it.
pub const HALF_LINE: f32 = 12.0;
/// The card's text starts this far in from its edge, so it starts under the word's.
const TEXT_INSET: f32 = 14.0;
/// Without the word's place the card starts this far right of the point, as in 0.3.
const POINT_OFFSET: f32 = 14.0;
/// The card keeps this far from the edges of the work area.
pub const MARGIN: f32 = 8.0;

/// Where the card's top-left corner goes. `above`: the card sits above the line, so it
/// should grow upwards from its bottom edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub x: i32,
    pub y: i32,
    pub above: bool,
}

/// `card`: the card's size at its tallest, so a long entry fits where it lands.
/// `work`: the monitor's work area (left, top, right, bottom). `scale`: its DPI / 96.
pub fn place(anchor: &Anchor, card: (i32, i32), work: (i32, i32, i32, i32), scale: f32) -> Placed {
    let px = |dip: f32| (dip * scale).round() as i32;
    let (width, height) = card;
    let (left, top, right, bottom) = work;
    // What the card must not cover, and where its left edge lines up.
    let (line_top, line_bottom, x) = match (anchor.field, anchor.word) {
        (Some(field), _) => (field.top, field.bottom, field.left),
        (None, Some(word)) => (word.top, word.bottom, word.left - px(TEXT_INSET)),
        (None, None) => {
            let (x, y) = anchor.point;
            (y - px(HALF_LINE), y + px(HALF_LINE), x + px(POINT_OFFSET))
        }
    };
    let x = x.min(right - width - px(MARGIN)).max(left + px(MARGIN));
    let below = line_bottom + px(GAP);
    // The card's bottom edge when it goes above.
    let above_bottom = line_top - px(GAP);
    let room_below = bottom - px(MARGIN) - below;
    let room_above = above_bottom - (top + px(MARGIN));
    let above = room_below < height && room_above > room_below;
    let y = if above { above_bottom - height } else { below };
    let y = y.min(bottom - px(MARGIN) - height).max(top + px(MARGIN));
    Placed { x, y, above }
}

/// How tall a card above the word opens at least, so that once its top stays put it can grow
/// down, over the word's line, to its longest part of speech (`tallest`) within the room
/// below its bottom edge (`below`, to the work area's bottom); None when that room is enough.
/// Device-independent pixels.
pub fn least_above(tallest: f32, below: f32) -> Option<f32> {
    let least = tallest - below;
    (least > 0.0).then_some(least)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::ScreenRect;

    const SCREEN: (i32, i32, i32, i32) = (0, 0, 1920, 1080);
    const CARD: (i32, i32) = (400, 420);

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Option<ScreenRect> {
        Some(ScreenRect {
            left,
            top,
            right,
            bottom,
        })
    }
    fn word(left: i32, top: i32, right: i32, bottom: i32) -> Anchor {
        Anchor {
            point: (right, bottom - 4),
            word: rect(left, top, right, bottom),
            field: None,
        }
    }
    fn point(x: i32, y: i32) -> Anchor {
        Anchor {
            point: (x, y),
            word: None,
            field: None,
        }
    }
    // Catches: a card above the word kept at its longest part of speech's height however much
    // room there is to grow down (a blank card where none was needed), or kept at its own
    // height with no room (squeezed flat when the reader switches).
    #[test]
    fn a_card_above_reserves_only_what_the_room_below_lacks() {
        assert_eq!(least_above(420.0, 0.0), Some(420.0), "no room: all of it");
        assert_eq!(least_above(420.0, 150.0), Some(270.0), "420 − 150");
        assert_eq!(least_above(300.0, 300.0), None, "just enough");
        assert_eq!(least_above(300.0, 500.0), None);
    }

    fn placed(x: i32, y: i32, above: bool) -> Placed {
        Placed { x, y, above }
    }

    // Catches a card that covers the word's line, ignores the field, or forgets the DPI.
    #[test]
    fn right_under_the_words_line() {
        // 220 + 10 below the line; text lined up: 100 − 14.
        assert_eq!(
            place(&word(100, 200, 160, 220), CARD, SCREEN, 1.0),
            placed(86, 230, false)
        );
        // At 200% everything doubles: 440 + 20, 200 − 28.
        assert_eq!(
            place(
                &word(200, 400, 320, 440),
                (800, 840),
                (0, 0, 3840, 2160),
                2.0
            ),
            placed(172, 460, false)
        );
    }

    #[test]
    fn under_the_field_it_was_typed_in() {
        let anchor = Anchor {
            point: (180, 320),
            word: rect(120, 306, 180, 324),
            field: rect(50, 300, 650, 330),
        };
        // Lined up with the field's edge, 10 below it.
        assert_eq!(place(&anchor, CARD, SCREEN, 1.0), placed(50, 340, false));
    }

    #[test]
    fn above_when_the_card_would_run_off_the_bottom() {
        // Below would end at 930 + 420 = 1350 > 1072: the bottom edge goes 10 above the
        // line instead, 900 − 10 − 420 = 470.
        assert_eq!(
            place(&word(100, 900, 160, 920), CARD, SCREEN, 1.0),
            placed(86, 470, true)
        );
    }

    #[test]
    fn by_the_point_when_the_source_gave_no_place() {
        // The line is taken as 12 above and below the point: 500 + (12 + 10) × 2 = 544;
        // to the right as in 0.3: 1000 + 14 × 2.
        assert_eq!(
            place(&point(1000, 500), (800, 840), (0, 0, 3840, 2160), 2.0),
            placed(1028, 544, false)
        );
    }

    // The 0.3 cases: a monitor's corner, and a monitor left of the main one.
    #[test]
    fn monitor_edges_and_negative_coordinates() {
        // Right edge: 1920 − 480 − 8 = 1432. Bottom: above, 1070 − 22 − 680 = 368.
        assert_eq!(
            place(&point(1910, 1070), (480, 680), SCREEN, 1.0),
            placed(1432, 368, true)
        );
        assert_eq!(
            place(&point(-1900, 100), (480, 680), (-1920, 0, 0, 1080), 1.0),
            placed(-1886, 122, false)
        );
        // Left edge: no further left than 8 in.
        assert_eq!(
            place(&word(5, 200, 60, 220), CARD, SCREEN, 1.0),
            placed(8, 230, false)
        );
    }

    #[test]
    fn a_short_screen_takes_the_roomier_side_and_stays_on_it() {
        // Work area 600 tall: below has 592 − 280 = 312, above 240 − 8 = 232. Neither
        // holds 420, so below, moved up to stay on screen: 600 − 8 − 420 = 172.
        assert_eq!(
            place(&word(100, 250, 160, 270), CARD, (0, 0, 1920, 600), 1.0),
            placed(86, 172, false)
        );
        // And the other way round: more room above, kept on screen at the top.
        assert_eq!(
            place(&word(100, 330, 160, 350), CARD, (0, 0, 1920, 600), 1.0),
            placed(86, 8, true)
        );
    }
}
