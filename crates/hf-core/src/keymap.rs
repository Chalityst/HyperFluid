//! Keys and the mouse as fingers on the screen, for games that know only
//! touch. Places are parts of the window's picture, as one sees it.

use crate::input::{Host, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// A key that holds a finger down here (0: no key yet).
    Tap { key: u16, x: f32, y: f32 },
    /// Four keys (up, left, down, right) that push a stick, `r` of the
    /// picture's shorter side far.
    Stick { keys: [u16; 4], x: f32, y: f32, r: f32 },
    /// A key that lets the mouse look around, and lets it go again.
    Look { key: u16, x: f32, y: f32, speed: f32 },
}

impl Control {
    pub fn place(&self) -> (f32, f32) {
        match *self {
            Control::Tap { x, y, .. } | Control::Stick { x, y, .. } | Control::Look { x, y, .. } => (x, y),
        }
    }

    pub fn put(&mut self, to: (f32, f32)) {
        match self {
            Control::Tap { x, y, .. } | Control::Stick { x, y, .. } | Control::Look { x, y, .. } => (*x, *y) = (to.0.clamp(0.02, 0.98), to.1.clamp(0.02, 0.98)),
        }
    }

    /// The wheel over it: a stick's size, or how fast the mouse looks.
    pub fn resize(&mut self, by: f32) {
        match self {
            Control::Tap { .. } => {}
            Control::Stick { r, .. } => *r = (*r + 0.01 * by).clamp(0.05, 0.4),
            Control::Look { speed, .. } => *speed = (*speed + 0.1 * by).clamp(0.2, 4.0),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Control::Tap { key, .. } => name(*key),
            Control::Stick { keys, .. } => keys.map(name).join(" "),
            Control::Look { key, .. } => format!("Look: {}", name(*key)),
        }
    }
}

#[derive(Default)]
pub struct Map {
    pub on: bool,
    pub all: Vec<Control>,
    held: BTreeSet<u16>,
    /// Which control the mouse looks around with, and where its finger is.
    look: Option<(usize, Option<(f32, f32)>)>,
}

/// Fingers besides the mouse's own.
pub const MOST: usize = 9;
/// How far from its place the looking finger goes before it starts again.
const REACH: f32 = 0.22;

impl Map {
    /// The mouse looks around: it has no place of its own.
    pub fn looking(&self) -> bool {
        self.look.is_some()
    }

    /// A key or mouse button. `shape`: the picture's width by its height.
    /// `None`: it has nothing to do here.
    pub fn key(&mut self, code: u16, down: bool, shape: f32) -> Option<Vec<Host>> {
        if !self.on {
            return None;
        }
        let mouse = (BTN_LEFT..=BTN_MIDDLE).contains(&code);
        if mouse && self.look.is_none() && down {
            return None; // (it clicks as ever)
        }
        let known = self.all.iter().take(MOST).any(|c| match c {
            Control::Tap { key, .. } | Control::Look { key, .. } => *key == code,
            Control::Stick { keys, .. } => keys.contains(&code),
        });
        if !known {
            // (Looking around, a click has no place.)
            return (mouse && self.look.is_some()).then(Vec::new);
        }
        let change = if down { self.held.insert(code) } else { self.held.remove(&code) };
        let mut out = Vec::new();
        if !change {
            return Some(out);
        }
        for (i, c) in self.all.iter().take(MOST).enumerate() {
            let slot = 1 + i as u8;
            match *c {
                Control::Tap { key, x, y } if key == code => out.push(Host::Touch(slot, down.then_some((x, y)))),
                Control::Stick { keys, x, y, r } if keys.contains(&code) => {
                    let on = keys.map(|k| self.held.contains(&k) as i32 as f32);
                    let (dx, dy) = (on[3] - on[1], on[2] - on[0]);
                    let far = dx.hypot(dy);
                    let any = keys.iter().filter(|k| self.held.contains(k)).count();
                    if any == 0 {
                        out.push(Host::Touch(slot, None));
                        continue;
                    }
                    if down && any == 1 {
                        out.push(Host::Touch(slot, Some((x, y))));
                    }
                    let (rx, ry) = if shape < 1.0 { (r, r * shape) } else { (r / shape, r) };
                    let k = if far > 0.0 { 1.0 / far } else { 0.0 };
                    out.push(Host::Touch(slot, Some((x + dx * k * rx, y + dy * k * ry))));
                }
                Control::Look { key, .. } if key == code && down => match self.look.take() {
                    Some((j, at)) => {
                        if at.is_some() {
                            out.push(Host::Touch(1 + j as u8, None));
                        }
                    }
                    None => self.look = Some((i, None)),
                },
                _ => {}
            }
        }
        Some(out)
    }

    /// The mouse went this far (parts of the picture) while looking around.
    pub fn motion(&mut self, dx: f32, dy: f32) -> Vec<Host> {
        let mut out = Vec::new();
        let Some((i, at)) = self.look else { return out };
        let Some(&Control::Look { x, y, speed, .. }) = self.all.get(i) else { return out };
        let slot = 1 + i as u8;
        let mut from = at.unwrap_or_else(|| {
            out.push(Host::Touch(slot, Some((x, y))));
            (x, y)
        });
        if (from.0 - x).abs() > REACH || (from.1 - y).abs() > REACH {
            out.extend([Host::Touch(slot, None), Host::Touch(slot, Some((x, y)))]);
            from = (x, y);
        }
        let to = ((from.0 + dx * speed).clamp(0.0, 0.999), (from.1 + dy * speed).clamp(0.0, 0.999));
        out.push(Host::Touch(slot, Some(to)));
        self.look = Some((i, Some(to)));
        out
    }

