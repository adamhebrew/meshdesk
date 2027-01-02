//! 1080p / 4K 分跳性能基准与能力协商确定性测试（`target=bench` 可直接复现）。

use std::time::Instant;

use meshdesk_proto::{
    DEFAULT_VIDEO_FPS, MAX_VIDEO_FPS, VIDEO_CAP_GOP_STREAM_V1, VIDEO_CAP_H264, VIDEO_CAP_HEVC,
    VIDEO_CAP_HIGH_FPS_120, VideoCodecKind, negotiate_video_stream,
};

use crate::abr::{AdaptiveController, recommended_bitrate_kbps};
use crate::codec_backend::{
    CodecBackendCapabilities, CodecBackendKind, CodecBackendPreference,
    create_video_decoder_with_preference, create_video_encoder_with_preference,
};
use crate::convert::{ColorSpace, ScaleLutCache, rgba_to_i420_scaled_with_color_cached_into};

fn synthetic_frame_rgba(w: usize, h: usize, seed: u8) -> Vec<u8> {
    let mut buf = vec![0u8; w * h * 4];
    for (i, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = ((i.wrapping_mul(3) + seed as usize) & 0xFF) as u8;
        px[1] = ((i.wrapping_mul(5) + seed as usize) & 0xFF) as u8;
        px[2] = ((i.wrapping_mul(7) + seed as usize) & 0xFF) as u8;
        px[3] = 255;
    }
    buf
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
fn capability_mask_matches_hw_and_sw_limits() {
    let hw = CodecBackendCapabilities {
        kind: CodecBackendKind::MacosVideoToolbox,
        hardware_accelerated: true,
        supports_bt709_full: true,
        supports_dynamic_bitrate: true,
        supports_hevc_hw: true,
        max_fps: MAX_VIDEO_FPS,
    };
    let sw = CodecBackendCapabilities {
        kind: CodecBackendKind::OpenH264Software,
        hardware_accelerated: false,
        supports_bt709_full: true,
        supports_dynamic_bitrate: true,
        supports_hevc_hw: false,
        max_fps: DEFAULT_VIDEO_FPS,
    };

    let hw_caps = hw.to_video_caps_mask();
    let sw_caps = sw.to_video_caps_mask();
    assert_ne!(hw_caps & VIDEO_CAP_HEVC, 0);
    assert_ne!(hw_caps & VIDEO_CAP_HIGH_FPS_120, 0);
    assert_ne!(hw_caps & VIDEO_CAP_GOP_STREAM_V1, 0);
    assert_eq!(sw_caps & VIDEO_CAP_HEVC, 0);
    assert_eq!(sw_caps & VIDEO_CAP_HIGH_FPS_120, 0);
    assert_ne!(sw_caps & VIDEO_CAP_H264, 0);

    // 硬件端与纯软编端握手：自动降级 H.264 + 60fps，保留 Per-GoP 流
    let neg = negotiate_video_stream(hw_caps, sw_caps, 120, 50_000);
    assert_eq!(neg.codec, VideoCodecKind::H264);
    assert_eq!(neg.fps, 60);
    assert!(neg.gop_stream_enabled);
}

#[test]
fn abr_supports_4k_120fps_direct_and_caps_relay() {
    let br_4k_120 = recommended_bitrate_kbps(3840, 2160, 120, true);
    assert_eq!(br_4k_120, 50_000);
    let mut abr = AdaptiveController::new(br_4k_120, 120);
    assert_eq!(abr.current_fps(), 120);
    assert_eq!(abr.current_bitrate_kbps(), 50_000);

    // 切到中继后立刻压回 5500kbps 安全上限
    let relay_dec = abr.on_feedback(110.0, 60, 0, false);
    assert_eq!(relay_dec.bitrate_kbps, 5500);
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture bench_"]
fn bench_4k_and_1080p_pipeline_hops() {
    for &(label, w, h, frames, target_br) in &[
        ("1080p", 1920usize, 1080usize, 15u32, 8_000u32),
        ("4K", 3840usize, 2160usize, 10u32, 35_000u32),
    ] {
        let mut enc = create_video_encoder_with_preference(
            w,
            target_br,
            60,
            ColorSpace::Bt709Full,
            CodecBackendPreference::Auto,
        )
        .expect("init bench encoder");
        let mut dec = create_video_decoder_with_preference(CodecBackendPreference::Auto)
            .expect("init bench decoder");

        let mut csc_ms = Vec::with_capacity(frames as usize);
        let mut enc_ms = Vec::with_capacity(frames as usize);
        let mut dec_ms = Vec::with_capacity(frames as usize);
        let mut diff_ms = Vec::with_capacity(frames as usize);
        let mut lut = ScaleLutCache::default();
        let mut i420 = Vec::new();
        let mut reuse_rgba = vec![0u8; w * h * 4];
        let mut prev_rgba = vec![0u8; w * h * 4];
        let mut total_bytes = 0usize;

        for i in 0..frames {
            let rgba = synthetic_frame_rgba(w, h, (i.wrapping_mul(23)) as u8);

            let t0 = Instant::now();
            rgba_to_i420_scaled_with_color_cached_into(
                &rgba,
                w,
                h,
                w,
                h,
                ColorSpace::Bt709Full,
                &mut lut,
                &mut i420,
            );
            csc_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let t1 = Instant::now();
            let pkt = enc
                .encode_rgba_if_changed(&rgba, w, h, i == 0)
                .expect("encode")
                .expect("packet");
            enc_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
            total_bytes += pkt.data.len();

            let t2 = Instant::now();
            let dims = dec
                .decode_to_rgba_reuse((i + 1) as u64, &pkt.data, ColorSpace::Bt709Full, &mut reuse_rgba)
                .expect("decode");
            dec_ms.push(t2.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(dims, Some((w, h)));

            let t3 = Instant::now();
            let changed = prev_rgba
                .iter()
                .zip(reuse_rgba.iter())
                .filter(|(a, b)| a != b)
                .count();
            prev_rgba.copy_from_slice(&reuse_rgba);
            diff_ms.push(t3.elapsed().as_secs_f64() * 1000.0);
            assert!(changed > 0 || i > 0);
        }

        let avg_bytes = total_bytes / (frames as usize).max(1);
        let est_kbps_60 = (avg_bytes as f64 * 8.0 * 60.0) / 1000.0;
        let frame_mb = (w * h * 4) as f64 / (1024.0 * 1024.0);
        println!(
            "[BENCH {label} backend={}/{}] frame={frame_mb:.1}MB | csc P50/P95={:.2}/{:.2}ms | enc P50/P95/P99={:.2}/{:.2}/{:.2}ms | dec+rgba P50/P95/P99={:.2}/{:.2}/{:.2}ms | diff+copy P50/P95={:.2}/{:.2}ms | avg_pkt={avg_bytes}B (~{est_kbps_60:.0}kbps@60fps)",
            enc.backend_kind().as_str(),
            dec.backend_kind().as_str(),
            percentile_ms(&csc_ms, 0.50),
            percentile_ms(&csc_ms, 0.95),
            percentile_ms(&enc_ms, 0.50),
            percentile_ms(&enc_ms, 0.95),
            percentile_ms(&enc_ms, 0.99),
            percentile_ms(&dec_ms, 0.50),
            percentile_ms(&dec_ms, 0.95),
            percentile_ms(&dec_ms, 0.99),
            percentile_ms(&diff_ms, 0.50),
            percentile_ms(&diff_ms, 0.95),
        );
    }
}
