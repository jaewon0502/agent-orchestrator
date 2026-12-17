//! Nuri, the armillary sphere. The caller supplies the clock and owns the background.
use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};
use std::f64::consts::TAU;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mood {
    Working,
    Turn,
    Merged,
    Rest,
}

#[derive(Clone, Copy, Debug)]
pub struct Nuri {
    pub mood: Mood,
    /// Elapsed tenths of a second. Use zero for a still frame.
    pub tick: u64,
}

const WHITE: Color = Color::from_u32(0xf4f6f9);
const GOLD: Color = Color::from_u32(0xffd75f);
const ASLEEP: Color = Color::from_u32(0x8391a7);
const INK: Color = Color::from_u32(0x151b2a);
const STEEL: Color = Color::from_u32(0x98aac2);
const SHADE: Color = Color::from_u32(0x67778e);
const BRASS: Color = Color::from_u32(0xffd6a2);
const BRONZE: Color = Color::from_u32(0xa46d4e);
const RINGS: [Color; 3] = [
    Color::from_u32(0xe08a62),
    Color::from_u32(0xd5b8ff),
    Color::from_u32(0x4c8df6),
];

// One stack buffer covers the largest 44 x 48 sprite. Reset means transparent.
type Pixels = [[Color; 44]; 48];

fn dim(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) => Color::Rgb(r / 2 + 6, g / 2 + 8, b / 2 + 12),
        other => other,
    }
}

impl Mood {
    fn shadow(self) -> Color {
        Color::from_u32(match self {
            Self::Rest => 0x545f75,
            Self::Turn => 0xebad43,
            _ => 0xc0cce2,
        })
    }

    fn cheek(self) -> Color {
        if self == Self::Turn {
            Color::from_u32(0xed8261)
        } else {
            Color::from_u32(0xee9cb3)
        }
    }

    fn face(self) -> Color {
        match self {
            Self::Working | Self::Merged => WHITE,
            Self::Turn => GOLD,
            Self::Rest => ASLEEP,
        }
    }
}

impl Widget for Nuri {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return;
        }
        let mut pixels = [[Color::Reset; 44]; 48];
        let (w, h) = match (area.width, area.height) {
            (44.., 24..) => {
                self.sphere(&mut pixels, 22, 20, 19);
                (44, 24)
            }
            (28.., 15..) => {
                self.sphere(&mut pixels, 14, 13, 12);
                (28, 15)
            }
            (12.., 6..) => {
                self.compact(&mut pixels);
                (12, 6)
            }
            _ => {
                let symbol = match self.mood {
                    Mood::Working => "o",
                    Mood::Turn => "?",
                    Mood::Merged => "*",
                    Mood::Rest => "z",
                };
                let pos = (area.x + area.width / 2, area.y + area.height / 2);
                buf[pos].set_symbol(symbol).set_fg(self.mood.face());
                return;
            }
        };
        let left = area.x + (area.width - w) / 2;
        let top = area.y + (area.height - h) / 2;
        for y in 0..h {
            for x in 0..w {
                let row = usize::from(y) * 2;
                let col = usize::from(x);
                let cell = &mut buf[(left + x, top + y)];
                let (symbol, fg, bg) = match (pixels[row][col], pixels[row + 1][col]) {
                    (Color::Reset, Color::Reset) => continue,
                    (Color::Reset, bottom) => ("▄", bottom, cell.bg),
                    (upper, Color::Reset) => ("▀", upper, cell.bg),
                    (upper, bottom) => ("▀", upper, bottom),
                };
                cell.reset();
                cell.set_symbol(symbol).set_fg(fg).set_bg(bg);
            }
        }
    }
}

impl Nuri {
    fn pulse(self) -> bool {
        self.mood == Mood::Turn && (3..=8).contains(&(self.tick % 20))
    }

