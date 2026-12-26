//! The program's icon, drawn: a ring with a drop in it. (`build.rs` uses
//! this file too, for the icon that Windows shows for the program's file.)

/// `n` x `n` pixels, from the top: blue, green, red, opacity.
pub fn pixels(n: usize) -> Vec<u8> {
    let mut px = vec![0u8; n * n * 4];
    // (Drawn on a square of 32.)
    let k = n as f32 / 32.0;
    let at = |v: usize| (v as f32 + 0.5) / k - 16.0;
    for (i, p) in px.chunks_exact_mut(4).enumerate() {
        let (x, y) = (at(i % n), at(i / n));
        let d = x.hypot(y);
        // (A drop narrows upwards.)
        let drop = 5.5 - x.hypot(y - 2.0).min(if y < 2.0 { x.abs() * 1.6 + (2.0 - y) * 0.62 } else { 99.0 });
        let a = ((3.0 - (d - 12.5).abs()).max(drop) * k).clamp(0.0, 1.0);
        let t = ((y + 15.5) / 31.0).clamp(0.0, 1.0);
        let mix = |a: f32, b: f32| (a + (b - a) * t) as u8;
        p.copy_from_slice(&[mix(255.0, 225.0), mix(96.0, 214.0), mix(92.0, 48.0), (a * 255.0) as u8]);
    }
    px
}
