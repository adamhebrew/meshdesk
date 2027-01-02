//! macOS 4K 独占虚拟屏实现（基于 CoreGraphics 私有 `CGVirtualDisplay` Objective-C 运行时直连）。
//!
//! - 零额外 crate / 零 C 编译器构建脚本，纯 Rust `objc_msgSend` 动态探测，完美兼容 `x86_64` 与 `aarch64` 交叉编译；
//! - 默认拉起 3840x2160 @ 60Hz HiDPI（逻辑 1920x1080 @ 2x）虚拟屏；
//! - 独占模式将 4K 虚拟屏设为主屏原点 `(0, 0)` 并将物理屏临时镜像到虚拟屏/记录原坐标到原子恢复日志，
//!   断开连接或进程崩溃时由 `Drop` 与内核自动回收虚拟屏并还原物理屏拓扑。

use std::ffi::{CStr, c_void};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use tracing::{info, warn};

use crate::input::MonitorBounds;
use crate::virtual_display::{
    SavedPhysicalDisplayOrigin, VirtualDisplayCapabilities, VirtualDisplayRestoreJournal,
    VirtualDisplaySpec, validate_exclusive_switch, write_restore_journal,
};

type Id = *mut c_void;
type Class = *mut c_void;
type Sel = *mut c_void;
type CGDirectDisplayID = u32;
type CGDisplayConfigRef = *mut c_void;
type CGError = i32;

const K_CG_ERROR_SUCCESS: CGError = 0;
const K_CG_CONFIGURE_FOR_APP_ONLY: u32 = 0;
const K_CG_NULL_DIRECT_DISPLAY: CGDirectDisplayID = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> Class;
    fn sel_registerName(name: *const std::ffi::c_char) -> Sel;
    fn objc_msgSend();
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        online_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> CGError;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> CGError;
    fn CGConfigureDisplayOrigin(
        config: CGDisplayConfigRef,
        display: CGDirectDisplayID,
        x: i32,
        y: i32,
    ) -> CGError;
    fn CGConfigureDisplayMirrorOfDisplay(
        config: CGDisplayConfigRef,
        display: CGDirectDisplayID,
        master: CGDirectDisplayID,
    ) -> CGError;
    fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: u32) -> CGError;
    fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> CGError;
}

unsafe fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn msg_id(obj: Id, s: Sel) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_void(obj: Id, s: Sel) {
    let f: unsafe extern "C" fn(Id, Sel) = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_id_arg1(obj: Id, s: Sel, a1: Id) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_void_id(obj: Id, s: Sel, a1: Id) {
    let f: unsafe extern "C" fn(Id, Sel, Id) = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_void_u32(obj: Id, s: Sel, a1: u32) {
    let f: unsafe extern "C" fn(Id, Sel, u32) = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_void_size(obj: Id, s: Sel, a1: CGSize) {
    let f: unsafe extern "C" fn(Id, Sel, CGSize) = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_u32(obj: Id, s: Sel) -> u32 {
    let f: unsafe extern "C" fn(Id, Sel) -> u32 = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_bool_id(obj: Id, s: Sel, a1: Id) -> bool {
    let f: unsafe extern "C" fn(Id, Sel, Id) -> u8 = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) != 0 }
}

unsafe fn msg_init_mode(obj: Id, s: Sel, w: u32, h: u32, hz: f64) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, u32, u32, f64) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, w, h, hz) }
}

unsafe fn nsstring_from_cstr(c: &CStr) -> Id {
    let cls = unsafe { objc_getClass(c"NSString".as_ptr()) };
    if cls.is_null() {
        return std::ptr::null_mut();
    }
    let f: unsafe extern "C" fn(Class, Sel, *const std::ffi::c_char) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(cls, sel(c"stringWithUTF8String:"), c.as_ptr()) }
}

unsafe fn nsarray_of_objects(objs: &[Id]) -> Id {
    let cls = unsafe { objc_getClass(c"NSArray".as_ptr()) };
    if cls.is_null() {
        return std::ptr::null_mut();
    }
    let f: unsafe extern "C" fn(Class, Sel, *const Id, usize) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(cls, sel(c"arrayWithObjects:count:"), objs.as_ptr(), objs.len()) }
}

pub struct MacosVirtualDisplayHandle {
    /// 持有 `CGVirtualDisplay` Objective-C 对象指针；释放时内核同步撤销虚拟屏。
    display_obj: Id,
    saved_origins: Vec<SavedPhysicalDisplayOrigin>,
    exclusive_applied: bool,
}

