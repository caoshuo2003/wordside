//! What is behind the card, from the screen's pixels just before it shows (PRD 2.4 “外观”,
//! “玻璃质感”): whether the card is dark or light, where its fill thickens over a background
//! of the opposite tone, where a vivid colour glows through, and the scroll glow's colour.
//! Pure: pixels in, colours out. Only these averages are kept, in memory.

/// A colour as red, green and blue, 0–255.
pub type Rgb = [u8; 3];

/// A cell's side in device-independent pixels at the card's size: about the prototype's
/// eight cells across a card.
pub const CELL: f32 = 48.0;
/// Darker than this on average, the card is dark; lighter than `LIGHT_FROM`, light;
/// between the two it can't tell (half white, half black) and follows the system.
const DARK_BELOW: f32 = 0.4;
const LIGHT_FROM: f32 = 0.6;
/// The prototype's `tintCells`: how far a cell's tone has to go before the fill is
/// thickened all the way, and how much of the card's fill is laid on then.
const SPAN: f32 = 0.45;
const THICKEN: f32 = 0.78;
/// A cell glows through when it is this saturated and this bright.
const VIVID: f32 = 0.3;
const VIVID_LIGHT: f32 = 0.12;
/// The glow's strength per unit of saturation, and its most.
const GLOW_PER_SAT: f32 = 0.34;
const GLOW_MOST: f32 = 0.3;
/// The glow's colour: lifted towards white on a light card, towards black on a dark one.
const LIFT_LIGHT: f32 = 0.45;
const LIFT_DARK: f32 = 0.15;
/// The scroll glow takes the scene's colour once this share of cells is vivid.
const SCENE_SHARE: f32 = 1.0 / 8.0;
const SCENE_SAT: f32 = 0.45;
/// The scroll glow's brightness: the same as the fixed colours it replaces.
const SCENE_VALUE_DARK: f32 = 0.78;
const SCENE_VALUE_LIGHT: f32 = 0.55;

/// The cells' average colours, a grid laid over the screen from (`left`, `top`) in screen
/// pixels, `cell` pixels to a side; the last row and column may cover less.
#[derive(Debug, Clone, PartialEq)]
pub struct Backdrop {
    pub left: i32,
    pub top: i32,
    pub cell: i32,
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Rgb>,
}

impl Backdrop {
    /// Averages `pixels` (rows from the top, each 0x00RRGGBB as a 32-bit DIB holds them),
    /// `width` by `height`, taken at (`left`, `top`) on the screen, in cells of `cell` pixels.
    pub fn average(
        pixels: &[u32],
        width: usize,
        height: usize,
        left: i32,
        top: i32,
        cell: i32,
    ) -> Self {
        let side = cell.max(1) as usize;
        let (cols, rows) = (width.div_ceil(side), height.div_ceil(side));
        let mut sums = vec![[0u64; 4]; cols * rows];
        for (y, line) in pixels.chunks_exact(width.max(1)).take(height).enumerate() {
            let row = y / side * cols;
            for (x, &pixel) in line.iter().enumerate() {
                let sum = &mut sums[row + x / side];
                sum[0] += (pixel >> 16 & 0xff) as u64;
                sum[1] += (pixel >> 8 & 0xff) as u64;
                sum[2] += (pixel & 0xff) as u64;
                sum[3] += 1;
            }
        }
        let cells = sums
            .iter()
            .map(|&[r, g, b, n]| {
                let n = n.max(1);
                let mean = |sum: u64| ((sum + n / 2) / n) as u8;
                [mean(r), mean(g), mean(b)]
            })
            .collect();
        Self {
            left,
            top,
            cell: side as i32,
            cols,
            rows,
            cells,
        }
    }

