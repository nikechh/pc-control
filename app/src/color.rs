//! Hue / saturation / brightness math for the color wheel.

use pcctl::openrgb::Color;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hsv {
    /// Degrees, 0 <= h < 360.
    pub h: f32,
    pub s: f32,
    pub v: f32,
}

impl Hsv {
    pub fn from_color(c: Color) -> Self {
        let [r, g, b] = [c.r, c.g, c.b].map(|x| f32::from(x) / 255.0);
        let max = r.max(g).max(b);
        let d = max - r.min(g).min(b);
        let h = if d == 0.0 {
            0.0
        } else if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
        Self { h: h * 60.0, s: if max == 0.0 { 0.0 } else { d / max }, v: max }
    }

    pub fn to_color(self) -> Color {
        let part = |n: f32| {
            let k = (n + self.h / 60.0).rem_euclid(6.0);
            let x = self.v - self.v * self.s * k.min(4.0 - k).clamp(0.0, 1.0);
            (x * 255.0).round() as u8
        };
        Color::new(part(5.0), part(3.0), part(1.0))
    }

    /// The hue and saturation at a point of the wheel, with -1..1 on both axes.
    pub fn at_wheel(self, x: f32, y: f32) -> Self {
        Self { h: y.atan2(x).to_degrees().rem_euclid(360.0), s: x.hypot(y).min(1.0), v: self.v }
    }
}

/// The wheel as RGBA pixels with a soft edge. Drawn once instead of on every frame.
pub fn wheel_rgba(size: u32) -> Vec<u8> {
    let r = size as f32 / 2.0;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = ((x as f32 + 0.5 - r) / r, (y as f32 + 0.5 - r) / r);
            let c = Hsv { h: 0.0, s: 0.0, v: 1.0 }.at_wheel(dx, dy).to_color();
            let alpha = ((1.0 - dx.hypot(dy)) * r).clamp(0.0, 1.0);
            out.extend_from_slice(&[c.r, c.g, c.b, (alpha * 255.0) as u8]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_survive_the_round_trip() {
        for hex in ["#000000", "#FFFFFF", "#FF0000", "#00FF00", "#0000FF", "#1F5BFF", "#7A2D00", "#808080", "#FF00FE"] {
            let c = Color::from_hex(hex).unwrap();
            assert_eq!(Hsv::from_color(c).to_color(), c, "{hex}");
        }
    }

    #[test]
    fn wheel_points_map_to_hue_and_saturation() {
        let base = Hsv { h: 0.0, s: 0.0, v: 1.0 };
        assert_eq!(base.at_wheel(1.0, 0.0).to_color().to_string(), "#FF0000");
        assert_eq!(base.at_wheel(0.0, 0.0).to_color().to_string(), "#FFFFFF");
        let outside = base.at_wheel(-3.0, 0.0);
        assert_eq!((outside.h, outside.s), (180.0, 1.0));
        assert_eq!(wheel_rgba(8).len(), 8 * 8 * 4);
    }
}
