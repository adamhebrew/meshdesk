use std::time::Instant;

use super::frame_pool::{FrameBufferPool, pack_xrgb_into_rgba};
use super::texture_presenter::compute_dirty_rect_rgba;

#[test]
fn pool_reuses_buffers_respects_cap_and_shrinks_cleanly() {
    let pool = FrameBufferPool::new(2);
    let b1 = pool.acquire(1024);
    let ptr1 = b1.as_ptr();
    assert_eq!(b1.len(), 1024);

    pool.release(b1);
    assert_eq!(pool.cached_count(), 1);

    // Re-acquiring same size reuses the exact allocation (zero heap alloc)
    let b1_again = pool.acquire(1024);
    assert_eq!(b1_again.as_ptr(), ptr1);
    assert_eq!(pool.cached_count(), 0);

    // Releasing more than max_buffers drops extras instead of growing unboundedly
    let b2 = pool.acquire(1024);
    let b3 = pool.acquire(1024);
    pool.release(b1_again);
    pool.release(b2);
    pool.release(b3);
    assert_eq!(pool.cached_count(), 2);

    let cleared = pool.shrink_unused();
    assert_eq!(cleared, 2);
    assert_eq!(pool.cached_count(), 0);
}

#[test]
fn pack_xrgb_into_rgba_writes_expected_channels() {
    let xrgb = [0x0012_3456u32, 0x00AB_CDEFu32];
    let mut rgba = vec![0u8; 8];
    pack_xrgb_into_rgba(&xrgb, &mut rgba);
    assert_eq!(rgba, [0x12, 0x34, 0x56, 0xFF, 0xAB, 0xCD, 0xEF, 0xFF]);
}

#[test]
fn compute_dirty_rect_rgba_handles_identical_partial_and_right_edge_pixel() {
    let (w, h) = (32, 16);
    let prev = vec![0x20u8; w * h * 4];
    let mut curr = prev.clone();

    // 1) Identical frame -> None (0 GPU upload)
    assert_eq!(compute_dirty_rect_rgba(&prev, &curr, w, h), None);

    // 2) Small 4x3 cursor box at (10, 5)
    for y in 5..8 {
        for x in 10..14 {
            curr[(y * w + x) * 4] = 0xFF;
        }
    }
    assert_eq!(compute_dirty_rect_rgba(&prev, &curr, w, h), Some([10, 5, 4, 3]));

    // 3) Single pixel at far-right column (31, 15)
    let mut right_edge = prev.clone();
    right_edge[(15 * w + 31) * 4 + 2] = 0xAA;
    assert_eq!(
        compute_dirty_rect_rgba(&prev, &right_edge, w, h),
        Some([31, 15, 1, 1])
    );
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_dirty_rect_diff_1080p() {
    let (w, h) = (1920, 1080);
    let prev = vec![0x33u8; w * h * 4];
    let identical = prev.clone();
    let mut cursor_moved = prev.clone();
    for y in 500..564 {
        for x in 900..964 {
            cursor_moved[(y * w + x) * 4] = 0xEE;
        }
    }

    let iters = 100u32;
    let t0 = Instant::now();
    for _ in 0..iters {
        assert!(compute_dirty_rect_rgba(&prev, &identical, w, h).is_none());
    }
    let identical_us = t0.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64;

    let t1 = Instant::now();
    for _ in 0..iters {
        assert_eq!(
            compute_dirty_rect_rgba(&prev, &cursor_moved, w, h),
            Some([900, 500, 64, 64])
        );
    }
    let cursor_us = t1.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64;

    println!(
        "[BENCH dirty_rect 1080p] identical={identical_us:.1}us | 64x64_cursor={cursor_us:.1}us"
    );
}
