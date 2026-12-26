//! A small painter for the window's frame and menus: rounded boxes and
//! lines with smooth edges, on pixels with transparency.

/// Pixels as Windows has them: blue, green, red and alpha, colors already
/// multiplied by alpha.
pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
}

/// A color: 0xRRGGBB, and how much of it (0 to 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ink(pub u32, pub f32);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    /// Larger by `n` on every side.
    pub fn grown(&self, n: f32) -> Area {
        Area { x: self.x - n, y: self.y - n, w: self.w + 2.0 * n, h: self.h + 2.0 * n }
    }

    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

impl Canvas {
    pub fn new(w: usize, h: usize) -> Canvas {
        Canvas { w, h, px: vec![0; w * h] }
    }

    /// Put `ink` over a pixel, `part` of it covered.
    pub fn dot(&mut self, x: usize, y: usize, ink: Ink, part: f32) {
        let a = ink.1 * part.clamp(0.0, 1.0);
        if a <= 0.0 || x >= self.w || y >= self.h {
            return;
        }
        let p = &mut self.px[y * self.w + x];
        let mut out = 0;
        for (shift, new) in [(0, ink.0 & 255), (8, ink.0 >> 8 & 255), (16, ink.0 >> 16 & 255), (24, 255)] {
            let old = (*p >> shift & 255) as f32;
            out |= ((new as f32 * a + old * (1.0 - a) + 0.5) as u32).min(255) << shift;
        }
        *p = out;
    }

    /// Everything within `far` (a distance below 0 is inside).
    fn shape(&mut self, around: Area, ink: Ink, far: impl Fn(f32, f32) -> f32) {
        let around = around.grown(1.0);
        let (x0, y0) = (around.x.max(0.0) as usize, around.y.max(0.0) as usize);
        let x1 = ((around.x + around.w).ceil().max(0.0) as usize).min(self.w);
        let y1 = ((around.y + around.h).ceil().max(0.0) as usize).min(self.h);
        for y in y0..y1 {
            for x in x0..x1 {
                let d = far(x as f32 + 0.5, y as f32 + 0.5);
                if d < 0.5 {
                    self.dot(x, y, ink, 0.5 - d);
                }
            }
        }
    }

    /// A filled box with round corners.
    pub fn fill(&mut self, a: Area, r: f32, ink: Ink) {
        self.shape(a, ink, |x, y| boxed(a, r, x, y));
    }

    /// Its outline, `width` wide, inside its edge.
    pub fn outline(&mut self, a: Area, r: f32, width: f32, ink: Ink) {
        self.shape(a, ink, |x, y| {
            let d = boxed(a, r, x, y);
            d.max(-d - width)
        });
    }

    /// Lines from point to point with round ends and corners.
    pub fn line(&mut self, points: &[(f32, f32)], width: f32, ink: Ink) {
        let half = width / 2.0;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in points {
            (x0, y0, x1, y1) = (x0.min(p.0), y0.min(p.1), x1.max(p.0), y1.max(p.1));
        }
        self.shape(Area::new(x0, y0, x1 - x0, y1 - y0).grown(half), ink, |x, y| {
            points.windows(2).map(|p| segment(p[0], p[1], x, y)).fold(f32::MAX, f32::min) - half
        });
    }

    pub fn icon(&mut self, icon: Icon, a: Area, size: f32, ink: Ink) {
        let (cx, cy) = a.center();
        let k = size / 24.0;
        let at = |p: &(f32, f32)| (cx + (p.0 - 12.0) * k, cy + (p.1 - 12.0) * k);
        let width = (1.7 * k).max(1.2);
        for part in icon.parts() {
            match part {
                Part::Line(points) => self.line(&points.iter().map(at).collect::<Vec<_>>(), width, ink),
                Part::Box(x, y, w, h, r) => {
                    let p = at(&(*x, *y));
                    self.outline(Area::new(p.0, p.1, w * k, h * k).grown(width / 2.0), r * k + width / 2.0, width, ink);
                }
                Part::Dot(x, y, r) => {
                    let p = at(&(*x, *y));
                    self.fill(Area::new(p.0, p.1, 0.0, 0.0).grown(r * k), r * k, ink);
                }
                Part::Arc(x, y, r, from, to) => {
                    let n = 20;
                    let points: Vec<_> = (0..=n).map(|i| {
                        let t = (from + (to - from) * i as f32 / n as f32).to_radians();
                        at(&(x + r * t.cos(), y + r * t.sin()))
                    }).collect();
                    self.line(&points, width, ink);
                }
            }
        }
    }
}

/// How far a point is from a box with round corners.
fn boxed(a: Area, r: f32, x: f32, y: f32) -> f32 {
    let r = r.min(a.w / 2.0).min(a.h / 2.0);
    let (cx, cy) = a.center();
    let (dx, dy) = ((x - cx).abs() - a.w / 2.0 + r, (y - cy).abs() - a.h / 2.0 + r);
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
}

fn segment(a: (f32, f32), b: (f32, f32), x: f32, y: f32) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx * dx + dy * dy;
    let t = if len == 0.0 { 0.0 } else { (((x - a.0) * dx + (y - a.1) * dy) / len).clamp(0.0, 1.0) };
    (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
}

