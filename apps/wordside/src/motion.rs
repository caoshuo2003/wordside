//! How the card moves: smooth scrolling, the scroll glow, rows that fade and examples that
//! open. Numbers only; no drawing and no Windows calls here.
use std::collections::BTreeSet;

/// One frame at 60 Hz, the rate the prototype's numbers were tuned at.
pub const FRAME: f32 = 1.0 / 60.0;
/// Each frame the scroll covers this share of the distance left.
const GLIDE_SHARE: f32 = 0.18;
/// The glow is never shorter than this, so it stays visible on a long entry.
const MIN_GLOW: f32 = 28.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Edge {
    Top,
    Bottom,
}

/// The senses' scroll. The wheel only moves the target; each frame the position covers
/// 18% of what is left, so a run of wheel notches reads as one smooth movement.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Glide {
    pub pos: f32,
    pub target: f32,
}

impl Glide {
    /// Moves the target by `delta` (positive is down), up to `max`. A push past an end the
    /// target already sits at moves nothing and names that end, for the edge to light up.
    pub fn wheel(&mut self, delta: f32, max: f32) -> Option<Edge> {
        if delta > 0.0 && self.target >= max - 1.0 {
            return Some(Edge::Bottom);
        }
        if delta < 0.0 && self.target <= 1.0 {
            return Some(Edge::Top);
        }
        self.target = (self.target + delta).clamp(0.0, max.max(0.0));
        None
    }

    /// Glides to `to`, as when the keyboard brings a row into view.
    pub fn glide_to(&mut self, to: f32, max: f32) {
        self.target = to.clamp(0.0, max.max(0.0));
    }

    /// Keeps both inside a list that got shorter.
    pub fn clamp(&mut self, max: f32) {
        let max = max.max(0.0);
        self.target = self.target.clamp(0.0, max);
        self.pos = self.pos.clamp(0.0, max);
    }

    /// Advances by `dt` seconds. False once it has arrived.
    pub fn step(&mut self, dt: f32) -> bool {
        let left = self.target - self.pos;
        if left.abs() < 1.0 {
            self.pos = self.target;
            return false;
        }
        // Frame by frame at any rate: what is left shrinks by the same factor per 60th.
        let share = 1.0 - (1.0 - GLIDE_SHARE).powf(dt / FRAME);
        self.pos += left * share;
        true
    }
}

/// The scroll glow's top and length inside a view `view` tall that shows `content` from
/// `top` down. None when it all fits.
pub fn indicator(top: f32, view: f32, content: f32) -> Option<(f32, f32)> {
    if content <= view + 2.0 {
        return None;
    }
    let length = (view * view / content).max(MIN_GLOW);
    Some((top / (content - view) * (view - length), length))
}

/// A value between 0 and 1 that moves to its target at a steady rate: the whole way in
/// `time` seconds, a part of the way in that part of the time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Fade {
    pub value: f32,
    pub target: f32,
}

impl Fade {
    /// Already there: no animation when a card first shows.
    pub const fn at(value: f32) -> Self {
        Self {
            value,
            target: value,
        }
    }

    /// Advances by `dt` seconds. False once it has arrived.
    pub fn step(&mut self, dt: f32, time: f32) -> bool {
        let left = self.target - self.value;
        let reach = dt / time;
        if left.abs() <= reach {
            self.value = self.target;
            return false;
        }
        self.value += reach.copysign(left);
        true
    }
}

/// Starts quickly and settles gently, close to the prototype's cubic-bezier(.2, .8, .2, 1).
pub fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// One sense row: its height with the examples closed, and what they add when open.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Fold {
    pub closed: f32,
    pub examples: f32,
}

/// Each row's top, from `start` down, and the bottom of the last row, with row `i`'s
/// examples `opening[i]` of the way open (0 to 1, before easing; missing counts as shut).
pub fn stack(rows: &[Fold], opening: &[f32], start: f32) -> (Vec<f32>, f32) {
    let mut tops = Vec::with_capacity(rows.len());
    let mut y = start;
    for (index, row) in rows.iter().enumerate() {
        tops.push(y);
        y += row.closed + row.examples * ease_out(opening.get(index).copied().unwrap_or(0.0));
    }
    (tops, y)
}

/// The card's height eases to a new size in this many seconds instead of jumping.
pub const RESIZE_TIME: f32 = 0.26;

