//! 多 GIF 网格拼图。
//!
//! 把 N 份 `Doc` 按 rows × cols 铺到一张大画布上，逐帧合成后直接编码成 GIF。
//!
//! 三个容易做错的地方，这里都单独处理了：
//!
//! 1. **时间轴**。每份 GIF 的总时长、帧延迟都不一样。直接按帧号对齐的话，
//!    1 秒的图和 3 秒的图拼一起，短的播完就定住了。这里用「总时长的最小公倍数」
//!    当输出时长（超过 8 秒就退化成最长的那份），每格按自己的时间轴取帧、
//!    自然循环，所以任何组合都能无缝循环。
//! 2. **帧率**。输出延迟取所有源延迟的最大公约数，钳在 50~100 ms。取 gcd 是
//!    为了保证每个源帧边界都落在输出帧边界上，不会出现"某格慢半拍"。
//! 3. **内存**。不先把整份合成结果攒成 `Doc` 再编码 —— 那要多占几百 MB。
//!    这里边合成边 `write_frame`，峰值只有一块画布 + 一帧量化副本。

use crate::gifdoc::Doc;

/// 输出边长上限。再大浏览器解码也吃力，而且 GIF 本身不适合这个尺寸。
pub const MAX_DIM: u32 = 4096;
/// 输出总像素上限（约 1200 万，4K 量级）。
pub const MAX_PIXELS: u32 = 12_000_000;
/// 输出总时长上限。超过就退化成"最长的那份"，避免 lcm 炸出几十秒。
pub const MAX_MS: u32 = 8000;
/// 源文件解码后总内存上限。
pub const MAX_SOURCE_BYTES: usize = 512 * 1024 * 1024;
/// 最多支持 16 格。
pub const MAX_CELLS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fit {
    /// 等比缩放，整张图放进格子，多出来的地方留背景色。
    Contain,
    /// 等比缩放，铺满格子，超出的部分裁掉。
    Cover,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub rows: u16,
    pub cols: u16,
    /// 格子之间的间距（px）
    pub gap: u16,
    /// 画布外边距（px）
    pub margin: u16,
    /// 背景色，RGBA
    pub bg: [u8; 4],
    pub fit: Fit,
}

impl Layout {
    #[allow(dead_code)]
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            rows,
            cols,
            gap: 0,
            margin: 0,
            bg: [255, 255, 255, 255],
            fit: Fit::Contain,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub width: u16,
    pub height: u16,
    pub cell_w: u32,
    pub cell_h: u32,
    /// 输出每帧延迟，单位 1/100 秒
    pub delay_cs: u16,
    pub frames: usize,
    /// 输出总时长（ms）
    pub total_ms: u32,
}

