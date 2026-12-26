//! 图标底板：像 macOS 那样把形状各异的图标统一成圆角方块。
//! 每个图标只在载入时处理一次，之后就是普通位图，绘制时没有额外开销。
use crate::tasks::Pixels;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub static ON: AtomicBool = AtomicBool::new(false);
/// 图标配色：高 8 位是方式（0 原色 1 黑白 2 染色 3 淡雅），低 24 位是染色用的颜色
pub static LOOK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 上传显示前处理；缓存里存的始终是原色，换配色不用重新提取图标
pub fn tone(px: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let k = LOOK.load(Relaxed);
    if k >> 24 == 0 { return px.into(); }
    let t = [(k & 255) as f32, (k >> 8 & 255) as f32, (k >> 16 & 255) as f32];
    let mut o = px.to_vec();
    for p in o.chunks_exact_mut(4).filter(|p| p[3] > 0) {
        let a = p[3] as f32;
        // 像素是预乘的，亮度以自身不透明度为满格
        let l = (p[0] as f32 * 0.0722 + p[1] as f32 * 0.7152 + p[2] as f32 * 0.2126).min(a);
        for c in 0..3 {
            p[c] = match k >> 24 {
                1 => l,
                // 暗处是压暗的强调色，亮处趋近白色
                2 => { let v = l / a; a * if v < 0.5 { t[c] / 255.0 * (0.35 + v * 1.3) } else { let m = (v - 0.5) * 2.0; t[c] / 255.0 * (1.0 - m) + m } }
                _ => (p[c] as f32 * 0.45 + l * 0.55) * 0.9 + a * 0.1,
            }.clamp(0.0, a) as u8;
        }
    }
    o.into()
}
/// 底板四周留白占比
const PAD: f32 = 0.045;
/// 图形在底板中的占比
const LOGO: f32 = 0.74;

pub fn apply(p: Pixels) -> Pixels { if ON.load(Relaxed) { tile(&p).unwrap_or(p) } else { p } }

/// 超椭圆的「半径」：1 在边线上
fn sup(u: f32, v: f32) -> f32 { (u.abs().powi(5) + v.abs().powi(5)).powf(0.2) }
fn cover(u: f32, v: f32, r: f32) -> f32 { ((1.0 - sup(u, v)) * r + 0.5).clamp(0.0, 1.0) }

