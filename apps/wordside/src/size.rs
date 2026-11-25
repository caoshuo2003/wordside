//! How big the card is drawn: the whole card scales together, 80% to 140% (PRD 2.4 “卡片大小”).
//! Pure arithmetic, no Windows calls; the window code turns pointer moves and wheel notches
//! into calls here.

pub const MIN: f32 = 0.8;
pub const MAX: f32 = 1.4;
pub const DEFAULT: f32 = 1.0;
/// One wheel notch with Ctrl held.
pub const STEP: f32 = 0.05;
/// A drag that ends this close to 100% lands on it.
const SNAP: f32 = 0.035;

/// Kept in range and rounded to a whole percent, the way it is saved.
pub fn settle(scale: f32) -> f32 {
    if !scale.is_finite() {
        return DEFAULT;
    }
    (scale.clamp(MIN, MAX) * 100.0).round() / 100.0
}

/// A size from dragging the edge: whole percents, and close to 100% is 100%.
pub fn dragged(scale: f32) -> f32 {
    let scale = settle(scale);
    if (scale - DEFAULT).abs() <= SNAP + 1e-4 {
        DEFAULT
    } else {
        scale
    }
}

/// Ctrl+wheel: `notches` up (positive) makes it bigger, one 5% step a notch, on the 5% grid.
/// A move across 100% stops there first, so 100% is never skipped.
pub fn wheel(scale: f32, notches: i32) -> f32 {
    let from = settle(scale);
    if notches == 0 {
        return from;
    }
    // The first notch goes to the next grid step in its direction, which from a dragged
    // size like 91% is less than a whole step.
    let grid = from / STEP;
    let first = if notches > 0 {
        (grid + 1e-3).floor() as i32 + 1
    } else {
        (grid - 1e-3).ceil() as i32 - 1
    };
    let next = settle((first + notches - notches.signum()) as f32 * STEP);
    if (from < DEFAULT && next > DEFAULT) || (from > DEFAULT && next < DEFAULT) {
        DEFAULT
    } else {
        next
    }
}

/// Dragging the right edge (`corner` false) or the bottom-right corner, `dx`, `dy` pixels from
/// where it was pressed, on a card `width` × `height` pixels at `scale` when pressed. The edge
/// counts sideways movement only. The corner counts movement along the card's diagonal, so the
/// size follows the pointer smoothly whichever way it leans (the prototype jumped from 91% to
/// 110% when it switched between the two directions). `rising`: the card grows upwards from its
/// bottom edge, which stays put, so up and down mean nothing there and only sideways counts.
pub fn drag(
    scale: f32,
    (dx, dy): (f32, f32),
    (width, height): (f32, f32),
    corner: bool,
    rising: bool,
) -> f32 {
    if width <= 0.0 {
        return dragged(scale);
    }
    let grow = if corner && !rising && height > 0.0 {
        (dx * width + dy * height) * width / (width * width + height * height)
    } else {
        dx
    };
    dragged(scale * (width + grow) / width)
}

/// "100%", for the badge shown while the size changes.
pub fn percent(scale: f32) -> String {
    format!("{}%", (settle(scale) * 100.0).round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    // Catches: a size outside 80–140% or between whole percents reaching the settings file.
    #[test]
    fn sizes_stay_in_range_and_whole_percents() {
        assert!(near(settle(0.5), 0.8));
        assert!(near(settle(2.0), 1.4));
        assert!(near(settle(1.234), 1.23));
        assert!(near(settle(f32::NAN), 1.0));
    }

    // Catches: dragging past 100% without being able to stop on it (the maintainer's
    // 91% → 110% complaint).
    #[test]
    fn a_drag_near_100_lands_on_it() {
        assert!(near(dragged(1.03), 1.0));
        assert!(near(dragged(0.97), 1.0));
        assert!(near(dragged(1.034), 1.0));
        assert!(near(dragged(1.04), 1.04));
        assert!(near(dragged(0.96), 0.96));
    }

    // Catches: a wheel notch skipping 100%, and steps falling off the 5% grid.
    #[test]
    fn the_wheel_steps_five_percent_and_stops_at_100() {
        assert!(near(wheel(1.0, 1), 1.05));
        assert!(near(wheel(1.0, -1), 0.95));
        assert!(
            near(wheel(0.95, 2), 1.0),
            "0.95 + 10% crosses 100: stop there"
        );
        assert!(near(wheel(1.1, -3), 1.0));
        assert!(near(wheel(0.91, 1), 0.95), "off the grid: the next step up");
        assert!(
            near(wheel(0.91, -1), 0.9),
            "off the grid: the next step down"
        );
        assert!(near(wheel(1.08, -1), 1.05));
        assert!(near(wheel(1.4, 1), 1.4));
        assert!(near(wheel(0.8, -1), 0.8));
    }

    // Catches: the corner drag jumping between sideways and up-down distance, and an edge
    // drag growing a card by more than the pointer moved.
    #[test]
    fn dragging_follows_the_pointer_without_jumps() {
        // 400 × 300 px at 100%: 40 px to the right is 110%.
        assert!(near(
            drag(1.0, (40.0, 0.0), (400.0, 300.0), false, false),
            1.1
        ));
        // The corner moved along the diagonal (40, 30): the card is 10% bigger.
        assert!(near(
            drag(1.0, (40.0, 30.0), (400.0, 300.0), true, false),
            1.1
        ));
        // Mostly down, a little right: (4, 30) projects to (4·400 + 30·300)·400 / 250000
        // = 16.96 px wider, 104%. Taking the larger of dx, dy would have said 107.5%.
        assert!(near(
            drag(1.0, (4.0, 30.0), (400.0, 300.0), true, false),
            1.04
        ));
        // Starting at 90% (360 × 270 px), 36 px right is +10% of the card: 99%, which snaps.
        assert!(near(
            drag(0.9, (36.0, 0.0), (360.0, 270.0), false, false),
            1.0
        ));
        // A card that grows upwards: only sideways counts.
        assert!(near(
            drag(1.0, (40.0, 300.0), (400.0, 300.0), true, true),
            1.1
        ));
    }

    #[test]
    fn the_badge_reads_whole_percents() {
        assert_eq!(percent(1.0), "100%");
        assert_eq!(percent(0.849), "85%");
    }
}