/// The card's height on its way from where it was to where the layout now puts it. The
/// layout's height can keep changing on the way (examples opening); the card follows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resize {
    from: f32,
    /// How far along, 0 to 1 before easing.
    done: f32,
}

impl Resize {
    pub const fn from(height: f32) -> Self {
        Self {
            from: height,
            done: 0.0,
        }
    }

    /// The height to show now, for a layout that is `target` tall.
    pub fn at(&self, target: f32) -> f32 {
        self.from + (target - self.from) * ease_out(self.done)
    }

    /// Advances by `dt` seconds. False once it has arrived.
    pub fn step(&mut self, dt: f32) -> bool {
        self.done = (self.done + dt / RESIZE_TIME).min(1.0);
        self.done < 1.0
    }
}

/// Examples open or close in this many seconds.
const OPEN_TIME: f32 = 0.3;
/// A row's highlight comes and goes in this long.
const TINT_TIME: f32 = 0.15;
/// The other rows dim in this long while one is highlighted.
const DIM_TIME: f32 = 0.2;
/// The glow stays bright this long after the list last scrolled, then fades in `GLOW_TIME`.
const GLOW_HOLD: f32 = 0.9;
const GLOW_TIME: f32 = 0.6;
/// The edge lights up in `EDGE_IN`, stays until `EDGE_HOLD` after the push, fades in `EDGE_OUT`.
const EDGE_IN: f32 = 0.18;
const EDGE_HOLD: f32 = 0.65;
const EDGE_OUT: f32 = 0.6;

/// Everything on the card that moves, per sense row and for the list as a whole.
#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    pub glide: Glide,
    /// How far each row's examples are open, 0 to 1 before easing.
    pub opening: Vec<Fade>,
    /// Each row's highlight.
    pub tint: Vec<Fade>,
    /// How far each row is dimmed because another is highlighted.
    pub dim: Vec<Fade>,
    /// The glow's brightness: 0 is resting, 1 just after scrolling.
    pub glow: Fade,
    since_scroll: f32,
    /// The edge being lit, how bright, and how long since the push.
    pub edge: Option<(Edge, Fade, f32)>,
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            glide: Glide::default(),
            opening: Vec::new(),
            tint: Vec::new(),
            dim: Vec::new(),
            glow: Fade::default(),
            since_scroll: f32::INFINITY,
            edge: None,
        }
    }
}

impl Scene {
    /// A new card or another part of speech: `count` rows at the top, examples already as
    /// `open` says, nothing highlighted and nothing moving.
    pub fn reset(&mut self, count: usize, open: &BTreeSet<usize>) {
        *self = Self {
            opening: (0..count)
                .map(|index| Fade::at(if open.contains(&index) { 1.0 } else { 0.0 }))
                .collect(),
            tint: vec![Fade::default(); count],
            dim: vec![Fade::default(); count],
            ..Self::default()
        };
    }

    /// What the rows should move to: `active` highlighted, the others dimmed, `open` open.
    pub fn aim(&mut self, active: Option<usize>, open: &BTreeSet<usize>) {
        let flag = |on: bool| if on { 1.0 } else { 0.0 };
        for (index, fade) in self.opening.iter_mut().enumerate() {
            fade.target = flag(open.contains(&index));
        }
        for (index, fade) in self.tint.iter_mut().enumerate() {
            fade.target = flag(active == Some(index));
        }
        for (index, fade) in self.dim.iter_mut().enumerate() {
            fade.target = flag(active.is_some_and(|at| at != index));
        }
    }

    /// A wheel turn over the senses. At an end it lights that edge instead.
    pub fn wheel(&mut self, delta: f32, max: f32) {
        match self.glide.wheel(delta, max) {
            None => self.scrolled(),
            Some(edge) => {
                // The same edge again starts its hold over from where its light is now.
                let value = match self.edge {
                    Some((lit, fade, _)) if lit == edge => fade.value,
                    _ => 0.0,
                };
                self.edge = Some((edge, Fade { value, target: 1.0 }, 0.0));
            }
        }
    }

    /// The glide moved for another reason (the keyboard brought a row into view).
    pub fn scrolled(&mut self) {
        self.since_scroll = 0.0;
    }