fn tile((n, px): &Pixels) -> Option<Pixels> {
    let n = *n as i32;
    let at = |x: i32, y: i32| -> [f32; 4] {
        if x < 0 || y < 0 || x >= n || y >= n { return [0.0; 4]; }
        let i = ((y * n + x) * 4) as usize;
        std::array::from_fn(|c| px[i + c] as f32)
    };
    // 有内容的范围
    let (mut l, mut t, mut r, mut b) = (n, n, -1, -1);
    for y in 0..n { for x in 0..n { if at(x, y)[3] > 40.0 { l = l.min(x); r = r.max(x); t = t.min(y); b = b.max(y); } } }
    if r - l < 4 || b - t < 4 { return None; }
    let (cx, cy) = ((l + r + 1) as f32 / 2.0, (t + b + 1) as f32 / 2.0);
    let (bw, bh) = ((r - l + 1) as f32, (b - t + 1) as f32);
    let size = bw.max(bh);
    // 本身就是（圆角）方块：超椭圆范围内几乎全不透明
    let (mut inside, mut solid) = (0, 0);
    let (mut lum, mut sum) = (0.0f32, 0.0f32);
    let mut edge = [0.0f32; 4];
    for y in t..=b {
        for x in l..=r {
            let f = sup((x as f32 + 0.5 - cx) / (size / 2.0), (y as f32 + 0.5 - cy) / (size / 2.0));
            let p = at(x, y);
            lum += p[0] * 0.07 + p[1] * 0.72 + p[2] * 0.21;
            sum += p[3];
            if f < 0.94 { inside += 1; if p[3] > 235.0 { solid += 1; } }
            if (0.86..0.96).contains(&f) && p[3] > 235.0 { for c in 0..4 { edge[c] += p[c]; } }
        }
    }
    let full = bw.min(bh) / size > 0.93 && solid as f32 > inside as f32 * 0.975;
    let half = n as f32 * (0.5 - PAD);
    let mid = n as f32 / 2.0;
    // 目标像素 → 源像素的比例；方块图标略微放大，盖住它自己的圆角
    let k = if full { size / (2.0 * half) * 0.97 } else { size / (2.0 * half * LOGO) };
    let light = lum / sum.max(1.0) > 0.86;
    let own: [f32; 3] = std::array::from_fn(|c| edge[c] * 255.0 / edge[3].max(1.0));
    let m = (k.ceil() as i32).clamp(1, 4);
    let bevel = n as f32 * 0.018;
    let mut o = vec![0u8; px.len()];
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (x as f32 + 0.5 - mid, y as f32 + 0.5 - mid);
            let a = cover(dx / half, dy / half, half);
            if a <= 0.0 { continue; }
            let v = (dy / half + 1.0) / 2.0;
            // 底色：方块图标用自己的边缘色，其余用白色（浅色图标用深色）
            let base = if full { own } else if light { [58.0 - 18.0 * v, 54.0 - 18.0 * v, 52.0 - 18.0 * v] } else { [255.0 - 14.0 * v, 255.0 - 16.0 * v, 255.0 - 17.0 * v] };
            // 缩小时按覆盖面积取平均，避免锯齿
            let mut s = [0.0f32; 4];
            for j in 0..m {
                for i in 0..m {
                    let f = |i: i32, c: f32, d: f32| c + d * k + ((i as f32 + 0.5) / m as f32 - 0.5) * k - 0.5;
                    let (fx, fy) = (f(i, cx, dx), f(j, cy, dy));
                    let (u, w) = (fx - fx.floor(), fy - fy.floor());
                    let (ix, iy) = (fx.floor() as i32, fy.floor() as i32);
                    let (p, q, g, h) = (at(ix, iy), at(ix + 1, iy), at(ix, iy + 1), at(ix + 1, iy + 1));
                    for c in 0..4 { s[c] += ((p[c] * (1.0 - u) + q[c] * u) * (1.0 - w) + (g[c] * (1.0 - u) + h[c] * u) * w) / (m * m) as f32; }
                }
            }
            // 顶部一线高光、底部一线暗边，让底板有厚度
            let near = cover(dx / half, (dy + bevel) / half, half) - cover(dx / half, (dy - bevel) / half, half);
            let i = ((y * n + x) * 4) as usize;
            for c in 0..3 {
                let mut q = s[c] + base[c] * (1.0 - s[3] / 255.0);
                q += if near > 0.0 { -q * near * 0.10 } else { (255.0 - q) * -near * 0.35 };
                o[i + c] = (q.clamp(0.0, 255.0) * a) as u8;
            }
            o[i + 3] = (255.0 * a) as u8;
        }
    }
    Some((n as u32, o))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn make(f: impl Fn(f32, f32) -> bool) -> Pixels { (64, (0..64 * 64).flat_map(|i| if f((i % 64) as f32 - 31.5, (i / 64) as f32 - 31.5) { [0, 0, 255, 255] } else { [0; 4] }).collect()) }
    fn at(p: &Pixels, x: usize, y: usize) -> [u8; 4] { p.1[(y * 64 + x) * 4..][..4].try_into().unwrap() }
    #[test]
    fn tones() {
        // 半透明红、不透明白：任何配色都不能超过自身不透明度（预乘），白色染色后仍是白
        let px = [0, 0, 128, 128, 255, 255, 255, 255, 0, 0, 0, 0];
        for k in 1..4u32 {
            LOOK.store(k << 24 | 0x0A84FF, Relaxed);
            let o = tone(&px).into_owned();
            assert!(o.chunks(4).all(|p| p[..3].iter().all(|c| *c <= p[3])), "{k} {o:?}");
            assert_eq!((o[3], o[7], &o[8..]), (128, 255, &[0u8; 4][..]));
            assert!(o[4] > 250);
            if k == 1 { assert!(o[0] == o[1] && o[1] == o[2]); }
        }
        LOOK.store(0, Relaxed);
        assert_eq!(&*tone(&px), &px);
    }
    #[test]
    fn shapes() {
        // 圆形图标放上白色底板；中心仍是原色，四角透明
        let p = tile(&make(|x, y| x * x + y * y < 900.0)).unwrap();
        assert_eq!(at(&p, 32, 32), [0, 0, 255, 255]);
        assert!(at(&p, 32, 6).iter().all(|c| *c > 220), "{:?}", at(&p, 32, 6));
        assert_eq!(at(&p, 1, 1), [0; 4]);
        // 方块图标铺满底板，不加白边
        let p = tile(&make(|x, y| x.abs() < 28.0 && y.abs() < 28.0)).unwrap();
        let e = at(&p, 32, 8);
        assert!(e[2] > 200 && e[0] < 60, "{e:?}");
        assert_eq!(at(&p, 2, 2), [0; 4]);
        // 空图标不处理
        assert!(tile(&make(|_, _| false)).is_none());
        // 即使源像素存在 rgb > a，底板输出也必须保持合法预乘（rgb <= a）
        let bad = (64, (0..64 * 64).flat_map(|i| { let (x, y) = ((i % 64) as f32 - 31.5, (i / 64) as f32 - 31.5); if x * x + y * y < 400.0 { [255, 200, 150, 80] } else { [0; 4] } }).collect());
        let p = tile(&bad).unwrap();
        assert!(p.1.chunks_exact(4).all(|px| px[..3].iter().all(|c| *c <= px[3])));
    }
}