    /// Nothing is held any more.
    pub fn let_go(&mut self) {
        self.held.clear();
        self.look = None;
    }

    pub fn to_text(&self) -> String {
        let mut t = format!("on={}\n", self.on as u8);
        for c in &self.all {
            t += &match c {
                Control::Tap { key, x, y } => format!("tap {key} {x:.4} {y:.4}\n"),
                Control::Stick { keys: k, x, y, r } => format!("stick {} {} {} {} {x:.4} {y:.4} {r:.3}\n", k[0], k[1], k[2], k[3]),
                Control::Look { key, x, y, speed } => format!("look {key} {x:.4} {y:.4} {speed:.2}\n"),
            };
        }
        t
    }

    pub fn from_text(t: &str) -> Map {
        let mut m = Map { on: t.lines().any(|l| l == "on=1"), ..Default::default() };
        for l in t.lines() {
            let mut w = l.split(' ');
            let kind = w.next();
            let v: Vec<f32> = w.filter_map(|x| x.parse().ok()).filter(|x: &f32| x.is_finite()).collect();
            let c = match (kind, &v[..]) {
                (Some("tap"), &[k, x, y]) => Control::Tap { key: k as u16, x, y },
                (Some("stick"), &[a, b, c, d, x, y, r]) => Control::Stick { keys: [a, b, c, d].map(|k| k as u16), x, y, r: r.clamp(0.05, 0.4) },
                (Some("look"), &[k, x, y, s]) => Control::Look { key: k as u16, x, y, speed: s.clamp(0.2, 4.0) },
                _ => continue,
            };
            m.all.push(c);
            let last = m.all.last_mut().unwrap();
            last.put(last.place());
        }
        m.all.truncate(MOST);
        m
    }
}

/// What is written on a key.
pub fn name(code: u16) -> String {
    let row = |s: &str, from: u16| s.chars().nth((code - from) as usize).map(String::from).unwrap_or_default();
    match code {
        0 => "?".into(),
        2..=13 => row("1234567890-=", 2),
        16..=27 => row("QWERTYUIOP[]", 16),
        30..=41 => row("ASDFGHJKL;'`", 30),
        43..=53 => row("\\ZXCVBNM,./", 43),
        59..=68 => format!("F{}", code - 58),
        14 => "Bksp".into(),
        15 => "Tab".into(),
        28 => "Enter".into(),
        29 | 97 => "Ctrl".into(),
        42 | 54 => "Shift".into(),
        56 | 100 => "Alt".into(),
        57 => "Space".into(),
        58 => "Caps".into(),
        87 => "F11".into(),
        88 => "F12".into(),
        103 => "Up".into(),
        105 => "Left".into(),
        106 => "Right".into(),
        108 => "Down".into(),
        BTN_LEFT => "Click".into(),
        BTN_RIGHT => "Right click".into(),
        BTN_MIDDLE => "Middle".into(),
        _ => format!("#{code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_fingers() {
        let mut m = Map::from_text("on=1\ntap 57 0.9 0.8\nstick 17 30 31 32 0.2 0.7 0.1\nlook 41 0.6 0.5 1\ntap 272 0.8 0.6\nnonsense\n");
        assert_eq!(m.all.len(), 4);
        assert_eq!(Map::from_text(&m.to_text()).all, m.all);
        assert_eq!(m.key(57, true, 2.0), Some(vec![Host::Touch(1, Some((0.9, 0.8)))]));
        assert_eq!(m.key(57, true, 2.0), Some(vec![]), "the key repeats");
        assert_eq!(m.key(57, false, 2.0), Some(vec![Host::Touch(1, None)]));
        assert_eq!(m.key(16, true, 2.0), None, "not a mapped one");
        // The stick: from its middle, and as far whichever way.
        assert_eq!(m.key(17, true, 2.0).unwrap(), [Host::Touch(2, Some((0.2, 0.7))), Host::Touch(2, Some((0.2, 0.7 - 0.1)))]);
        let both = m.key(32, true, 2.0).unwrap();
        let [Host::Touch(2, Some((x, y)))] = both[..] else { panic!("{both:?}") };
        assert!((((x - 0.2) * 2.0).hypot(y - 0.7) - 0.1).abs() < 1e-5);
        m.key(17, false, 2.0);
        assert_eq!(m.key(32, false, 2.0).unwrap(), [Host::Touch(2, None)]);
        // The mouse clicks as ever, until it looks around.
        assert_eq!(m.key(BTN_LEFT, true, 2.0), None);
        m.key(41, true, 2.0);
        assert!(m.looking());
        assert_eq!(m.motion(0.1, 0.0).len(), 2);
        assert_eq!(m.motion(0.2, 0.0).len(), 1);
        assert_eq!(m.motion(0.1, 0.0).len(), 3, "it begins again");
        assert_eq!(m.key(BTN_LEFT, true, 2.0).unwrap().len(), 1);
        assert_eq!(m.key(BTN_RIGHT, true, 2.0), Some(vec![]));
        m.key(41, false, 2.0);
        assert_eq!(m.key(41, true, 2.0).unwrap(), [Host::Touch(3, None)]);
        assert!(!m.looking());
    }
}
