//! 跨平台电源管理（防息屏/远程唤醒）、Windows DPI 感知初始化、安全桌面切换（Winlogon/UAC）、
//! Windows `SendSAS`（Ctrl+Alt+Del）以及 macOS 锁屏/Secure Event Input 探测。
//!
//! - Windows：通过 `user32` / `kernel32` / `sas.dll` 原生 FFI 实现 Per-Monitor DPI Aware v2、
//!   `SetThreadExecutionState` 防息屏断言与显示唤醒、`OpenInputDesktop`/`SetThreadDesktop`
//!   安全桌面切换以及 `SendSAS(FALSE)`；
//! - macOS：通过 `IOKit` / `CoreFoundation` / `CoreGraphics` / `Carbon` 框架实现
//!   `PreventUserIdleDisplaySleep` 断言、`IOPMAssertionDeclareUserActivity` 唤醒、
//!   `CGSessionCopyCurrentDictionary` (`CGSSessionScreenIsLocked`) 锁屏探测与
//!   `IsSecureEventInputEnabled` 密码框拦截探测；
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
/// - Windows 处于锁屏（Winlogon）或 UAC 安全桌面且当前进程无权访问时返回 `false`；
/// - macOS 处于锁屏（`CGSSessionScreenIsLocked`）或安全输入模式（`IsSecureEventInputEnabled`）时返回 `false`；
/// - 正常交互桌面及其他平台返回 `true`。
pub fn is_input_desktop_accessible() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_impl::is_input_desktop_accessible()
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::is_input_desktop_accessible()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        true
    }
}

/// 将当前调用线程切换到操作系统最新的活动输入桌面（仅 Windows 生效）。
/// - 当进程以 `LocalSystem` 运行在活动控制台会话时，可无缝跟随 `Default` ↔ `Winlogon`（锁屏/登录/UAC）切换；
/// - 仅在活动输入桌面名称发生变化时才调用 `SetThreadDesktop`，避免每帧/每次键鼠注入产生句柄抖动；
/// - 返回 `true` 表示已绑定到活动输入桌面（或无需切换），`false` 表示无权限打开目标输入桌面。
pub fn attach_thread_to_active_input_desktop() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_impl::attach_thread_to_active_input_desktop()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// 向操作系统发送安全注意序列 SAS（`Ctrl+Alt+Del`，仅 Windows `LocalSystem` 服务或启用 `SoftwareSASGeneration` 时生效）。
pub fn send_secure_attention_sequence() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        win_impl::send_sas()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("SendSAS (Ctrl+Alt+Del) 仅支持 Windows 被控端".to_string())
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
    const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
    const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
    const DESKTOP_ALL_ACCESS_BASIC: u32 = 0x01FF;
    const UOI_NAME: i32 = 2;

    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MONITORPOWER: usize = 0xF170;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
        fn GetCurrentThreadId() -> u32;
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: *mut c_void) -> i32;
        fn SetProcessDPIAware() -> i32;
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn GetThreadDesktop(dw_thread_id: u32) -> *mut c_void;
        fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn GetUserObjectInformationW(
            h_obj: *mut c_void,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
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

    unsafe fn desktop_name(hdesk: *mut c_void) -> Option<String> {
        if hdesk.is_null() {
            return None;
        }
        let mut buf = [0u16; 128];
        let mut needed: u32 = 0;
        let ok = unsafe {
            GetUserObjectInformationW(
                hdesk,
                UOI_NAME,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * std::mem::size_of::<u16>()) as u32,
                &raw mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    pub fn attach_thread_to_active_input_desktop() -> bool {
        // SAFETY: 打开当前活动输入桌面并与线程当前桌面比对，仅在切换时调用 SetThreadDesktop。
        unsafe {
            let mut input_desk = OpenInputDesktop(0, 0, DESKTOP_ALL_ACCESS_BASIC);
            if input_desk.is_null() {
                input_desk = OpenInputDesktop(
                    0,
                    0,
                    DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP,
                );
            }
            if input_desk.is_null() {
                return false;
            }
            let cur_desk = GetThreadDesktop(GetCurrentThreadId());
            let same_name = match (desktop_name(cur_desk), desktop_name(input_desk)) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                _ => false,
            };
            if same_name {
                let _ = CloseDesktop(input_desk);
                return true;
            }
            let switched = SetThreadDesktop(input_desk) != 0;
            let _ = CloseDesktop(input_desk);
            switched
        }
    }

    pub fn send_sas() -> Result<(), String> {
        type SendSasFn = unsafe extern "system" fn(i32);
        let dll_wide: Vec<u16> = "sas.dll\0".encode_utf16().collect();
        // SAFETY: 动态加载系统 sas.dll 并调用标准导出函数 SendSAS(FALSE)。
        unsafe {
            let module = LoadLibraryW(dll_wide.as_ptr());
            if module.is_null() {
                return Err("无法加载系统 sas.dll".to_string());
            }
            let proc = GetProcAddress(module, c"SendSAS".as_ptr().cast::<u8>());
            if proc.is_null() {
                let _ = FreeLibrary(module);
                return Err("sas.dll 中未找到 SendSAS 导出函数".to_string());
            }
            let send_sas_fn: SendSasFn = std::mem::transmute(proc);
            // asUser = FALSE (0)：由 LocalSystem 服务/控制台特权代理调用
            send_sas_fn(0);
            let _ = FreeLibrary(module);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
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
        fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: *const c_void) -> u8;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(
            number: *const c_void,
            the_type: isize,
            value_ptr: *mut c_void,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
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

    /// 通过 `CGSessionCopyCurrentDictionary` 读取 `CGSSessionScreenIsLocked` 判断 macOS 是否处于锁屏态。
    fn is_screen_locked() -> bool {
        let Some(key) = CfString::from_str("CGSSessionScreenIsLocked") else {
            return false;
        };
        // SAFETY: 读取只读会话字典并在返回前释放其引用。
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return false;
            }
            let val = CFDictionaryGetValue(dict, key.0);
            let locked = if val.is_null() {
                false
            } else {
                let tid = CFGetTypeID(val);
                if tid == CFBooleanGetTypeID() {
                    CFBooleanGetValue(val) != 0
                } else if tid == CFNumberGetTypeID() {
                    let mut num: i32 = 0;
                    CFNumberGetValue(
                        val,
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw mut num) as *mut c_void,
                    ) != 0
                        && num != 0
                } else {
                    false
                }
            };
            CFRelease(dict);
            locked
        }
    }

    /// 探测 macOS 当前桌面是否可被正常采集与输入（排除锁屏态及系统密码框 Secure Event Input 态）。
    pub fn is_input_desktop_accessible() -> bool {
        if is_screen_locked() {
            return false;
        }
        // SAFETY: 无参数系统只读查询，返回非零表示系统正在拦截非特权键盘输入（如锁屏/授权密码框）。
        let secure_input = unsafe { IsSecureEventInputEnabled() != 0 };
        !secure_input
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
        let _attached = attach_thread_to_active_input_desktop();
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn send_sas_returns_err_on_non_windows() {
        assert!(send_secure_attention_sequence().is_err());
    }
}