/// Parts of an icon, on a square of 24.
enum Part {
    Line(&'static [(f32, f32)]),
    Box(f32, f32, f32, f32, f32),
    Dot(f32, f32, f32),
    /// Center, radius, and from which angle to which.
    Arc(f32, f32, f32, f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Icon {
    Back,
    Home,
    Recent,
    Send,
    Folder,
    Shake,
    Turn,
    Keys,
    Mouse,
    More,
    Camera,
    Pin,
    Desktop,
    Phone,
    Power,
    Minimize,
    Maximize,
    Restore,
    Close,
    Check,
}

impl Icon {
    fn parts(self) -> &'static [Part] {
        use Part::*;
        match self {
            Icon::Back => &[Line(&[(14.5, 5.0), (7.5, 12.0), (14.5, 19.0)])],
            Icon::Home => &[Line(&[(3.5, 11.5), (12.0, 4.0), (20.5, 11.5)]), Line(&[(6.0, 9.5), (6.0, 19.5), (18.0, 19.5), (18.0, 9.5)])],
            Icon::Recent => &[Box(4.0, 8.0, 12.0, 12.0, 2.5), Line(&[(8.5, 4.0), (18.0, 4.0), (20.0, 6.0), (20.0, 15.5)])],
            Icon::Send => &[Line(&[(12.0, 15.0), (12.0, 4.0)]), Line(&[(7.5, 8.5), (12.0, 4.0), (16.5, 8.5)]), Line(&[(4.0, 15.0), (4.0, 19.5), (20.0, 19.5), (20.0, 15.0)])],
            Icon::Folder => &[Line(&[(3.5, 18.5), (3.5, 5.5), (9.5, 5.5), (11.5, 8.0), (20.5, 8.0), (20.5, 18.5), (3.5, 18.5)])],
            Icon::Shake => &[Box(8.0, 4.0, 8.0, 16.0, 2.0), Line(&[(4.8, 8.5), (4.8, 15.5)]), Line(&[(1.8, 10.5), (1.8, 13.5)]), Line(&[(19.2, 8.5), (19.2, 15.5)]), Line(&[(22.2, 10.5), (22.2, 13.5)])],
            Icon::Turn => &[Box(8.5, 7.5, 7.0, 9.0, 1.5), Arc(12.0, 12.0, 9.0, -60.0, 60.0), Arc(12.0, 12.0, 9.0, 120.0, 240.0), Line(&[(16.5, 0.8), (16.5, 4.4), (20.2, 4.4)]), Line(&[(7.5, 23.2), (7.5, 19.6), (3.8, 19.6)])],
            Icon::Keys => &[Box(2.5, 6.0, 19.0, 12.0, 2.5), Dot(6.5, 10.0, 1.0), Dot(10.2, 10.0, 1.0), Dot(13.8, 10.0, 1.0), Dot(17.5, 10.0, 1.0), Line(&[(8.0, 14.2), (16.0, 14.2)])],
            Icon::Mouse => &[Box(6.5, 3.5, 11.0, 17.0, 5.5), Line(&[(12.0, 7.0), (12.0, 10.5)])],
            Icon::More => &[Dot(5.5, 12.0, 1.5), Dot(12.0, 12.0, 1.5), Dot(18.5, 12.0, 1.5)],
            Icon::Camera => &[Line(&[(8.5, 7.0), (10.0, 4.5), (14.0, 4.5), (15.5, 7.0)]), Box(3.0, 7.0, 18.0, 12.5, 2.5), Arc(12.0, 13.0, 3.2, 0.0, 360.0)],
            Icon::Pin => &[Line(&[(8.0, 4.0), (16.0, 4.0)]), Line(&[(9.5, 4.0), (9.5, 10.0), (6.5, 14.0), (17.5, 14.0), (14.5, 10.0), (14.5, 4.0)]), Line(&[(12.0, 14.0), (12.0, 20.5)])],
            Icon::Desktop => &[Box(3.0, 4.5, 18.0, 12.0, 2.0), Line(&[(8.0, 20.0), (16.0, 20.0)]), Line(&[(12.0, 16.5), (12.0, 20.0)])],
            Icon::Phone => &[Box(7.0, 3.0, 10.0, 18.0, 2.2), Line(&[(11.0, 17.8), (13.0, 17.8)])],
            Icon::Power => &[Arc(12.0, 13.0, 7.5, -55.0, 235.0), Line(&[(12.0, 3.5), (12.0, 11.5)])],
            Icon::Minimize => &[Line(&[(5.0, 12.0), (19.0, 12.0)])],
            Icon::Maximize => &[Box(5.5, 5.5, 13.0, 13.0, 1.5)],
            Icon::Restore => &[Box(4.5, 8.0, 11.5, 11.5, 1.5), Line(&[(8.5, 4.5), (19.5, 4.5), (19.5, 15.5)])],
            Icon::Close => &[Line(&[(5.5, 5.5), (18.5, 18.5)]), Line(&[(18.5, 5.5), (5.5, 18.5)])],
            Icon::Check => &[Line(&[(5.0, 12.5), (10.0, 17.5), (19.5, 7.0)])],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_have_round_smooth_corners() {
        let mut c = Canvas::new(20, 20);
        c.fill(Area::new(2.0, 2.0, 16.0, 16.0), 6.0, Ink(0xff8000, 1.0));
        assert_eq!(c.px[10 * 20 + 10], 0xffff_8000);
        assert_eq!((c.px[0], c.px[2 * 20 + 2]), (0, 0));
        assert!(c.px.iter().any(|p| (1..255).contains(&(p >> 24))), "smooth");
        // Half of white over nothing is stored multiplied.
        let mut c = Canvas::new(1, 1);
        c.dot(0, 0, Ink(0xffffff, 0.5), 1.0);
        assert_eq!(c.px[0], 0x8080_8080);
    }
}