    /// Advances by `dt` seconds. False once nothing moves.
    pub fn step(&mut self, dt: f32) -> bool {
        let mut moving = self.glide.step(dt);
        for (fades, time) in [
            (&mut self.opening, OPEN_TIME),
            (&mut self.tint, TINT_TIME),
            (&mut self.dim, DIM_TIME),
        ] {
            for fade in fades.iter_mut() {
                moving |= fade.step(dt, time);
            }
        }
        self.since_scroll += dt;
        let bright = self.since_scroll < GLOW_HOLD;
        self.glow.target = if bright { 1.0 } else { 0.0 };
        moving |= self.glow.step(dt, GLOW_TIME) | bright;
        if let Some((edge, mut fade, held)) = self.edge {
            let held = held + dt;
            let lit = held < EDGE_HOLD;
            fade.target = if lit { 1.0 } else { 0.0 };
            fade.step(dt, if lit { EDGE_IN } else { EDGE_OUT });
            self.edge = (lit || fade.value > 0.0).then_some((edge, fade, held));
            moving |= self.edge.is_some();
        }
        moving
    }

    /// The rows' opening, as `stack` takes it.
    pub fn opening(&self) -> Vec<f32> {
        self.opening.iter().map(|fade| fade.value).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn each_frame_covers_eighteen_percent_of_what_is_left() {
        let mut glide = Glide::default();
        assert_eq!(glide.wheel(100.0, 500.0), None);
        assert_eq!(
            (glide.pos, glide.target),
            (0.0, 100.0),
            "the wheel moves only the target"
        );
        assert!(glide.step(FRAME));
        assert!(close(glide.pos, 18.0), "{}", glide.pos);
        assert!(glide.step(FRAME));
        // 18 + 82 × 0.18
        assert!(close(glide.pos, 32.76), "{}", glide.pos);
        // Two frames' time at once lands where two frames would.
        let mut twice = Glide {
            pos: 0.0,
            target: 100.0,
        };
        twice.step(FRAME * 2.0);
        assert!(close(twice.pos, 32.76), "{}", twice.pos);
    }

    #[test]
    fn a_glide_snaps_home_once_less_than_a_pixel_is_left() {
        let mut glide = Glide {
            pos: 99.5,
            target: 100.0,
        };
        assert!(!glide.step(FRAME));
        assert_eq!(glide.pos, 100.0);
        assert!(!glide.step(FRAME), "nothing left to do");
    }

    #[test]
    fn notches_add_up_and_stop_at_the_ends() {
        let mut glide = Glide::default();
        glide.wheel(48.0, 120.0);
        glide.wheel(48.0, 120.0);
        assert_eq!(
            glide.target, 96.0,
            "the second notch adds to the first, not to the position"
        );
        glide.wheel(48.0, 120.0);
        assert_eq!(glide.target, 120.0, "never past the end");
        glide.wheel(-500.0, 120.0);
        assert_eq!(glide.target, 0.0);
    }

    #[test]
    fn pushing_at_an_end_lights_that_edge_and_moves_nothing() {
        let mut glide = Glide::default();
        assert_eq!(glide.wheel(-48.0, 300.0), Some(Edge::Top));
        assert_eq!(glide.target, 0.0);
        glide.wheel(500.0, 300.0);
        assert_eq!(glide.target, 300.0);
        assert_eq!(glide.wheel(48.0, 300.0), Some(Edge::Bottom));
        assert_eq!(glide.target, 300.0);
        // Still gliding there counts as there: the target is what the wheel sees.
        assert_eq!(glide.pos, 0.0);
        // Nothing to scroll: both ends at once.
        let mut short = Glide::default();
        assert_eq!(short.wheel(48.0, 0.0), Some(Edge::Bottom));
        assert_eq!(short.wheel(-48.0, 0.0), Some(Edge::Top));
    }

    #[test]
    fn shorter_lists_and_the_keyboard_keep_the_glide_inside() {
        let mut glide = Glide {
            pos: 40.0,
            target: 200.0,
        };
        glide.clamp(100.0);
        assert_eq!((glide.pos, glide.target), (40.0, 100.0));
        glide.clamp(30.0);
        assert_eq!((glide.pos, glide.target), (30.0, 30.0));
        glide.glide_to(500.0, 250.0);
        assert_eq!(
            (glide.pos, glide.target),
            (30.0, 250.0),
            "the keyboard glides too: only the target moves"
        );
    }

    #[test]
    fn the_glow_is_as_long_as_the_view_is_of_the_whole() {
        assert_eq!(indicator(0.0, 300.0, 300.0), None, "all of it fits");
        assert_eq!(
            indicator(0.0, 300.0, 301.0),
            None,
            "a pixel or two over is not worth a glow"
        );
        // Half of it shows: half the view long, from the top to the bottom.
        assert_eq!(indicator(0.0, 300.0, 600.0), Some((0.0, 150.0)));
        assert_eq!(indicator(150.0, 300.0, 600.0), Some((75.0, 150.0)));
        assert_eq!(indicator(300.0, 300.0, 600.0), Some((150.0, 150.0)));
        // Very long: never shorter than 28, and still ends at the bottom.
        assert_eq!(indicator(0.0, 300.0, 9000.0), Some((0.0, 28.0)));
        assert_eq!(indicator(8700.0, 300.0, 9000.0), Some((272.0, 28.0)));
    }

    #[test]
    fn a_fade_moves_at_a_steady_rate_and_stops_on_its_target() {
        let mut fade = Fade::at(0.0);
        assert!(!fade.step(0.1, 0.3), "already there");
        fade.target = 1.0;
        assert!(fade.step(0.1, 0.4));
        assert!(close(fade.value, 0.25));
        assert!(fade.step(0.2, 0.4));
        assert!(close(fade.value, 0.75));
        assert!(!fade.step(0.2, 0.4), "arrives without overshooting");
        assert_eq!(fade.value, 1.0);
        fade.target = 0.0;
        fade.step(0.1, 0.2);
        assert!(close(fade.value, 0.5), "back down at the same rate");
    }

    #[test]
    fn easing_starts_fast_and_lands_on_the_ends() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert!(close(ease_out(0.5), 0.875));
        assert_eq!(ease_out(-1.0), 0.0);
        assert_eq!(ease_out(2.0), 1.0);
    }

