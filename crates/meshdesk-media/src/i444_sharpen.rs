//! 全色度 4:4:4 静止自动锐化与无损平面 RLE 编解码（Phase C：4K 小字零彩边）。
//!
//! - 运动阶段继续走硬件 4:2:0（60~120 fps 低延迟），画面静止超过 300ms 后自动补发 1 帧全色度 `I444` 锐化帧；
//! - 主控端也可在悬浮工具栏随时切换 `AutoSmart` / `Always444` / `Standard420`；
//! - 零新增外部依赖（纯 `MIT OR Apache-2.0`），客户端直接写入 `PlanarPixelFormat::I444` 交由 GPU Shader 直渲，
//!   全程不中断硬件 H.264/HEVC 解码器会话。

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use meshdesk_proto::ChromaMode;

use crate::convert::{ColorSpace, compute_target_dims};
use crate::planar::{PlanarFrameLayout, PlanarPixelFormat};

/// 4:4:4 锐化帧负载魔数与固定 8 字节头部：`["I4"][flags: u8][reserved: u8][width: u16 BE][height: u16 BE]`。
pub const I444_SHARPEN_MAGIC: [u8; 2] = *b"I4";
pub const I444_SHARPEN_HEADER_LEN: usize = 8;
const FLAG_BT709_FULL: u8 = 1 << 0;

/// 静止自动补发 4:4:4 锐化帧的默认延迟（300ms）。
pub const DEFAULT_STATIC_SHARPEN_DELAY: Duration = Duration::from_millis(300);
/// 单帧 4:4:4 锐化负载默认体积上限（6 MiB，严格低于 8 MiB 线协议上限；超预算自动回退 4:2:0）。
pub const DEFAULT_MAX_SHARPEN_BYTES: usize = 6 * 1024 * 1024;
/// 单帧 4:4:4 锐化负载最低体积预算（160 KiB，确保低码率下干净界面仍有机会锐化）。
pub const MIN_SHARPEN_BYTES: usize = 160 * 1024;
const MAX_SHARPEN_WIDTH: usize = 7680;
const MAX_SHARPEN_HEIGHT: usize = 4320;

/// 按当前 ABR 实时码率计算单帧 4:4:4 锐化负载字节预算（≤ 0.4s 链路带宽，钳位至 `160 KiB..=6 MiB`）。
/// 防止弱网或高熵壁纸场景下 4:4:4 帧体积过大触发 1.5s 发送超时与强制 IDR 风暴。
pub fn compute_sharpen_byte_budget(bitrate_kbps: u32) -> usize {
    (bitrate_kbps as usize)
        .saturating_mul(50)
        .clamp(MIN_SHARPEN_BYTES, DEFAULT_MAX_SHARPEN_BYTES)
}