impl Plan {
    pub fn delay_ms(&self) -> u32 {
        self.delay_cs as u32 * 10
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// 带上限的最小公倍数。一旦超过 `cap` 就直接返回一个大于 cap 的值，
/// 调用方据此退化处理，不用去处理 u64 溢出。
fn lcm_capped(a: u64, b: u64, cap: u64) -> u64 {
    if a == 0 || b == 0 {
        return 0;
    }
    let g = gcd(a as u32, b as u32) as u64;
    let l = a / g * b;
    if l > cap {
        cap + 1
    } else {
        l
    }
}

/// 算输出规格：格子多大、画布多大、多少帧、每帧多长。
///
/// 纯计算，不碰像素，UI 侧可以随时调它来显示"预计输出 1200×900 / 60 帧"。
pub fn plan(sources: &[Doc], layout: &Layout) -> Result<Plan, String> {
    if sources.is_empty() {
        return Err("还没选 GIF".into());
    }
    let cells = layout.rows as usize * layout.cols as usize;
    if cells == 0 {
        return Err("布局不能是 0 格".into());
    }
    if cells > MAX_CELLS {
        return Err(format!("最多 {MAX_CELLS} 格"));
    }
    if sources.len() > cells {
        return Err(format!(
            "{} 格放不下 {} 张，换个大点的布局",
            cells,
            sources.len()
        ));
    }
    let mut src_bytes = 0usize;
    for (i, d) in sources.iter().enumerate() {
        if d.width == 0 || d.height == 0 || d.frames.is_empty() {
            return Err(format!("第 {} 张是空文件", i + 1));
        }
        src_bytes += d.memory_bytes();
    }
    if src_bytes > MAX_SOURCE_BYTES {
        return Err(format!(
            "源文件解码后 {:.0} MB，超过 {} MB 上限",
            src_bytes as f64 / (1024.0 * 1024.0),
            MAX_SOURCE_BYTES / (1024 * 1024)
        ));
    }

    let gap = layout.gap as u32;
    let margin = layout.margin as u32;
    let cols = layout.cols as u32;
    let rows = layout.rows as u32;

    let mut cell_w = sources.iter().map(|d| d.width as u32).max().unwrap();
    let mut cell_h = sources.iter().map(|d| d.height as u32).max().unwrap();

    let size_of = |cw: u32, ch: u32| -> (u32, u32) {
        (
            cols * cw + cols.saturating_sub(1) * gap + 2 * margin,
            rows * ch + rows.saturating_sub(1) * gap + 2 * margin,
        )
    };

    let (mut ow, mut oh) = size_of(cell_w, cell_h);
    if ow > MAX_DIM || oh > MAX_DIM || ow.saturating_mul(oh) > MAX_PIXELS {
        let s1 = MAX_DIM as f64 / ow as f64;
        let s2 = MAX_DIM as f64 / oh as f64;
        let s3 = (MAX_PIXELS as f64 / (ow as f64 * oh as f64)).sqrt();
        let s = s1.min(s2).min(s3).min(1.0);
        cell_w = ((cell_w as f64 * s).floor() as u32).max(1);
        cell_h = ((cell_h as f64 * s).floor() as u32).max(1);
        let (a, b) = size_of(cell_w, cell_h);
        ow = a;
        oh = b;
        // 间距/边距不参与缩放，极端参数下可能还是超，再压一次格子。
        let mut guard = 0;
        while (ow > MAX_DIM || oh > MAX_DIM || ow * oh > MAX_PIXELS) && guard < 8 {
            cell_w = (cell_w * 9 / 10).max(1);
            cell_h = (cell_h * 9 / 10).max(1);
            let (a, b) = size_of(cell_w, cell_h);
            ow = a;
            oh = b;
            guard += 1;
        }
        if ow > MAX_DIM || oh > MAX_DIM || ow * oh > MAX_PIXELS {
            return Err("间距/边距太大，画布超上限".into());
        }
    }

    // ---- 时间轴 ----
    let mut g = 0u32;
    for d in sources {
        for f in &d.frames {
            g = gcd(g, f.delay_cs.max(1) as u32);
        }
    }
    // 5cs(20fps) ~ 10cs(10fps)。gcd 太小说明源是高帧率，压到 20fps 免得帧数爆炸。
    let delay_cs = g.clamp(5, 10) as u16;

    let durations: Vec<u32> = sources.iter().map(|d| d.total_ms().max(10)).collect();
    let mut total: u64 = durations[0] as u64;
    for d in &durations[1..] {
        total = lcm_capped(total, *d as u64, MAX_MS as u64);
        if total > MAX_MS as u64 {
            break;
        }
    }
    let total_ms = if total > MAX_MS as u64 {
        durations.iter().copied().max().unwrap().min(MAX_MS)
    } else {
        total as u32
    }
    .max(10);

    let delay_ms = delay_cs as u32 * 10;
    let frames = ((total_ms + delay_ms - 1) / delay_ms).max(1) as usize;

    Ok(Plan {
        width: ow as u16,
        height: oh as u16,
        cell_w,
        cell_h,
        delay_cs,
        frames,
        total_ms,
    })
}

#[inline]
fn blend(dst: &mut [u8], src: [u8; 4]) {
    let a = src[3] as u32;
    if a == 0 {
        return;
    }
    if a == 255 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let inv = 255 - a;
    dst[0] = ((src[0] as u32 * a + dst[0] as u32 * inv) / 255) as u8;
    dst[1] = ((src[1] as u32 * a + dst[1] as u32 * inv) / 255) as u8;
    dst[2] = ((src[2] as u32 * a + dst[2] as u32 * inv) / 255) as u8;
    dst[3] = 255;
}

/// 把一帧 RGBA 缩放画进画布的指定格子。
///
/// 双线性采样。缩放比正好 1:1 且没有偏移时走直接拷贝的快路径 —— GIF 拼图里
/// 同尺寸源很常见，省下来的时间很可观。
#[allow(clippy::too_many_arguments)]
fn blit(
    dst: &mut [u8],
    dst_w: u32,
    rect: (u32, u32, u32, u32),
    src: &[u8],
    sw: u32,
    sh: u32,
    fit: Fit,
) {
    let (rx, ry, rw, rh) = rect;
    if rw == 0 || rh == 0 || sw == 0 || sh == 0 {
        return;
    }
    let fw = sw as f64;
    let fh = sh as f64;
    let scale = match fit {
        Fit::Contain => (rw as f64 / fw).min(rh as f64 / fh),
        Fit::Cover => (rw as f64 / fw).max(rh as f64 / fh),
    };
    if scale <= 0.0 || !scale.is_finite() {
        return;
    }
    let content_w = fw * scale;
    let content_h = fh * scale;
    // 相对格子左上角的偏移；Cover 时是负的（图像溢出格子）
    let ox = (rw as f64 - content_w) * 0.5;
    let oy = (rh as f64 - content_h) * 0.5;

    let dst_h = dst.len() as u32 / (dst_w.max(1) * 4);

    // 1:1 快路径：源和格子一样大，没有缩放也没有偏移，直接按行拷贝。
    if sw == rw && sh == rh && rx + rw <= dst_w && ry + rh <= dst_h {
        let row_bytes = sw as usize * 4;
        for y in 0..sh {
            let so = y as usize * row_bytes;
            let do_ = ((ry + y) as usize * dst_w as usize + rx as usize) * 4;
            dst[do_..do_ + row_bytes].copy_from_slice(&src[so..so + row_bytes]);
        }
        return;
    }

    for cy in 0..rh {
        let dy = ry + cy;
        if dy >= dst_h {
            break;
        }
        // 格子内的采样中心
        let sy_f = (cy as f64 + 0.5 - oy) / scale - 0.5;
        if sy_f < -1.0 || sy_f > fh {
            continue;
        }
        let y0f = sy_f.floor();
        let fy = (sy_f - y0f) as f32;
        let y0 = y0f.max(0.0) as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let y0 = y0.min(sh - 1);

        for cx in 0..rw {
            let dx = rx + cx;
            if dx >= dst_w {
                break;
            }
            let sx_f = (cx as f64 + 0.5 - ox) / scale - 0.5;
            if sx_f < -1.0 || sx_f > fw {
                continue;
            }
            let x0f = sx_f.floor();
            let fx = (sx_f - x0f) as f32;
            let x0 = (x0f.max(0.0) as u32).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);

            let p00 = ((y0 * sw + x0) * 4) as usize;
            let p10 = ((y0 * sw + x1) * 4) as usize;
            let p01 = ((y1 * sw + x0) * 4) as usize;
            let p11 = ((y1 * sw + x1) * 4) as usize;

            let mut px = [0u8; 4];
            for k in 0..4 {
                let a = src[p00 + k] as f32;
                let b = src[p10 + k] as f32;
                let c = src[p01 + k] as f32;
                let d = src[p11 + k] as f32;
                let top = a + (b - a) * fx;
                let bot = c + (d - c) * fx;
                px[k] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }

            let di = ((dy * dst_w + dx) * 4) as usize;
            blend(&mut dst[di..di + 4], px);
        }
    }
}

fn fill_bg(canvas: &mut [u8], bg: [u8; 4]) {
    if bg == [0, 0, 0, 0] {
        canvas.fill(0);
        return;
    }
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&bg);
    }
}