    #[test]
    fn rows_stack_with_their_examples_part_way_open() {
        let rows = [
            Fold {
                closed: 40.0,
                examples: 30.0,
            },
            Fold {
                closed: 50.0,
                examples: 0.0,
            },
            Fold {
                closed: 30.0,
                examples: 20.0,
            },
        ];
        let (tops, end) = stack(&rows, &[1.0, 0.0, 0.5], 2.0);
        // 2; 2 + 40 + 30; 72 + 50; 122 + 30 + 20 × ease_out(0.5)
        assert_eq!(tops, [2.0, 72.0, 122.0]);
        assert!(close(end, 169.5), "{end}");
        let (tops, end) = stack(&rows, &[], 0.0);
        assert_eq!(tops, [0.0, 40.0, 90.0], "missing progress counts as shut");
        assert_eq!(end, 120.0);
        assert_eq!(stack(&[], &[], 2.0), (Vec::new(), 2.0));
    }

    fn settle(scene: &mut Scene) -> usize {
        let mut frames = 0;
        while scene.step(FRAME) {
            frames += 1;
            assert!(frames < 1000, "never settles");
        }
        frames
    }

    #[test]
    fn a_new_card_starts_still_with_its_examples_already_open() {
        let mut scene = Scene {
            glide: Glide {
                pos: 80.0,
                target: 120.0,
            },
            ..Scene::default()
        };
        scene.reset(3, &BTreeSet::from([0]));
        assert_eq!(
            scene.opening(),
            [1.0, 0.0, 0.0],
            "no opening animation on arrival"
        );
        assert_eq!(scene.glide, Glide::default(), "back at the top");
        assert_eq!(scene.tint.len(), 3);
        assert!(!scene.step(FRAME), "nothing to animate");
    }

    #[test]
    fn highlighting_one_row_dims_the_others_until_the_mouse_leaves() {
        let mut scene = Scene::default();
        let open = BTreeSet::from([0]);
        scene.reset(3, &open);
        scene.aim(Some(1), &open);
        settle(&mut scene);
        let values = |fades: &[Fade]| fades.iter().map(|f| f.value).collect::<Vec<_>>();
        assert_eq!(values(&scene.tint), [0.0, 1.0, 0.0]);
        assert_eq!(values(&scene.dim), [1.0, 0.0, 1.0]);
        scene.aim(None, &open);
        settle(&mut scene);
        assert_eq!(values(&scene.tint), [0.0, 0.0, 0.0]);
        assert_eq!(
            values(&scene.dim),
            [0.0, 0.0, 0.0],
            "nothing dimmed with nothing highlighted"
        );
    }