    /// The cells that a screen rectangle (left, top, right, bottom) overlaps.
    pub fn under(&self, rect: (i32, i32, i32, i32)) -> Vec<Rgb> {
        let (left, top, right, bottom) = rect;
        let span = |from: i32, to: i32, origin: i32, count: usize| {
            let first = (from - origin).div_euclid(self.cell).max(0);
            let last = (to - 1 - origin)
                .div_euclid(self.cell)
                .min(count as i32 - 1);
            first..=last
        };
        let mut cells = Vec::new();
        if right <= left || bottom <= top {
            return cells;
        }
        for row in span(top, bottom, self.top, self.rows) {
            for col in span(left, right, self.left, self.cols) {
                cells.push(self.cells[row as usize * self.cols + col as usize]);
            }
        }
        cells
    }
}

/// How light a colour looks, 0 black to 1 white.
pub fn luma(rgb: Rgb) -> f32 {
    (0.2126 * rgb[0] as f32 + 0.7152 * rgb[1] as f32 + 0.0722 * rgb[2] as f32) / 255.0
}

/// How saturated a colour is, 0 grey to 1 pure: (largest − smallest) / largest.
pub fn saturation(rgb: Rgb) -> f32 {
    let (most, least) = (rgb.iter().max().copied(), rgb.iter().min().copied());
    match (most, least) {
        (Some(most), Some(least)) if most > 0 => (most - least) as f32 / most as f32,
        _ => 0.0,
    }
}

/// Whether the card goes dark over these cells: None when it can't tell (no cells, or a
/// middling average such as half white, half black), so it follows the system.
pub fn dark(cells: &[Rgb]) -> Option<bool> {
    if cells.is_empty() {
        return None;
    }
    let mean = cells.iter().map(|&rgb| luma(rgb)).sum::<f32>() / cells.len() as f32;
    if mean < DARK_BELOW {
        Some(true)
    } else if mean > LIGHT_FROM {
        Some(false)
    } else {
        None
    }
}

fn vivid(rgb: Rgb) -> bool {
    saturation(rgb) > VIVID && luma(rgb) > VIVID_LIGHT
}

fn channels(colour: u32) -> [f32; 3] {
    [
        (colour >> 16 & 0xff) as f32 / 255.0,
        (colour >> 8 & 0xff) as f32 / 255.0,
        (colour & 0xff) as f32 / 255.0,
    ]
}

/// What the card lays over its glass where this cell is behind it: its own fill (`fill`,
/// 0xRRGGBB) thickened where the cell is the card's opposite, and the cell's colour glowing
/// through where it is vivid. Premultiplied red, green, blue and alpha, 0–1.
pub fn layer(rgb: Rgb, dark: bool, fill: u32) -> [f32; 4] {
    let tone = luma(rgb);
    let need = if dark {
        (tone - DARK_BELOW) / SPAN
    } else {
        (LIGHT_FROM - tone) / SPAN
    };
    let thick = need.clamp(0.0, 1.0) * THICKEN;
    let fill = channels(fill);
    let mut out = [fill[0] * thick, fill[1] * thick, fill[2] * thick, thick];
    if vivid(rgb) {
        let glow = (saturation(rgb) * GLOW_PER_SAT).min(GLOW_MOST);
        let (towards, lift) = if dark {
            (0.0, LIFT_DARK)
        } else {
            (255.0, LIFT_LIGHT)
        };
        let lifted = rgb.map(|value| {
            let value = value as f32;
            (value + (towards - value) * lift).round() / 255.0
        });
        // The glow over the thickened fill.
        for (channel, value) in out.iter_mut().zip(lifted) {
            *channel = value * glow + *channel * (1.0 - glow);
        }
        out[3] = glow + thick * (1.0 - glow);
    }
    out
}

/// Hue in degrees, 0–360.
fn hue(rgb: Rgb) -> f32 {
    let [r, g, b] = rgb.map(|value| value as f32);
    let most = r.max(g).max(b);
    let range = most - r.min(g).min(b);
    if range == 0.0 {
        return 0.0;
    }
    let sector = if most == r {
        (g - b) / range
    } else if most == g {
        (b - r) / range + 2.0
    } else {
        (r - g) / range + 4.0
    };
    (sector * 60.0).rem_euclid(360.0)
}

