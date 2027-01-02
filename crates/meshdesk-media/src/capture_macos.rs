//! macOS 原生 CoreGraphics 显示器低拷贝采图后端（纯 C FFI，零新增依赖，兼容 Intel/Apple Silicon）。
//!
//! 直接从 `CGImage` 的 `CGDataProvider` 读取 BGRA8888 原始内存并经单遍向量化友好 swizzle 写入
//! `Vec<u8>`，避免 `xcap` 中间 `RgbaImage` 分配与二次拷贝；若权限受限或像素格式异常自动回退 `xcap`。

use std::ffi::c_void;

use anyhow::{Result, anyhow, bail};

use crate::capture::{CaptureOutcome, CapturedFrame};
use crate::capture_swizzle::bgra_strided_to_rgba_into;
use crate::input::MonitorBounds;

type CGDirectDisplayID = u32;
type CGImageRef = *const c_void;
type CGDataProviderRef = *const c_void;
type CFDataRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayCreateImage(display: CGDirectDisplayID) -> CGImageRef;
    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageGetHeight(image: CGImageRef) -> usize;
    fn CGImageGetBitsPerPixel(image: CGImageRef) -> usize;
    fn CGImageGetBytesPerRow(image: CGImageRef) -> usize;
    fn CGImageGetDataProvider(image: CGImageRef) -> CGDataProviderRef;
    fn CGDataProviderCopyData(provider: CGDataProviderRef) -> CFDataRef;
    fn CGImageRelease(image: CGImageRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
    fn CFDataGetLength(the_data: CFDataRef) -> isize;
    fn CFRelease(cf: *const c_void);
}

struct ImageGuard(CGImageRef);
impl Drop for ImageGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGImageRelease(self.0) };
        }
    }
}

struct CfGuard(CFDataRef);
impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

pub(crate) struct MacOsDisplayCapturer {
    display_id: CGDirectDisplayID,
}

impl MacOsDisplayCapturer {
    /// 按逻辑边界匹配目标 `CGDirectDisplayID`（未精确命中时回退主屏 ID）。
    pub(crate) fn for_bounds(target: MonitorBounds) -> Result<Self> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if err == 0 && count > 0 {
            let valid = (count as usize).min(ids.len());
            for &id in &ids[..valid] {
                let b = unsafe { CGDisplayBounds(id) };
                if b.origin.x.round() as i32 == target.origin_x
                    && b.origin.y.round() as i32 == target.origin_y
                    && b.size.width.round() as u16 == target.width
                    && b.size.height.round() as u16 == target.height
                {
                    return Ok(Self { display_id: id });
                }
            }
        }
        let main = unsafe { CGMainDisplayID() };
        if main == 0 {
            return Err(anyhow!("no active macOS CGDirectDisplayID"));
        }
        Ok(Self { display_id: main })
    }

    /// 单遍读取合成器 BGRA8888 原始内存并直接转换为紧凑 RGBA8。
    pub(crate) fn capture_frame(&mut self) -> Result<CaptureOutcome> {
        unsafe {
            let img = CGDisplayCreateImage(self.display_id);
            if img.is_null() {
                bail!("CGDisplayCreateImage returned null (screen recording permission or display asleep)");
            }
            let _img_guard = ImageGuard(img);

            let width = CGImageGetWidth(img);
            let height = CGImageGetHeight(img);
            let bpp = CGImageGetBitsPerPixel(img);
            let stride = CGImageGetBytesPerRow(img);
            if width == 0 || height == 0 || bpp != 32 || stride < width * 4 {
                bail!("unexpected CGImage layout: {width}x{height} bpp={bpp} stride={stride}");
            }

            let provider = CGImageGetDataProvider(img);
            if provider.is_null() {
                bail!("CGImageGetDataProvider returned null");
            }
            let cf_data = CGDataProviderCopyData(provider);
            if cf_data.is_null() {
                bail!("CGDataProviderCopyData returned null");
            }
            let _cf_guard = CfGuard(cf_data);

            let ptr = CFDataGetBytePtr(cf_data);
            let len = CFDataGetLength(cf_data).max(0) as usize;
            if ptr.is_null() || len < stride.saturating_mul(height.saturating_sub(1)) + width * 4 {
                bail!("CFData buffer too small: len={len} for {width}x{height} stride={stride}");
            }

            let src = std::slice::from_raw_parts(ptr, len);
            let mut rgba = Vec::with_capacity(width.saturating_mul(height).saturating_mul(4));
            if !bgra_strided_to_rgba_into(src, width, height, stride, &mut rgba) {
                bail!("failed to swizzle macOS BGRA frame");
            }
            Ok(CaptureOutcome::Frame(CapturedFrame {
                width,
                height,
                rgba,
            }))
        }
    }
}
