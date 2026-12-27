//! 跨平台电源管理（防息屏/远程唤醒）、Windows DPI 感知初始化与安全桌面（锁屏/UAC）状态探测。
//!
//! - Windows：通过 `user32` / `kernel32` 原生 FFI 实现 Per-Monitor DPI Aware v2、
//!   `SetThreadExecutionState` 防息屏断言与显示唤醒、以及 `OpenInputDesktop` 安全桌面探测；
//! - macOS：通过 `IOKit` / `CoreFoundation` 框架实现 `PreventUserIdleDisplaySleep` 断言与
//!   `IOPMAssertionDeclareUserActivity` 屏幕唤醒；
//! - Linux：安全无副作用空实现。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static LAST_WAKE_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 在进程启动最早期启用 Per-Monitor DPI Aware v2（仅 Windows 生效），
/// 确保 `xcap` 屏幕采集、虚拟桌面尺寸与 `SendInput` 绝对鼠标坐标处于统一的物理像素空间。
pub fn init_process_dpi_awareness() {
    #[cfg(target_os = "windows")]
    win_impl::init_process_dpi_awareness();
}

/// 探测当前活动输入桌面是否可被当前进程访问：
/// - Windows 处于锁屏（Winlogon）或 UAC 安全桌面时，普通用户态进程返回 `false`；
/// - 正常交互桌面及非 Windows 平台返回 `true`。
pub fn is_input_desktop_accessible() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_impl::is_input_desktop_accessible()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// 主动唤醒被控端显示器（带节流窗口 `min_interval_ms`，避免高频鼠标事件重复调用 OS API）。
pub fn wake_display_throttled(min_interval_ms: u64) {
    let now = now_ms();
    let prev = LAST_WAKE_MS.load(Ordering::Relaxed);
    if min_interval_ms > 0 && now.saturating_sub(prev) < min_interval_ms {
        return;
    }
    if LAST_WAKE_MS
        .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        wake_display_now();
    }
}

/// 立即向操作系统发送一次显示唤醒信号（用于主控端显式触发唤醒或新会话连入）。
pub fn wake_display_now() {
    #[cfg(target_os = "windows")]
    win_impl::wake_display();

    #[cfg(target_os = "macos")]
    macos_impl::wake_display();
}

/// 活跃远控会话期间的防息屏/防休眠 RAII 守卫：
/// - 建议在采图线程内创建与销毁（Windows `SetThreadExecutionState` 为线程级状态）；
/// - `Drop` 时自动释放电源断言，恢复系统正常节能策略。
pub struct DisplayAwakeGuard {
    #[cfg(target_os = "windows")]
    active: bool,
    #[cfg(target_os = "macos")]
    assertion_id: Option<u32>,
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    _private: (),
}

impl DisplayAwakeGuard {
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            let active = win_impl::acquire_awake_assertion();
            Self { active }
        }
        #[cfg(target_os = "macos")]
        {
            let assertion_id = macos_impl::acquire_awake_assertion();
            Self { assertion_id }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self { _private: () }
        }
    }
}

impl Drop for DisplayAwakeGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if self.active {
            win_impl::release_awake_assertion();
        }
        #[cfg(target_os = "macos")]
        if let Some(id) = self.assertion_id.take() {
            macos_impl::release_awake_assertion(id);
        }
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::ffi::c_void;

    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    const DESKTOP_READOBJECTS: u32 = 0x0001;

    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MONITORPOWER: usize = 0xF170;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: *mut c_void) -> i32;
        fn SetProcessDPIAware() -> i32;
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn SendMessageTimeoutW(
            h_wnd: *mut c_void,
            msg: u32,
            w_param: usize,
            l_param: isize,
            fu_flags: u32,
            u_timeout: u32,
            lpdw_result: *mut usize,
        ) -> isize;
    }

    pub fn init_process_dpi_awareness() {
        // SAFETY: Win32 进程初始化 API，无外部指针解引用，失败时安全回退至 SetProcessDPIAware。
        unsafe {
            let ok = SetProcessDpiAwarenessContext(
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 as *mut c_void,
            );
            if ok == 0 {
                let _ = SetProcessDPIAware();
            }
        }
    }

    pub fn acquire_awake_assertion() -> bool {
        // SAFETY: 线程级电源状态设置，无内存安全风险。
        let prev = unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)
        };
        prev != 0
    }

    pub fn release_awake_assertion() {
        // SAFETY: 清除当前线程持有的连续防息屏/防休眠标志。
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }

    pub fn wake_display() {
        // SAFETY: 重置空闲计时器并带 200ms 超时广播点亮显示器消息，避免窗口无响应时阻塞。
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            let mut result: usize = 0;
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST as *mut c_void,
                WM_SYSCOMMAND,
                SC_MONITORPOWER,
                -1,
                SMTO_ABORTIFHUNG,
                200,
                &raw mut result,
            );
        }
    }

    pub fn is_input_desktop_accessible() -> bool {
        // SAFETY: 仅查询当前活动输入桌面句柄并立即关闭。
        unsafe {
            let hdesk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if hdesk.is_null() {
                false
            } else {
                let _ = CloseDesktop(hdesk);
                true
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: *const c_void,
            assertion_level: u32,
            assertion_name: *const c_void,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionDeclareUserActivity(
            assertion_name: *const c_void,
            user_type: u32,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    struct CfString(*const c_void);

    impl CfString {
        fn from_str(s: &str) -> Option<Self> {
            // SAFETY: s.as_ptr() 在调用期间有效，CFStringCreateWithBytes 复制字节内容。
            let ptr = unsafe {
                CFStringCreateWithBytes(
                    std::ptr::null(),
                    s.as_ptr(),
                    s.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            if ptr.is_null() { None } else { Some(Self(ptr)) }
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: 仅在非空时释放由 CFStringCreateWithBytes 创建的对象。
            unsafe {
                CFRelease(self.0);
            }
        }
    }

    pub fn acquire_awake_assertion() -> Option<u32> {
        let kind = CfString::from_str("PreventUserIdleDisplaySleep")?;
        let name = CfString::from_str("MeshDesk active remote session")?;
        let mut id: u32 = 0;
        // SAFETY: 传入有效 CFStringRef 与可写 u32 指针。
        let ret = unsafe {
            IOPMAssertionCreateWithName(kind.0, K_IOPM_ASSERTION_LEVEL_ON, name.0, &raw mut id)
        };
        if ret == 0 { Some(id) } else { None }
    }

    pub fn release_awake_assertion(id: u32) {
        // SAFETY: 释放先前成功获取的 IOPMAssertionID。
        unsafe {
            let _ = IOPMAssertionRelease(id);
        }
    }

    pub fn wake_display() {
        let Some(name) = CfString::from_str("MeshDesk remote input wake") else {
            return;
        };
        let mut id: u32 = 0;
        // SAFETY: 声明一次本地用户活跃事件以唤醒已熄灭屏幕。
        unsafe {
            let ret = IOPMAssertionDeclareUserActivity(name.0, K_IOPM_USER_ACTIVE_LOCAL, &raw mut id);
            if ret == 0 && id != 0 {
                let _ = IOPMAssertionRelease(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awake_guard_and_throttled_wake_do_not_panic() {
        init_process_dpi_awareness();
        let _guard = DisplayAwakeGuard::acquire();
        wake_display_throttled(1000);
        // 在 CI/普通桌面环境下不应 panic
        let _accessible = is_input_desktop_accessible();
    }
}