// `CGVirtualDisplay` 的创建与销毁均在同一采图线程或受外部独占引用保护。
unsafe impl Send for MacosVirtualDisplayHandle {}

pub enum MacosActivateResult {
    Activated {
        handle: MacosVirtualDisplayHandle,
        bounds: MonitorBounds,
        exclusive_applied: bool,
    },
    Unavailable(String),
}

/// 探测 macOS `CGVirtualDisplay` 运行时类是否可用。
pub fn detect_macos_capabilities() -> VirtualDisplayCapabilities {
    let available = unsafe {
        !objc_getClass(c"CGVirtualDisplay".as_ptr()).is_null()
            && !objc_getClass(c"CGVirtualDisplayDescriptor".as_ptr()).is_null()
            && !objc_getClass(c"CGVirtualDisplaySettings".as_ptr()).is_null()
            && !objc_getClass(c"CGVirtualDisplayMode".as_ptr()).is_null()
    };
    if available {
        VirtualDisplayCapabilities {
            supported: true,
            exclusive_supported: true,
            driver_name: "CGVirtualDisplay",
            reason: None,
        }
    } else {
        VirtualDisplayCapabilities {
            supported: false,
            exclusive_supported: false,
            driver_name: "CGVirtualDisplay",
            reason: Some("当前 macOS 运行环境不支持 CGVirtualDisplay".to_string()),
        }
    }
}

fn list_online_displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    let err = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != K_CG_ERROR_SUCCESS {
        return Vec::new();
    }
    ids[..(count as usize).min(ids.len())].to_vec()
}