/// 0xRRGGBB from hue (degrees), saturation and value (0–1).
fn from_hsv(hue: f32, saturation: f32, value: f32) -> u32 {
    let channel = |n: f32| {
        let k = (n + hue / 60.0).rem_euclid(6.0);
        let v = value - value * saturation * k.min(4.0 - k).clamp(0.0, 1.0);
        (v * 255.0).round() as u32
    };
    channel(5.0) << 16 | channel(3.0) << 8 | channel(1.0)
}

/// The scroll glow's colour (0xRRGGBB) for a card over these cells: the scene's colour,
/// muted, when enough of it is vivid; None to keep the fixed one.
pub fn scene_glow(cells: &[Rgb], dark: bool) -> Option<u32> {
    let vivid = cells
        .iter()
        .copied()
        .filter(|&rgb| vivid(rgb))
        .collect::<Vec<_>>();
    if vivid.is_empty() || (vivid.len() as f32) < cells.len() as f32 * SCENE_SHARE {
        return None;
    }
    // Around the circle, so 350° and 10° make red, weighted by how saturated each is.
    let (mut x, mut y, mut weight) = (0.0, 0.0, 0.0);
    for &rgb in &vivid {
        let (angle, sat) = (hue(rgb).to_radians(), saturation(rgb));
        x += angle.cos() * sat;
        y += angle.sin() * sat;
        weight += sat;
    }
    let hue = y.atan2(x).to_degrees().rem_euclid(360.0);
    let sat = (weight / vivid.len() as f32).min(SCENE_SAT);
    let value = if dark {
        SCENE_VALUE_DARK
    } else {
        SCENE_VALUE_LIGHT
    };
    Some(from_hsv(hue, sat, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: Rgb = [255, 255, 255];
    const BLACK: Rgb = [0, 0, 0];
    const RED: Rgb = [255, 0, 0];
    const LIGHT_FILL: u32 = 0xfafbfc;
    const DARK_FILL: u32 = 0x161a22;

    fn px(rgb: Rgb) -> u32 {
        (rgb[0] as u32) << 16 | (rgb[1] as u32) << 8 | rgb[2] as u32
    }

    fn close(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.002)
    }

    // Catches: cells averaged over the wrong pixels (a row or column off, the last partial
    // cell dropped or padded with black), or the channels swapped.
    #[test]
    fn cells_average_their_own_pixels_and_the_last_ones_cover_less() {
        // 3 × 2 pixels in cells of 2: a full cell on the left, a half one on the right.
        let pixels = [
            px([255, 0, 0]),
            px([0, 0, 0]),
            px([10, 20, 30]),
            px([0, 0, 0]),
            px([255, 255, 255]),
            px([30, 40, 50]),
        ];
        let backdrop = Backdrop::average(&pixels, 3, 2, -1920, 40, 2);
        assert_eq!((backdrop.cols, backdrop.rows), (2, 1));
        // Red: (255 + 0 + 0 + 255) / 4 = 127.5, rounded up; green and blue 255 / 4 = 63.75.
        assert_eq!(backdrop.cells, vec![[128, 64, 64], [20, 30, 40]]);
        assert_eq!((backdrop.left, backdrop.top, backdrop.cell), (-1920, 40, 2));
    }

    // Catches: the card judged by cells it doesn't cover, or edge cells it only touches
    // left out; rectangles off the grid finding cells, also at negative coordinates.
    #[test]
    fn under_finds_the_cells_a_rectangle_overlaps() {
        let backdrop = Backdrop {
            left: 100,
            top: 200,
            cell: 10,
            cols: 3,
            rows: 2,
            cells: vec![[0; 3], [1; 3], [2; 3], [3; 3], [4; 3], [5; 3]],
        };
        assert_eq!(backdrop.under((100, 200, 130, 220)).len(), 6, "all of it");
        assert_eq!(
            backdrop.under((115, 205, 125, 215)),
            vec![[1; 3], [2; 3], [4; 3], [5; 3]]
        );
        assert_eq!(
            backdrop.under((90, 190, 101, 201)),
            vec![[0; 3]],
            "clipped to the grid"
        );
        assert_eq!(
            backdrop.under((130, 200, 140, 220)),
            Vec::<Rgb>::new(),
            "just right of it"
        );
        // A monitor left of the main one: rounding towards zero would find the first cell
        // for a rectangle that ends just left of the grid.
        let left_monitor = Backdrop {
            left: -1920,
            top: -40,
            cell: 10,
            ..backdrop
        };
        assert_eq!(
            left_monitor.under((-1929, -40, -1921, -30)),
            Vec::<Rgb>::new()
        );
        assert_eq!(left_monitor.under((-1905, -35, -1901, -31)), vec![[1; 3]]);
    }

    // Catches: brightness weighted the wrong way round (blue as bright as green), or
    // saturation taken as HSL's rather than the prototype's (max − min) / max.
    #[test]
    fn luma_and_saturation_follow_the_prototype() {
        assert_eq!(luma(WHITE), 1.0);
        assert_eq!(luma(BLACK), 0.0);
        assert!((luma(RED) - 0.2126).abs() < 1e-4);
        assert!((luma([0, 255, 0]) - 0.7152).abs() < 1e-4);
        assert_eq!(saturation(RED), 1.0);
        assert_eq!(saturation(BLACK), 0.0, "no colour, not a division by zero");
        assert!((saturation([200, 180, 180]) - 0.1).abs() < 1e-4);
    }

    // Catches: the card's tone flipped, or forced one way where it can't tell; a card half
    // over white and half over black must follow the system, its fill thickening where it
    // needs to.
    #[test]
    fn the_card_goes_dark_over_dark_light_over_light_and_follows_the_system_between() {
        assert_eq!(dark(&[WHITE; 4]), Some(false), "all white");
        assert_eq!(dark(&[BLACK; 4]), Some(true), "all black");
        assert_eq!(
            dark(&[WHITE, BLACK, WHITE, BLACK]),
            None,
            "left white, right black"
        );
        assert_eq!(dark(&[[128; 3]; 4]), None, "middling grey: 0.502");
        assert_eq!(dark(&[[90; 3]; 4]), Some(true), "dim grey: 0.353");
        assert_eq!(dark(&[[170; 3]; 4]), Some(false), "light grey: 0.667");
        assert_eq!(dark(&[RED; 4]), Some(true), "pure red is dark: 0.213");
        assert_eq!(dark(&[]), None, "nothing captured");
    }

    // Catches: the fill thickened over the card's own tone (a grey film over white) or not
    // over its opposite (black showing through a light card), the 78% lost, or a dark card
    // thickening with the light card's colour.
    #[test]
    fn the_fill_thickens_only_over_the_opposite_tone() {
        let (r, g, b) = (250.0 / 255.0, 251.0 / 255.0, 252.0 / 255.0);
        let all = 0.78;
        assert!(close(
            layer(BLACK, false, LIGHT_FILL),
            [r * all, g * all, b * all, all]
        ));
        assert_eq!(layer(WHITE, false, LIGHT_FILL), [0.0; 4]);
        let (r, g, b) = (
            0x16 as f32 / 255.0,
            0x1a as f32 / 255.0,
            0x22 as f32 / 255.0,
        );
        assert!(close(
            layer(WHITE, true, DARK_FILL),
            [r * all, g * all, b * all, all]
        ));
        assert_eq!(layer(BLACK, true, DARK_FILL), [0.0; 4]);
        // Mid grey under a light card: (0.6 − 128/255) / 0.45 = 0.2178, × 0.78 = 0.1699.
        let grey = layer([128; 3], false, LIGHT_FILL);
        assert!((grey[3] - 0.1699).abs() < 0.002, "{grey:?}");
    }

    // Catches: vivid colour not glowing through, dim or greyish colour glowing, the glow
    // uncapped, or its colour not lifted.
    #[test]
    fn a_vivid_cell_glows_through_lifted() {
        // Red under a light card: thickened (0.6 − 0.2126) / 0.45 × 0.78 = 0.6715, then a
        // glow of min(0.3, 1 × 0.34) = 0.3 in red lifted 45% to white: (255, 115, 115).
        let (a1, a2) = (0.6715, 0.3);
        let fill = [250.0 / 255.0, 251.0 / 255.0, 252.0 / 255.0];
        let glow = [1.0, 115.0 / 255.0, 115.0 / 255.0];
        let expected = [
            glow[0] * a2 + fill[0] * a1 * (1.0 - a2),
            glow[1] * a2 + fill[1] * a1 * (1.0 - a2),
            glow[2] * a2 + fill[2] * a1 * (1.0 - a2),
            a2 + a1 * (1.0 - a2),
        ];
        let red = layer(RED, false, LIGHT_FILL);
        assert!(close(red, expected), "{red:?} vs {expected:?}");
        // Under a dark card red needs no thickening (0.2126 < 0.4); it glows 15% darker:
        // (217, 0, 0) at 0.3.
        let red = layer(RED, true, DARK_FILL);
        assert!(close(red, [217.0 / 255.0 * 0.3, 0.0, 0.0, 0.3]), "{red:?}");
        // Too dim to glow: luma 0.017. Too grey: saturation 0.1.
        let dim = layer([20, 0, 0], true, DARK_FILL);
        assert_eq!(dim, [0.0; 4]);
        // (Both light enough that a light card needs no thickening either.)
        assert_eq!(layer([200, 180, 180], false, LIGHT_FILL), [0.0; 4]);
    }

    // Catches: the scroll glow taking a colour from a mostly grey scene, losing the hue, or
    // left as bright as the scene (not muted).
    #[test]
    fn the_scroll_glow_takes_the_scene_colour_muted() {
        // Red: hue 0, saturation capped at 0.45, value 0.78 on a dark card:
        // (0.78 × 255, 0.78 × 0.55 × 255, the same) = (199, 109, 109).
        assert_eq!(scene_glow(&[RED; 8], true), Some(0xc76d6d));
        // On a light card at value 0.55: (140, 77, 77).
        assert_eq!(scene_glow(&[RED; 8], false), Some(0x8c4d4d));
        // Half red, half white: still red.
        assert_eq!(scene_glow(&[RED, WHITE, RED, WHITE], true), Some(0xc76d6d));
        // Green (hue 120): (109, 199, 109). Pure blue is too dark to count (luma 0.07).
        assert_eq!(scene_glow(&[[0, 255, 0]; 3], true), Some(0x6dc76d));
        assert_eq!(scene_glow(&[[0, 0, 255]; 3], true), None);
        // One vivid cell in ten: too little, the fixed colour stays.
        let mut cells = [WHITE; 10];
        cells[0] = RED;
        assert_eq!(scene_glow(&cells, true), None);
        assert_eq!(scene_glow(&[[128; 3]; 4], true), None, "grey");
        assert_eq!(scene_glow(&[], false), None);
    }

    // Catches: hues averaged as plain numbers, so red at 350° and red at 10° make cyan.
    #[test]
    fn the_scroll_glow_averages_hues_around_the_circle() {
        // Hue 350 (255, 0, 43) and hue 10 (255, 43, 0): around 0, red.
        let glow = scene_glow(&[[255, 0, 43], [255, 43, 0]], true).unwrap();
        let (r, g, b) = (glow >> 16, glow >> 8 & 0xff, glow & 0xff);
        assert!(r == 199 && g.abs_diff(b) <= 1, "{glow:06x}");
    }
}