    #[test]
    fn examples_take_three_tenths_of_a_second_to_open() {
        let mut scene = Scene::default();
        scene.reset(2, &BTreeSet::from([0]));
        scene.aim(None, &BTreeSet::from([0, 1]));
        assert!(scene.step(0.15));
        assert!(close(scene.opening()[1], 0.5));
        let frames = settle(&mut scene);
        assert!((8..=10).contains(&frames), "{frames}");
        assert_eq!(scene.opening(), [1.0, 1.0]);
    }

    #[test]
    fn the_glow_brightens_on_scrolling_and_rests_after_a_while() {
        let mut scene = Scene::default();
        scene.reset(1, &BTreeSet::new());
        scene.wheel(100.0, 400.0);
        assert_eq!(scene.glide.target, 100.0);
        scene.step(0.3);
        assert!(close(scene.glow.value, 0.5));
        scene.step(0.3);
        assert_eq!(scene.glow.value, 1.0);
        // Still bright until 0.9 s after the turn, then 0.6 s to fade.
        scene.step(0.29);
        assert_eq!(scene.glow.value, 1.0);
        settle(&mut scene);
        assert_eq!(scene.glow.value, 0.0);
        scene.glide = Glide::default();
        scene.scrolled();
        scene.step(0.3);
        assert!(
            scene.glow.value > 0.0,
            "the keyboard's scrolling counts too"
        );
    }

    #[test]
    fn pushing_past_an_end_lights_it_then_lets_it_fade() {
        let mut scene = Scene::default();
        scene.reset(1, &BTreeSet::new());
        scene.wheel(-100.0, 400.0);
        assert_eq!(scene.glide.target, 0.0, "nothing moves");
        assert_eq!(scene.glow.target, 0.0, "the glow stays at rest");
        assert!(matches!(scene.edge, Some((Edge::Top, _, _))));
        scene.step(0.18);
        assert_eq!(scene.edge.unwrap().1.value, 1.0, "fully lit after 0.18 s");
        scene.step(0.46);
        assert_eq!(scene.edge.unwrap().1.value, 1.0, "held until 0.65 s");
        scene.step(0.3);
        assert!(scene.edge.is_some_and(|(_, fade, _)| fade.value < 1.0));
        settle(&mut scene);
        assert_eq!(scene.edge, None, "gone once dark");
        // Another push while lit starts it over.
        scene.wheel(100.0, 0.0);
        scene.step(0.5);
        scene.wheel(100.0, 0.0);
        scene.step(0.5);
        assert_eq!(scene.edge.unwrap().1.value, 1.0);
        assert!(matches!(scene.edge, Some((Edge::Bottom, _, _))));
    }
    // Catches a resize that jumps, eases linearly, loses a moving target or never ends.
    #[test]
    fn the_card_eases_from_its_old_height_to_the_new() {
        let mut resize = Resize::from(100.0);
        assert_eq!(
            resize.at(200.0),
            100.0,
            "nothing moves before the first frame"
        );
        assert!(resize.step(RESIZE_TIME / 2.0));
        // Halfway in time is 1 - 0.5³ = 87.5% of the way: 100 + 100 × 0.875.
        assert!(close(resize.at(200.0), 187.5), "{}", resize.at(200.0));
        assert!(!resize.step(RESIZE_TIME / 2.0), "done once the time is up");
        assert_eq!(resize.at(200.0), 200.0);
    }

    #[test]
    fn a_height_that_changes_on_the_way_is_followed() {
        let mut resize = Resize::from(100.0);
        resize.step(RESIZE_TIME / 2.0);
        // The examples went on opening meanwhile: 100 + (300 − 100) × 0.875.
        assert!(close(resize.at(300.0), 275.0), "{}", resize.at(300.0));
    }

    #[test]
    fn shrinking_eases_the_same_way() {
        let mut resize = Resize::from(300.0);
        resize.step(RESIZE_TIME / 4.0);
        // A quarter of the time: 1 − 0.75³ = 0.578125; 300 − 180 × 0.578125.
        assert!(close(resize.at(120.0), 195.9375), "{}", resize.at(120.0));
    }
}