    // At 12 × 12 half-cells the empty spaces between the rings carry
    // just as much of the silhouette as the brass pivots. Tilt the polar
    // shaft from upper left to lower right instead of filling the centre.
    fn compact(self, pixels: &mut Pixels) {
        let [shaft, equator, meridian] = match self.mood {
            Mood::Rest => [BRONZE, dim(RINGS[1]), dim(RINGS[2])],
            Mood::Merged => [BRASS, STEEL, Color::Reset],
            Mood::Working | Mood::Turn => RINGS,
        };
        let armature = [
            b"..B.ssss....",
            b"..sa.CC.ss..",
            b".s.a........",
            b"d...........",
            b"B.c........B",
            b"w.c........w",
            b"dc.........d",
            b"..c.....a.d.",
            b".......cad..",
            b"....dddd.B..",
            b".....sd.....",
            b"...BBwwww...",
        ];
        for (y, line) in armature.iter().enumerate() {
            for (x, token) in line.iter().enumerate() {
                pixels[y][x] = match token {
                    b's' => STEEL,
                    b'd' => SHADE,
                    b'B' => BRASS,
                    b'w' => BRONZE,
                    b'a' => shaft,
                    b'C' => dim(meridian),
                    b'c' => meridian,
                    _ => Color::Reset,
                };
            }
        }

        let face: &[&[u8; 6]] = match self.mood {
            Mood::Rest => &[b".ffff.", b"ffffff", b"iiffii", b"ffffFF", b".fFFF."],
            Mood::Merged => &[b".ffff.", b"ffffff", b"fiffif", b"iffffi", b"fffFFF"],
            _ => &[
                b".hfff.", b"ffffff", b"fiffif", b"piffip", b"ffffFF", b".ffFF.",
            ],
        };
        let top = 2 + usize::from(self.mood == Mood::Rest);
        for (y, line) in face.iter().enumerate() {
            for (x, token) in line.iter().enumerate() {
                pixels[top + y][3 + x] = match token {
                    b'i' => INK,
                    b'p' => self.mood.cheek(),
                    b'h' if self.mood == Mood::Turn => Color::from_u32(0xffefa7),
                    b'h' | b'f' => self.mood.face(),
                    b'F' => self.mood.shadow(),
                    _ => continue,
                };
            }
        }

        // Trace the inclined equator in order, passing below both eyes.
        // One glint moves around the rim and disappears behind the orb
        // for four beats. The face stays still next to the decision text.
        let arc = [
            (0, 7),
            (0, 8),
            (1, 8),
            (2, 8),
            (3, 8),
            (4, 8),
            (5, 7),
            (6, 7),
            (7, 6),
            (8, 6),
            (9, 5),
            (10, 4),
            (11, 3),
            (11, 2),
            (10, 2),
            (9, 2),
        ];
        let pace = if self.mood == Mood::Turn { 3 } else { 2 };
        let step = (self.tick / pace % (arc.len() as u64 + 4)) as usize;
        for (i, &(x, y)) in arc.iter().enumerate() {
            pixels[y][x] = match self.mood {
                Mood::Rest | Mood::Merged => equator,
                _ if i == step => WHITE,
                _ if i + 1 == step => Color::from_u32(0xe9d9ff),
                _ => equator,
            };
        }
        if self.mood == Mood::Merged {
            pixels[1][0] = WHITE;
        } else if self.mood == Mood::Turn {
            pixels[0][10] = GOLD;
            if self.pulse() {
                pixels[1][10] = GOLD;
                pixels[0][11] = GOLD;
            }
        }
    }

