use super::frame_pool::{FrameBufferPool, pack_xrgb_into_rgba};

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