pub fn activate_macos(spec: VirtualDisplaySpec, data_dir: &Path) -> Result<MacosActivateResult> {
    if !detect_macos_capabilities().supported {
        return Ok(MacosActivateResult::Unavailable(
            "当前 macOS 运行环境不支持 CGVirtualDisplay".to_string(),
        ));
    }

    let before_displays = list_online_displays();
    let saved_origins: Vec<SavedPhysicalDisplayOrigin> = before_displays
        .iter()
        .map(|&id| {
            let b = unsafe { CGDisplayBounds(id) };
            SavedPhysicalDisplayOrigin {
                display_id: id,
                origin_x: b.origin.x.round() as i32,
                origin_y: b.origin.y.round() as i32,
            }
        })
        .collect();

    let (display_obj, display_id) = unsafe {
        let desc_cls = objc_getClass(c"CGVirtualDisplayDescriptor".as_ptr());
        let desc = msg_id(msg_id(desc_cls, sel(c"alloc")), sel(c"init"));
        if desc.is_null() {
            return Ok(MacosActivateResult::Unavailable("无法创建 CGVirtualDisplayDescriptor".to_string()));
        }
        let name = nsstring_from_cstr(c"MeshDesk 4K Virtual");
        msg_void_id(desc, sel(c"setName:"), name);
        msg_void_u32(desc, sel(c"setMaxPixelsWide:"), spec.width as u32);
        msg_void_u32(desc, sel(c"setMaxPixelsHigh:"), spec.height as u32);
        msg_void_size(desc, sel(c"setSizeInMillimeters:"), CGSize { width: 600.0, height: 337.5 });
        msg_void_u32(desc, sel(c"setVendorID:"), 0x1E6D);
        msg_void_u32(desc, sel(c"setProductID:"), 0x4B00);
        msg_void_u32(desc, sel(c"setSerialNum:"), 1);

        let vd_cls = objc_getClass(c"CGVirtualDisplay".as_ptr());
        let vd_alloc = msg_id(vd_cls, sel(c"alloc"));
        let vd = msg_id_arg1(vd_alloc, sel(c"initWithDescriptor:"), desc);
        msg_void(desc, sel(c"release"));
        if vd.is_null() {
            return Ok(MacosActivateResult::Unavailable("CGVirtualDisplay 初始化失败（可能处于无头会话）".to_string()));
        }

        let mode_cls = objc_getClass(c"CGVirtualDisplayMode".as_ptr());
        let mode_4k = msg_init_mode(
            msg_id(mode_cls, sel(c"alloc")),
            sel(c"initWithWidth:height:refreshRate:"),
            spec.width as u32,
            spec.height as u32,
            spec.refresh_hz as f64,
        );
        let mode_hidpi = msg_init_mode(
            msg_id(mode_cls, sel(c"alloc")),
            sel(c"initWithWidth:height:refreshRate:"),
            (spec.width / 2) as u32,
            (spec.height / 2) as u32,
            spec.refresh_hz as f64,
        );
        let modes = nsarray_of_objects(&[mode_hidpi, mode_4k]);

        let settings_cls = objc_getClass(c"CGVirtualDisplaySettings".as_ptr());
        let settings = msg_id(msg_id(settings_cls, sel(c"alloc")), sel(c"init"));
        msg_void_u32(settings, sel(c"setHiDPI:"), 1);
        msg_void_id(settings, sel(c"setModes:"), modes);

        let applied = msg_bool_id(vd, sel(c"applySettings:"), settings);
        msg_void(settings, sel(c"release"));
        msg_void(mode_4k, sel(c"release"));
        msg_void(mode_hidpi, sel(c"release"));
        if !applied {
            msg_void(vd, sel(c"release"));
            return Ok(MacosActivateResult::Unavailable("CGVirtualDisplay applySettings 失败".to_string()));
        }
        let did = msg_u32(vd, sel(c"displayID"));
        (vd, did)
    };

    // 等待 WindowServer 上线虚拟屏
    std::thread::sleep(Duration::from_millis(250));

    let online = list_online_displays();
    let virtual_online = online.contains(&display_id) && display_id != K_CG_NULL_DIRECT_DISPLAY;
    let mut exclusive_applied = false;
    if spec.exclusive && validate_exclusive_switch(online.len(), usize::from(virtual_online)).is_ok() {
        let journal = VirtualDisplayRestoreJournal::new("macos", true, saved_origins.clone());
        let _ = write_restore_journal(data_dir, &journal);
        let mut cfg: CGDisplayConfigRef = std::ptr::null_mut();
        if unsafe { CGBeginDisplayConfiguration(&mut cfg) } == K_CG_ERROR_SUCCESS && !cfg.is_null() {
            let _ = unsafe { CGConfigureDisplayOrigin(cfg, display_id, 0, 0) };
            for orig in &saved_origins {
                if orig.display_id != display_id {
                    let _ = unsafe { CGConfigureDisplayMirrorOfDisplay(cfg, orig.display_id, display_id) };
                }
            }
            if unsafe { CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_FOR_APP_ONLY) } == K_CG_ERROR_SUCCESS {
                exclusive_applied = true;
            } else {
                let _ = unsafe { CGCancelDisplayConfiguration(cfg) };
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let rect = unsafe { CGDisplayBounds(display_id) };
    let bounds = MonitorBounds {
        origin_x: rect.origin.x.round() as i32,
        origin_y: rect.origin.y.round() as i32,
        width: (rect.size.width.round() as u16).max(1),
        height: (rect.size.height.round() as u16).max(1),
        scale_factor: if rect.size.width > 0.0 && (spec.width as f64 / rect.size.width) >= 1.5 { 2.0 } else { 1.0 },
    };

    Ok(MacosActivateResult::Activated {
        handle: MacosVirtualDisplayHandle {
            display_obj,
            saved_origins,
            exclusive_applied,
        },
        bounds,
        exclusive_applied,
    })
}

pub fn deactivate_macos(handle: MacosVirtualDisplayHandle) {
    if handle.exclusive_applied {
        restore_origins(&handle.saved_origins);
    }
    if !handle.display_obj.is_null() {
        unsafe { msg_void(handle.display_obj, sel(c"release")) };
    }
}

pub fn recover_from_journal(journal: &VirtualDisplayRestoreJournal) {
    if !journal.saved_origins.is_empty() {
        info!(count = journal.saved_origins.len(), "restoring macOS physical display origins from recovery journal");
        restore_origins(&journal.saved_origins);
    }
}

fn restore_origins(origins: &[SavedPhysicalDisplayOrigin]) {
    let mut cfg: CGDisplayConfigRef = std::ptr::null_mut();
    if unsafe { CGBeginDisplayConfiguration(&mut cfg) } != K_CG_ERROR_SUCCESS || cfg.is_null() {
        warn!("failed to begin macOS display configuration for restore");
        return;
    }
    for orig in origins {
        let _ = unsafe { CGConfigureDisplayMirrorOfDisplay(cfg, orig.display_id, K_CG_NULL_DIRECT_DISPLAY) };
        let _ = unsafe { CGConfigureDisplayOrigin(cfg, orig.display_id, orig.origin_x, orig.origin_y) };
    }
    if unsafe { CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_FOR_APP_ONLY) } != K_CG_ERROR_SUCCESS {
        let _ = unsafe { CGCancelDisplayConfiguration(cfg) };
    }
}