    fn sphere(self, pixels: &mut Pixels, cx: i32, cy: i32, radius: i32) {
        let mut dot = |x: i32, y: i32, color| {
            pixels[(cy + y) as usize][(cx + x) as usize] = color;
        };
        let large = radius == 19;
        let base = if large { 25 } else { 14 };
        for y in radius + 1..base {
            dot(-1, y, SHADE);
            dot(0, y, STEEL);
        }
        let foot: i32 = if large { 10 } else { 7 };
        if large {
            for x in -6..=6 {
                dot(x, base - 1, BRONZE);
            }
        }
        for x in -foot..=foot {
            dot(x, base, if x.abs() < foot / 2 { BRASS } else { BRONZE });
            dot(x, base + 1, Color::from_u32(0x5c4638));
        }
        let r = f64::from(radius);
        for i in 0..360 {
            let (s, c) = (TAU * f64::from(i) / 360.0).sin_cos();
            let rim = if s > 0.2 { SHADE } else { STEEL };
            dot((c * r).round() as i32, (s * r).round() as i32, rim);
            if large {
                dot(
                    (c * (r - 1.0)).round() as i32,
                    (s * (r - 1.0)).round() as i32,
                    dim(SHADE),
                );
            }
        }

        // Copper end caps mark the fixed horizontal axis and the pole.
        let half = if large { 2 } else { 1 };
        for (cap_x, cap_y) in [(-radius, 0), (radius, 0), (0, -radius)] {
            for y in -1..=half {
                for x in -1..=1 {
                    dot(
                        cap_x + x,
                        cap_y + y,
                        if x == 0 && y <= 0 { BRASS } else { BRONZE },
                    );
                }
            }
        }

        let merged = self.mood == Mood::Merged;
        let rest = self.mood == Mood::Rest;
        let time = match self.mood {
            Mood::Rest | Mood::Merged => 0.0,
            Mood::Turn => (self.tick % 120) as f64 * TAU / 120.0,
            Mood::Working => (self.tick % 60) as f64 * TAU / 60.0,
        };
        // Let the two meridians tilt in opposite directions. Bound their
        // inclination so each remains distinguishable from the equator.
        let (swing, cross) = time.sin_cos();
        let hoops = [
            (0.82 + 0.30 * swing, 0.43 + 0.10 * cross),
            (-0.96 + 0.30 * cross, 0.43 - 0.10 * swing),
            (0.16 * swing, 0.38 + 0.11 * cross),
        ];
        let orbit = if large { 16.0 } else { 10.0 };
        for front in [false, true] {
            for (i, &(angle, ratio)) in hoops.iter().enumerate() {
                let (angle, ratio, color) = if merged {
                    (0.0, 0.50, WHITE)
                } else {
                    (angle, ratio, RINGS[i])
                };
                let (sin, cos) = angle.sin_cos();
                let color = if rest { dim(color) } else { color };
                let color = if front { color } else { dim(color) };
                // Project each circle as two halves, back then front.
                let start = if front { 0 } else { 96 };
                for j in start..=start + 96 {
                    let (y, x) = (TAU * f64::from(j) / 192.0).sin_cos();
                    let x1 = orbit * (x * cos - ratio * y * sin);
                    let y1 = orbit * (x * sin + ratio * y * cos);
                    dot(x1.round() as i32, y1.round() as i32, color);
                }
                if merged {
                    break;
                }
            }
        }

        let pulse = self.pulse();
        let size = if large { 8 } else { 5 };
        let lift = i32::from(pulse) * half - i32::from(rest);
        let face = self.mood.face();
        let shadow = self.mood.shadow();
        for y in -size..=size {
            for x in -size..=size {
                if x * x + y * y <= size * size + size / 2 {
                    dot(
                        x,
                        y - lift,
                        if (x + y) * 10 > 7 * size {
                            shadow
                        } else {
                            face
                        },
                    );
                }
            }
        }
        let offset = if large { 3 } else { 2 };
        for side in [-1, 1] {
            let eye = side * offset;
            if rest {
                for x in 0..=half {
                    dot(eye + side * x, -lift, INK);
                }
            } else if merged {
                dot(eye, -1, INK);
                dot(eye + side, 0, INK);
                if large {
                    dot(eye + side, -1, INK);
                    dot(eye - side, 0, INK);
                    dot(eye + side * 2, 0, INK);
                }
            } else {
                for dy in -half..half {
                    dot(eye, dy - lift, INK);
                    if large {
                        dot(eye + side, dy - lift, INK);
                    }
                }
            }
            if !rest {
                dot(eye + side * half, half - lift, self.mood.cheek());
            }
        }
        if rest {
            for (dx, dy) in [(0, 0), (1, 0), (2, 0), (1, 1), (0, 2), (1, 2), (2, 2)] {
                dot(radius - 2 + dx, -radius - 1 + dy, ASLEEP);
            }
        } else if merged || self.mood == Mood::Turn {
            let x = if merged { 1 - radius } else { radius - 1 };
            for (dx, dy) in [(0, 0), (1, 0), (-1, 0), (0, -1), (0, 1)] {
                if merged || pulse || (dx == 0 && dy == 0) {
                    dot(x + dx, 1 - radius + dy, face);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u16, height: u16, mood: Mood, tick: u64) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(2, 3, width, height));
        Nuri { mood, tick }.render(buf.area, &mut buf);
        buf
    }

    fn has(buf: &Buffer, color: Color) -> bool {
        buf.content.iter().any(|c| c.fg == color || c.bg == color)
    }

    #[test]
    fn color_and_motion_have_the_same_meaning_at_every_size() {
        for (w, h) in [(12, 6), (28, 15), (44, 24)] {
            let working = frame(w, h, Mood::Working, 0);
            let turn = frame(w, h, Mood::Turn, 0);
            let merged = frame(w, h, Mood::Merged, 0);
            let rest = frame(w, h, Mood::Rest, 0);
            assert_eq!(rest, frame(w, h, Mood::Rest, u64::MAX));
            assert_ne!(working, frame(w, h, Mood::Working, 9));
            assert_ne!(turn, frame(w, h, Mood::Turn, 5));
            assert!(has(&turn, GOLD));
            assert!(has(&rest, ASLEEP));
            assert!(has(&merged, WHITE));
            assert!(!has(&working, GOLD));
            for color in RINGS {
                assert!(has(&working, color));
                assert!(!has(&merged, color));
            }
        }
    }

    #[test]
    fn moving_hoops_never_hide_either_eye_or_the_fixed_pivots() {
        for (w, h) in [(12, 6), (28, 15), (44, 24)] {
            for mood in [Mood::Working, Mood::Turn, Mood::Merged, Mood::Rest] {
                // Both compact glint speeds and the full-size orbits
                // repeat after 120 ticks. Cover both sides of the loop.
                for tick in 0..=120 {
                    let buf = frame(w, h, mood, tick);
                    let mut eyes = [0; 2];
                    for (index, cell) in buf.content.iter().enumerate() {
                        let x = index % usize::from(w);
                        let side = usize::from(x >= usize::from(w / 2));
                        eyes[side] += [cell.fg, cell.bg].iter().filter(|&&c| c == INK).count();
                    }
                    assert!(eyes[0] >= 2 && eyes[0] == eyes[1], "{w} {mood:?} {tick}");
                    let (xs, y) = match w {
                        12 => ([0, 11], 2),
                        28 => ([2, 26], 6),
                        _ => ([3, 41], 10),
                    };
                    for x in xs {
                        let cap = &buf[(buf.area.x + x, buf.area.y + y)];
                        assert!(cap.fg == BRASS || cap.bg == BRASS);
                    }
                    if matches!(mood, Mood::Working | Mood::Turn) {
                        for color in RINGS {
                            assert!(has(&buf, color), "{w} {mood:?} {tick} {color:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn compact_glint_moves_without_shaking_the_face_or_polar_axis() {
        for (mood, period) in [(Mood::Working, 40), (Mood::Turn, 60)] {
            let first = frame(12, 6, mood, 0);
            assert_eq!(first, frame(12, 6, mood, period));
            let (x, y) = (first.area.x, first.area.y);
            assert_eq!(first[(x + 2, y)].fg, BRASS);
            assert_eq!(first[(x + 9, y + 4)].bg, BRASS);
            for eye in [x + 4, x + 7] {
                assert_eq!(first[(eye, y + 2)].fg, INK);
                assert_eq!(first[(eye, y + 2)].bg, INK);
            }
            for tick in 0..period {
                let current = frame(12, 6, mood, tick);
                // The two brass endpoints and the eyes in between them.
                for (x, y) in [(2, 0), (9, 4), (4, 2), (7, 2)] {
                    let p = (first.area.x + x, first.area.y + y);
                    assert_eq!(first[p], current[p]);
                }
                let next = frame(12, 6, mood, tick + 1);
                let changed = current
                    .content
                    .iter()
                    .zip(&next.content)
                    .filter(|(a, b)| a != b)
                    .count();
                // Three glint cells and at most two for the attention star.
                assert!(changed <= 5, "{changed} changed cells at {mood:?} {tick}");
            }
        }
    }

    #[test]
    fn clipping_and_transparency_preserve_the_surroundings() {
        let mut buf = Buffer::empty(Rect::new(4, 4, 25, 10));
        let sprite = Nuri {
            mood: Mood::Turn,
            tick: 0,
        };
        let blank = buf.clone();
        sprite.render(Rect::new(30, 15, 44, 24), &mut buf);
        assert_eq!(buf, blank);
        sprite.render(Rect::new(0, 0, 16, 10), &mut buf);
        assert!(has(&buf, GOLD));
        assert_eq!(buf[(4, 4)], blank[(4, 4)]);
        for pos in buf.area.positions().filter(|p| p.x >= 16 || p.y >= 10) {
            assert_eq!(buf[pos], blank[pos]);
        }
        let tiny = frame(1, 1, Mood::Turn, 0);
        assert_eq!(tiny[(2, 3)].symbol(), "?");
    }
}
