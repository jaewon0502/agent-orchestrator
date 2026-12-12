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
const ASLEEP: Color = Color::from_u32(0x7d8696);
const INK: Color = Color::from_u32(0x1a2030);
const STEEL: Color = Color::from_u32(0x8a93a3);
const SHADE: Color = Color::from_u32(0x555d6c);
const WOOD: Color = Color::from_u32(0x8a6a55);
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
            Self::Rest => 0x616875,
            Self::Turn => 0xc2a54d,
            _ => 0xbabcc1,
        })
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
    // The six-row banner needs a dedicated silhouette. Scaling the larger
    // orbit down loses both the eyes and the distinction between the rings.
    fn compact(self, pixels: &mut Pixels) {
        let face = self.mood.face();
        let rest = self.mood == Mood::Rest;
        let merged = self.mood == Mood::Merged;
        let stencil = [
            b"....ssss....",
            b"...s.a..s...",
            b"..sbffffas..",
            b".sbffffffas.",
            b".scffffffbs.",
            b".daffffffcd.",
            b".daffffFbbd.",
            b"..dbfFFFcd..",
            b"...d.cc.d...",
            b"....dddd....",
            b".....ds.....",
            b"..wwwwwwww..",
        ];
        for (y, line) in stencil.iter().enumerate() {
            for (x, token) in line.iter().enumerate() {
                pixels[y][x] = match token {
                    b's' => STEEL,
                    b'd' => SHADE,
                    b'w' => WOOD,
                    b'f' => face,
                    b'F' => self.mood.shadow(),
                    b'a'..=b'c' if !merged => {
                        let col = RINGS[(token - b'a') as usize];
                        if rest || (x + y + (self.tick / 3 % 5) as usize).is_multiple_of(5) {
                            dim(col)
                        } else {
                            col
                        }
                    }
                    _ => Color::Reset,
                };
            }
        }
        for (x, outer) in [(4, 3), (7, 8)] {
            pixels[4][x] = INK;
            if rest {
                pixels[4][outer] = INK;
            } else if merged {
                pixels[5][outer] = INK;
            } else {
                pixels[5][x] = INK;
            }
        }
        if merged {
            for (x, y) in [
                (0, 0),
                (0, 4),
                (1, 5),
                (2, 5),
                (1, 3),
                (2, 3),
                (9, 3),
                (10, 3),
                (9, 5),
                (10, 5),
                (11, 4),
            ] {
                pixels[y][x] = WHITE;
            }
        } else if self.mood == Mood::Turn {
            pixels[0][11] = GOLD;
            if self.tick % 10 < 5 {
                pixels[0][10] = GOLD;
                pixels[1][11] = GOLD;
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
        let foot = if large { 10 } else { 7 };
        for x in -foot..=foot {
            dot(x, base, WOOD);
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

        let merged = self.mood == Mood::Merged;
        let rest = self.mood == Mood::Rest;
        let time = match self.mood {
            Mood::Rest => 0.7,
            Mood::Turn => 2.73 + self.tick as f64 * 0.045,
            _ => 2.73 + self.tick as f64 * 0.1,
        };
        let planes = [(1.05, 0.9, 0.0), (1.38, -0.62, 2.1), (0.55, 0.42, 4.2)];
        let orbit = if large { 16.0 } else { 10.0 };
        // Project each tilted circle onto the screen, painting its rear
        // arc first. A successful merge shares one white equatorial orbit.
        for front in [false, true] {
            for (i, (tilt, rate, phase)) in planes.iter().copied().enumerate() {
                let (sin_tilt, cos_tilt, sin_phi, cos_phi, color) = if merged {
                    (0.28, 0.96, 1.0, 0.0, WHITE)
                } else {
                    let (s, c) = f64::sin_cos(tilt);
                    let (sp, cp) = (phase + rate * time).sin_cos();
                    (s, c, sp, cp, RINGS[i])
                };
                let color = if rest { dim(color) } else { color };
                let color = if front { color } else { dim(color) };
                for j in 0..256 {
                    let (s, c) = (TAU * f64::from(j) / 256.0).sin_cos();
                    let z = -cos_phi * c - cos_tilt * sin_phi * s;
                    if (z >= 0.0) == front {
                        let x = orbit * (sin_phi * c - cos_tilt * cos_phi * s);
                        let y = -orbit * sin_tilt * s;
                        dot(x.round() as i32, y.round() as i32, color);
                    }
                }
                if merged {
                    break;
                }
            }
        }
        // Keep the central orb in front of the moving rings so both eyes stay legible.
        let pulse = self.mood == Mood::Turn && self.tick % 10 < 5;
        let size = if large { 8 } else { 5 } + i32::from(pulse);
        let face = self.mood.face();
        let shadow = self.mood.shadow();
        for y in -size..=size {
            for x in -size..=size {
                if x * x + y * y <= size * size + size / 2 {
                    dot(
                        x,
                        y,
                        if (x + y) * 10 > 7 * size {
                            shadow
                        } else {
                            face
                        },
                    );
                }
            }
        }
        let offset = (size + 1) * 4 / 9;
        for side in [-1, 1] {
            let eye = side * offset;
            dot(eye, 0, INK);
            if rest {
                dot(eye + side, 0, INK);
                if large {
                    dot(eye + 2 * side, 0, INK);
                }
            } else if merged {
                dot(eye, -1, INK);
                dot(eye + side, 0, INK);
                if large {
                    dot(eye, 0, face);
                    dot(eye - side, 0, INK);
                }
            } else if large {
                dot(eye + side, 0, INK);
                dot(eye, -1, INK);
                dot(eye + side, -1, INK);
            }
            if !rest && size >= 6 {
                dot(eye + side * 2, 2, Color::from_u32(0xe88dbf));
            }
        }
        if rest {
            for (dx, dy) in [(0, 0), (1, 0), (2, 0), (1, 1), (0, 2), (1, 2), (2, 2)] {
                dot(radius - 2 + dx, -radius - 1 + dy, ASLEEP);
            }
        } else if merged || pulse {
            let x = if merged { 1 - radius } else { radius - 1 };
            for (dx, dy) in [(0, 0), (1, 0), (-1, 0), (0, -1), (0, 1)] {
                dot(x + dx, 1 - radius + dy, face);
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