#[inline(always)]
fn rgb_to_yuv_pixel(r: i32, g: i32, b: i32, color_space: ColorSpace) -> (u8, u8, u8) {
    match color_space {
        ColorSpace::Bt709Full => {
            let y = ((54 * r + 183 * g + 19 * b + 128) >> 8).clamp(0, 255) as u8;
            let u = (((-29 * r - 99 * g + 128 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            let v = (((128 * r - 116 * g - 12 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            (y, u, v)
        }
        ColorSpace::Bt601Studio => {
            let y = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
            let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            (y, u, v)
        }
    }
}

/// 将 RGBA8 帧（可选缩放）转换为紧凑全色度三平面 `I444`（`Y: W×H`, `U: W×H`, `V: W×H`）。
pub fn rgba_to_i444_scaled_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    color_space: ColorSpace,
    out_i444: &mut Vec<u8>,
) -> Option<PlanarFrameLayout> {
    if src_w == 0
        || src_h == 0
        || dst_w < 2
        || dst_h < 2
        || rgba.len() < src_w.saturating_mul(src_h).saturating_mul(4)
    {
        return None;
    }
    let layout = PlanarFrameLayout {
        format: PlanarPixelFormat::I444,
        width: dst_w,
        height: dst_h,
        color_space,
    };
    let plane_len = layout.y_len();
    let total = layout.total_bytes();
    if out_i444.len() != total {
        out_i444.resize(total, 0);
    }
    let (y_plane, uv) = out_i444.split_at_mut(plane_len);
    let (u_plane, v_plane) = uv.split_at_mut(plane_len);

    if src_w == dst_w && src_h == dst_h {
        for (((px, y_dst), u_dst), v_dst) in rgba[..plane_len * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(y_plane.iter_mut())
            .zip(u_plane.iter_mut())
            .zip(v_plane.iter_mut())
        {
            let (y, u, v) =
                rgb_to_yuv_pixel(px[0] as i32, px[1] as i32, px[2] as i32, color_space);
            *y_dst = y;
            *u_dst = u;
            *v_dst = v;
        }
        return Some(layout);
    }

    let src_stride = src_w * 4;
    if src_w >= dst_w && src_h >= dst_h {
        for dy in 0..dst_h {
            let y0 = (dy * src_h) / dst_h;
            let y1 = (((dy + 1) * src_h) / dst_h).clamp(y0 + 1, src_h);
            let row_off = dy * dst_w;
            for dx in 0..dst_w {
                let x0 = (dx * src_w) / dst_w;
                let x1 = (((dx + 1) * src_w) / dst_w).clamp(x0 + 1, src_w);
                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                let count = ((x1 - x0) * (y1 - y0)) as u32;
                for sy in y0..y1 {
                    let row = &rgba[sy * src_stride + x0 * 4..sy * src_stride + x1 * 4];
                    for px in row.as_chunks::<4>().0 {
                        r_sum += px[0] as u32;
                        g_sum += px[1] as u32;
                        b_sum += px[2] as u32;
                    }
                }
                let half = count >> 1;
                let (y, u, v) = rgb_to_yuv_pixel(
                    ((r_sum + half) / count) as i32,
                    ((g_sum + half) / count) as i32,
                    ((b_sum + half) / count) as i32,
                    color_space,
                );
                y_plane[row_off + dx] = y;
                u_plane[row_off + dx] = u;
                v_plane[row_off + dx] = v;
            }
        }
    } else {
        for dy in 0..dst_h {
            let sy = (dy * src_h) / dst_h;
            let srow = &rgba[sy * src_stride..(sy + 1) * src_stride];
            let row_off = dy * dst_w;
            for dx in 0..dst_w {
                let off = ((dx * src_w) / dst_w) * 4;
                let (y, u, v) = rgb_to_yuv_pixel(
                    srow[off] as i32,
                    srow[off + 1] as i32,
                    srow[off + 2] as i32,
                    color_space,
                );
                y_plane[row_off + dx] = y;
                u_plane[row_off + dx] = u;
                v_plane[row_off + dx] = v;
            }
        }
    }
    Some(layout)
}

/// 面向桌面 UI / 代码编辑器的极速 PackBits 平面游程压缩（带体积预算早停）。
fn packbits_encode_bounded(src: &[u8], out: &mut Vec<u8>, max_out: usize) -> bool {
    let n = src.len();
    let mut i = 0usize;
    while i < n {
        // 检测连续相同字节游程（长度 >= 3 时编码为 2 字节控制段，最多 129 字节）
        let val = src[i];
        let mut run = 1usize;
        while i + run < n && run < 129 && src[i + run] == val {
            run += 1;
        }
        if run >= 3 {
            if out.len() + 2 > max_out {
                return false;
            }
            out.push((128 + (run - 2)) as u8);
            out.push(val);
            i += run;
            continue;
        }

        // 收集字面量段（最多 128 字节），遇到 >= 3 字节相同游程时切分
        let lit_start = i;
        i += 1;
        while i < n && (i - lit_start) < 128 {
            if i + 2 < n && src[i] == src[i + 1] && src[i] == src[i + 2] {
                break;
            }
            i += 1;
        }
        let lit_len = i - lit_start;
        if out.len() + 1 + lit_len > max_out {
            return false;
        }
        out.push((lit_len - 1) as u8);
        out.extend_from_slice(&src[lit_start..i]);
    }
    true
}

/// 解码 PackBits 字节流并精确填充目标平面缓冲，严格校验边界防止恶意/截断包越界。
fn packbits_decode_exact(src: &[u8], dst: &mut [u8]) -> Result<()> {
    let mut si = 0usize;
    let mut di = 0usize;
    while si < src.len() && di < dst.len() {
        let ctrl = src[si];
        si += 1;
        if ctrl < 128 {
            let len = (ctrl as usize) + 1;
            if si + len > src.len() || di + len > dst.len() {
                bail!("i444 sharpen literal run out of bounds");
            }
            dst[di..di + len].copy_from_slice(&src[si..si + len]);
            si += len;
            di += len;
        } else {
            let len = (ctrl as usize - 128) + 2;
            if si >= src.len() || di + len > dst.len() {
                bail!("i444 sharpen repeat run out of bounds");
            }
            let val = src[si];
            si += 1;
            dst[di..di + len].fill(val);
            di += len;
        }
    }
    if di != dst.len() {
        bail!("i444 sharpen stream truncated: decoded {di}/{} bytes", dst.len());
    }
    Ok(())
}

/// 将一帧 RGBA8 桌面画面编码为无损全色度 4:4:4 锐化帧数据包（超体积预算时返回 `None` 以便回退 4:2:0）。
pub fn encode_i444_sharpen_rgba(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    max_width: usize,
    color_space: ColorSpace,
    max_bytes: usize,
    scratch_i444: &mut Vec<u8>,
) -> Option<(u16, u16, Vec<u8>)> {
    let (dst_w, dst_h) = compute_target_dims(src_w, src_h, max_width);
    if dst_w > MAX_SHARPEN_WIDTH || dst_h > MAX_SHARPEN_HEIGHT {
        return None;
    }
    let layout = rgba_to_i444_scaled_into(
        rgba,
        src_w,
        src_h,
        dst_w,
        dst_h,
        color_space,
        scratch_i444,
    )?;
    let budget = max_bytes.max(I444_SHARPEN_HEADER_LEN + 64);
    let mut pkt = Vec::with_capacity((layout.total_bytes() / 8).min(budget).max(1024));
    let flags = if color_space == ColorSpace::Bt709Full {
        FLAG_BT709_FULL
    } else {
        0
    };
    pkt.extend_from_slice(&I444_SHARPEN_MAGIC);
    pkt.push(flags);
    pkt.push(0);
    pkt.extend_from_slice(&(dst_w as u16).to_be_bytes());
    pkt.extend_from_slice(&(dst_h as u16).to_be_bytes());
    if !packbits_encode_bounded(&scratch_i444[..layout.total_bytes()], &mut pkt, budget) {
        return None;
    }
    Some((dst_w as u16, dst_h as u16, pkt))
}

/// 将收到的 4:4:4 锐化帧直接解码为紧凑 `PlanarPixelFormat::I444` 缓冲（供 GPU Shader 直接上传渲染）。
pub fn decode_i444_sharpen_into(payload: &[u8], out: &mut Vec<u8>) -> Result<PlanarFrameLayout> {
    if payload.len() < I444_SHARPEN_HEADER_LEN || payload[0..2] != I444_SHARPEN_MAGIC {
        bail!("invalid i444 sharpen packet header");
    }
    let flags = payload[2];
    let width = u16::from_be_bytes([payload[4], payload[5]]) as usize;
    let height = u16::from_be_bytes([payload[6], payload[7]]) as usize;
    if !(2..=MAX_SHARPEN_WIDTH).contains(&width) || !(2..=MAX_SHARPEN_HEIGHT).contains(&height) {
        bail!("invalid i444 sharpen dimensions: {width}x{height}");
    }
    let color_space = if (flags & FLAG_BT709_FULL) != 0 {
        ColorSpace::Bt709Full
    } else {
        ColorSpace::Bt601Studio
    };
    let layout = PlanarFrameLayout {
        format: PlanarPixelFormat::I444,
        width,
        height,
        color_space,
    };
    let total = layout.total_bytes();
    if out.len() != total {
        out.resize(total, 0);
    }
    packbits_decode_exact(&payload[I444_SHARPEN_HEADER_LEN..], &mut out[..total])?;
    Ok(layout)
}

/// 4:4:4 锐化帧调度状态机：
/// - `AutoSmart`：运动期不阻塞 4:2:0，画面连续静止达到 `delay`（默认 300ms）后补发 1 帧无损 4:4:4；
/// - `Always444`：每次画面变更优先直发 4:4:4（超预算时回退 4:2:0 并仍可在静止后补发）；
/// - `Standard420`：完全关闭 4:4:4 补帧。
#[derive(Debug, Clone)]
pub struct StaticSharpenScheduler {
    mode: ChromaMode,
    delay: Duration,
    last_motion_at: Option<Instant>,
    sharpened_current_still: bool,
}

impl StaticSharpenScheduler {
    pub fn new(delay: Duration) -> Self {
        Self {
            mode: ChromaMode::AutoSmart,
            delay,
            last_motion_at: None,
            sharpened_current_still: false,
        }
    }

    pub fn mode(&self) -> ChromaMode {
        self.mode
    }

    /// 切换模式；切换到 `AutoSmart`/`Always444` 时允许对当前静止画面立即补发一次锐化帧。
    pub fn set_mode(&mut self, mode: ChromaMode, now: Instant) {
        if self.mode != mode {
            self.mode = mode;
            if mode != ChromaMode::Standard420 {
                self.sharpened_current_still = false;
                self.last_motion_at = Some(now.checked_sub(self.delay).unwrap_or(now));
            }
        }
    }

    /// 收到变更帧时调用；返回 `true` 表示当前处于 `Always444` 模式、应优先尝试直发 4:4:4。
    pub fn on_motion_frame(&mut self, now: Instant) -> bool {
        self.last_motion_at = Some(now);
        self.sharpened_current_still = false;
        self.mode == ChromaMode::Always444
    }

    /// 当运动帧已直接发出 4:4:4 时标记当前画面已锐化，避免 300ms 后重复补发。
    pub fn mark_sharpened(&mut self) {
        self.sharpened_current_still = true;
    }

    /// 画面静止时调用；若达到 300ms 延迟且尚未锐化则消耗一次触发机会并返回 `true`。
    pub fn should_sharpen_still(&mut self, now: Instant) -> bool {
        if self.mode == ChromaMode::Standard420 || self.sharpened_current_still {
            return false;
        }
        let Some(since) = self.last_motion_at else {
            return false;
        };
        if now.saturating_duration_since(since) >= self.delay {
            self.sharpened_current_still = true;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planar::planar_to_rgba8_into;

    #[test]
    fn i444_sharpen_preserves_1px_red_and_blue_code_text_without_chroma_bleed() {
        // 构造深色编辑器背景 + 1px 纯红/纯蓝高对比代码笔画（4:2:0 下会产生严重色度模糊，4:4:4 必须无损还原）
        let (w, h) = (128usize, 64usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                let (r, g, b) = if (y == 11 || y == 13) && (10..110).contains(&x) && x % 2 == 1 {
                    (255u8, 40, 40)
                } else if (y == 25 || y == 27) && (10..110).contains(&x) && x % 2 == 0 {
                    (50, 140, 255)
                } else {
                    (24, 28, 36)
                };
                rgba[off] = r;
                rgba[off + 1] = g;
                rgba[off + 2] = b;
                rgba[off + 3] = 255;
            }
        }

        let mut scratch = Vec::new();
        let (ew, eh, pkt) = encode_i444_sharpen_rgba(
            &rgba,
            w,
            h,
            0,
            ColorSpace::Bt709Full,
            DEFAULT_MAX_SHARPEN_BYTES,
            &mut scratch,
        )
        .expect("encode i444 sharpen");
        assert_eq!((ew as usize, eh as usize), (w, h));
        // 代码界面扁平区域占比高，压缩率应显著优于原始 3*W*H
        assert!(
            pkt.len() * 4 < w * h * 3,
            "expected >4x RLE compression on code UI, got {} vs {}",
            pkt.len(),
            w * h * 3
        );

        let mut decoded_planar = Vec::new();
        let layout = decode_i444_sharpen_into(&pkt, &mut decoded_planar).expect("decode i444");
        assert_eq!(layout.format, PlanarPixelFormat::I444);
        assert_eq!(layout.color_space, ColorSpace::Bt709Full);
        assert_eq!(decoded_planar.len(), w * h * 3);

        let mut roundtrip_rgba = Vec::new();
        assert!(planar_to_rgba8_into(&decoded_planar, layout, &mut roundtrip_rgba));
        assert_eq!(roundtrip_rgba.len(), rgba.len());

        let mut max_err = 0i32;
        for (a, b) in rgba.iter().zip(roundtrip_rgba.iter()) {
            max_err = max_err.max((*a as i32 - *b as i32).abs());
        }
        assert!(
            max_err <= 3,
            "4:4:4 roundtrip max channel error {max_err} > 3 (chroma bleed detected)"
        );
    }

    #[test]
    fn i444_sharpen_respects_budget_and_rejects_corrupt_packets() {
        let (w, h) = (64usize, 64usize);
        let mut noisy = vec![0u8; w * h * 4];
        for (i, b) in noisy.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(73) ^ (i >> 3)) & 0xFF) as u8;
        }
        let mut scratch = Vec::new();
        // 极小预算应触发早停并返回 None，安全回退 4:2:0
        assert!(
            encode_i444_sharpen_rgba(&noisy, w, h, 0, ColorSpace::Bt709Full, 128, &mut scratch)
                .is_none()
        );

        let mut out = Vec::new();
        assert!(decode_i444_sharpen_into(b"BAD", &mut out).is_err());
        assert!(decode_i444_sharpen_into(&[b'I', b'4', 1, 0, 0, 16, 0, 16, 128], &mut out).is_err());
    }

    #[test]
    fn static_sharpen_scheduler_triggers_after_300ms_and_honors_modes() {
        let t0 = Instant::now();
        let mut sched = StaticSharpenScheduler::new(DEFAULT_STATIC_SHARPEN_DELAY);
        assert_eq!(sched.mode(), ChromaMode::AutoSmart);
        assert!(!sched.on_motion_frame(t0));
        assert!(!sched.should_sharpen_still(t0 + Duration::from_millis(299)));
        assert!(sched.should_sharpen_still(t0 + Duration::from_millis(300)));
        // 同一静止画面只补发 1 次
        assert!(!sched.should_sharpen_still(t0 + Duration::from_millis(600)));

        // 新运动帧重置计时器
        assert!(!sched.on_motion_frame(t0 + Duration::from_millis(700)));
        assert!(sched.should_sharpen_still(t0 + Duration::from_millis(1000)));

        // Standard420 永不触发
        sched.set_mode(ChromaMode::Standard420, t0 + Duration::from_millis(1100));
        assert!(!sched.on_motion_frame(t0 + Duration::from_millis(1200)));
        assert!(!sched.should_sharpen_still(t0 + Duration::from_millis(2000)));

        // Always444 每帧运动均返回 true，标记已锐化后不重复补发
        sched.set_mode(ChromaMode::Always444, t0 + Duration::from_millis(2100));
        assert!(sched.on_motion_frame(t0 + Duration::from_millis(2200)));
        sched.mark_sharpened();
        assert!(!sched.should_sharpen_still(t0 + Duration::from_millis(3000)));
    }

    #[test]
    fn sharpen_byte_budget_tracks_abr_bitrate_and_clamps() {
        assert_eq!(compute_sharpen_byte_budget(0), MIN_SHARPEN_BYTES);
        assert_eq!(compute_sharpen_byte_budget(1_000), MIN_SHARPEN_BYTES);
        assert_eq!(compute_sharpen_byte_budget(10_000), 500_000);
        assert_eq!(compute_sharpen_byte_budget(50_000), 2_500_000);
        assert_eq!(compute_sharpen_byte_budget(200_000), DEFAULT_MAX_SHARPEN_BYTES);
    }
}