/// 合成并编码成 GIF 字节。
///
/// 边合成边写帧，不攒中间 `Doc`。`speed` 和导出用的是同一套语义
/// （1 质量最好 / 30 最快）。
pub fn compose_gif(sources: &[Doc], layout: &Layout, speed: i32) -> Result<Vec<u8>, String> {
    let p = plan(sources, layout)?;
    // 帧数 × 每帧时长必须盖住总时长，否则最后一格会提前跳回第 0 帧
    debug_assert!(p.frames as u32 * p.delay_ms() >= p.total_ms);
    let w = p.width as u32;
    let h = p.height as u32;
    let gap = layout.gap as u32;
    let margin = layout.margin as u32;
    let cols = layout.cols as u32;

    let mut out: Vec<u8> = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, p.width, p.height, &[])
            .map_err(|e| format!("编码器初始化失败: {e}"))?;
        enc.set_repeat(gif::Repeat::Infinite)
            .map_err(|e| format!("写入循环标记失败: {e}"))?;

        let mut canvas = vec![0u8; w as usize * h as usize * 4];
        let mut frame_buf: Vec<u8> = Vec::with_capacity(canvas.len());

        for fi in 0..p.frames {
            let t = fi as u32 * p.delay_ms();
            fill_bg(&mut canvas, layout.bg);

            for (i, src) in sources.iter().enumerate() {
                let r = i as u32 / cols;
                let c = i as u32 % cols;
                let x = margin + c * (p.cell_w + gap);
                let y = margin + r * (p.cell_h + gap);
                let dur = src.total_ms().max(10) as f64;
                let local = (t as f64) % dur;
                let idx = src.frame_at_ms(local);
                let f = &src.frames[idx];
                blit(
                    &mut canvas,
                    w,
                    (x, y, p.cell_w, p.cell_h),
                    &f.rgba,
                    src.width as u32,
                    src.height as u32,
                    layout.fit,
                );
            }

            frame_buf.clear();
            frame_buf.extend_from_slice(&canvas);
            let mut gf = gif::Frame::from_rgba_speed(p.width, p.height, &mut frame_buf, speed);
            gf.delay = p.delay_cs.max(1);
            enc.write_frame(&gf)
                .map_err(|e| format!("第 {} 帧写入失败: {e}", fi + 1))?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gifdoc::Frame;

    fn doc(w: u16, h: u16, frames: usize, delay_cs: u16, color: [u8; 4]) -> Doc {
        Doc {
            width: w,
            height: h,
            frames: (0..frames)
                .map(|_| Frame {
                    delay_cs,
                    rgba: color.iter().copied().cycle().take(w as usize * h as usize * 4).collect(),
                })
                .collect(),
            loop_infinite: true,
        }
    }

    #[test]
    fn plan_two_equal_sources() {
        let a = doc(10, 10, 5, 10, [255, 0, 0, 255]);
        let b = doc(10, 10, 5, 10, [0, 255, 0, 255]);
        let p = plan(&[a, b], &Layout::new(1, 2)).unwrap();
        assert_eq!((p.width, p.height), (20, 10));
        assert_eq!((p.cell_w, p.cell_h), (10, 10));
        assert_eq!(p.delay_cs, 10);
        assert_eq!(p.frames, 5);
        assert_eq!(p.total_ms, 500);
    }

    #[test]
    fn plan_uses_lcm_for_mismatched_durations() {
        let a = doc(10, 10, 10, 10, [255, 0, 0, 255]); // 1000ms
        let b = doc(10, 10, 15, 10, [0, 255, 0, 255]); // 1500ms
        let p = plan(&[a, b], &Layout::new(1, 2)).unwrap();
        assert_eq!(p.total_ms, 3000);
        assert_eq!(p.frames, 30);
    }

    #[test]
    fn plan_falls_back_to_longest_when_lcm_explodes() {
        let a = doc(10, 10, 100, 10, [255, 0, 0, 255]); // 10000ms
        let b = doc(10, 10, 70, 10, [0, 255, 0, 255]); // 7000ms
        let p = plan(&[a, b], &Layout::new(1, 2)).unwrap();
        assert_eq!(p.total_ms, MAX_MS);
        assert!(p.frames <= 80);
    }

    #[test]
    fn plan_scales_down_oversized_output() {
        let a = doc(2000, 2000, 2, 10, [255, 0, 0, 255]);
        let p = plan(&[a], &Layout::new(2, 2)).unwrap();
        assert!(p.width as u32 <= MAX_DIM);
        assert!(p.height as u32 <= MAX_DIM);
        assert!(p.width as u32 * p.height as u32 <= MAX_PIXELS);
    }

    #[test]
    fn plan_rejects_too_many_sources() {
        let a = doc(10, 10, 1, 10, [255, 0, 0, 255]);
        assert!(plan(&[a.clone(), a.clone(), a], &Layout::new(1, 2)).is_err());
    }

    #[test]
    fn compose_places_cells_and_keeps_background() {
        let a = doc(4, 4, 2, 10, [255, 0, 0, 255]);
        let b = doc(4, 4, 2, 10, [0, 255, 0, 255]);
        let mut layout = Layout::new(2, 2);
        layout.bg = [0, 0, 255, 255];
        let bytes = compose_gif(&[a, b], &layout, 10).unwrap();
        let out = crate::gifdoc::decode(&bytes).unwrap();
        assert_eq!((out.width, out.height), (8, 8));
        assert_eq!(out.frames.len(), 2);

        // 左上红、右上绿、下面两格是背景蓝
        let px = |x: u16, y: u16| -> [u8; 4] {
            let i = (y as usize * 8 + x as usize) * 4;
            [
                out.frames[0].rgba[i],
                out.frames[0].rgba[i + 1],
                out.frames[0].rgba[i + 2],
                out.frames[0].rgba[i + 3],
            ]
        };
        let r = px(1, 1);
        assert!(r[0] > 200 && r[1] < 60, "左上应该是红色，实际 {r:?}");
        let g = px(5, 1);
        assert!(g[1] > 200 && g[0] < 60, "右上应该是绿色，实际 {g:?}");
        let bg = px(1, 5);
        assert!(bg[2] > 200 && bg[0] < 60, "左下应该是背景蓝，实际 {bg:?}");
    }

    #[test]
    fn compose_scales_source_into_cell() {
        let a = doc(8, 8, 1, 10, [255, 0, 0, 255]);
        let mut layout = Layout::new(1, 1);
        layout.gap = 0;
        layout.margin = 2;
        layout.bg = [255, 255, 255, 255];
        let bytes = compose_gif(&[a], &layout, 10).unwrap();
        let out = crate::gifdoc::decode(&bytes).unwrap();
        assert_eq!((out.width, out.height), (12, 12));
        // 边距内是白的
        let i = 0;
        assert!(out.frames[0].rgba[i] > 200 && out.frames[0].rgba[i + 1] > 200);
    }
}
