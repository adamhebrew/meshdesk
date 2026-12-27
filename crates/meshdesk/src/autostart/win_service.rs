//! Windows LocalSystem 系统服务（Session 0 Broker）与控制台会话代理拉起模块：
//! - 通过原生 SCM (`StartServiceCtrlDispatcherW`) 在开机未登录阶段即驻留运行；
//! - 监听活动控制台会话 (`WTSGetActiveConsoleSessionId`)，复制 LocalSystem 主令牌并改写
//!   `TokenSessionId`，在 `winsta0\default` 中拉起 `--session-agent --host-only`，
//!   从而完整打通开机未登录、锁屏、UAC 安全桌面与 `SendSAS (Ctrl+Alt+Del)`。

use std::path::Path;

use anyhow::Result;

/// Windows 系统服务名（SCM 唯一标识）。
pub const WINDOWS_SERVICE_NAME: &str = "MeshDeskService";

/// 构造 Windows 服务 `binPath`（传递 `--windows-service` 及可选配置文件路径）。
pub(crate) fn build_service_bin_path(exe: &Path, config_path: Option<&Path>) -> String {
    match config_path {
        Some(cfg) => format!("\"{}\" --windows-service --config \"{}\"", exe.display(), cfg.display()),
        None => format!("\"{}\" --windows-service", exe.display()),
    }
}

/// 构造 Session 0 Broker 在活动控制台会话中拉起子代理的命令行。
pub(crate) fn build_session_agent_cmdline(exe: &Path, config_path: Option<&Path>) -> String {
    match config_path {
        Some(cfg) => format!("\"{}\" --session-agent --host-only --config \"{}\"", exe.display(), cfg.display()),
        None => format!("\"{}\" --session-agent --host-only", exe.display()),
    }
}

/// 以 Windows SCM 系统服务入口运行（仅 Windows 生效，其他平台返回错误）。
pub fn run_windows_service_broker(config_path: Option<&Path>) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        win_impl::run_service_dispatcher(config_path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = config_path;
        anyhow::bail!("--windows-service is only supported on Windows");
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::time::Duration;

    use anyhow::{Result, bail};
    use meshdesk_transport::config::system_data_dir;

    use super::{WINDOWS_SERVICE_NAME, build_session_agent_cmdline};
    use crate::autostart::CREATE_NO_WINDOW;

    const SERVICE_WIN32_OWN_PROCESS: u32 = 0x10;
    const SERVICE_STOPPED: u32 = 1;
    const SERVICE_START_PENDING: u32 = 2;
    const SERVICE_STOP_PENDING: u32 = 3;
    const SERVICE_RUNNING: u32 = 4;
    const SERVICE_ACCEPT_STOP: u32 = 0x01;
    const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x04;
    const SERVICE_ACCEPT_SESSIONCHANGE: u32 = 0x80;
    const SERVICE_CONTROL_STOP: u32 = 1;
    const SERVICE_CONTROL_INTERROGATE: u32 = 4;
    const SERVICE_CONTROL_SHUTDOWN: u32 = 5;
    const SERVICE_CONTROL_SESSIONCHANGE: u32 = 0x0E;
    const NO_ERROR: u32 = 0;
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    const WAIT_TIMEOUT: u32 = 0x0102;
    const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
    const TOKEN_DUPLICATE: u32 = 0x0002;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ADJUST_SESSIONID: u32 = 0x0100;
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    const SECURITY_IMPERSONATION: u32 = 2;
    const TOKEN_PRIMARY: u32 = 1;
    const TOKEN_SESSION_ID: u32 = 12;

    type ServiceMainFn = unsafe extern "system" fn(u32, *mut *mut u16);
    type HandlerExFn = unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32;

    #[repr(C)]
    struct ServiceTableEntryW {
        lp_service_name: *mut u16,
        lp_service_proc: Option<ServiceMainFn>,
    }

    #[repr(C)]
    struct ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn StartServiceCtrlDispatcherW(lp_service_start_table: *const ServiceTableEntryW) -> i32;
        fn RegisterServiceCtrlHandlerExW(
            lp_service_name: *const u16,
            lp_handler_proc: HandlerExFn,
            lp_context: *mut c_void,
        ) -> *mut c_void;
        fn SetServiceStatus(
            h_service_status: *mut c_void,
            lp_service_status: *const ServiceStatus,
        ) -> i32;
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn DuplicateTokenEx(
            h_existing_token: *mut c_void,
            dw_desired_access: u32,
            lp_token_attributes: *const c_void,
            impersonation_level: u32,
            token_type: u32,
            ph_new_token: *mut *mut c_void,
        ) -> i32;
        fn SetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *const c_void,
            token_information_length: u32,
        ) -> i32;
        fn CreateProcessAsUserW(
            h_token: *mut c_void,
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WTSGetActiveConsoleSessionId() -> u32;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    }

    static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SERVICE_STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static SERVICE_CONFIG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn report_status(state: u32, controls_accepted: u32, wait_hint: u32) {
        let handle = SERVICE_STATUS_HANDLE.load(Ordering::Acquire) as *mut c_void;
        if handle.is_null() {
            return;
        }
        let status = ServiceStatus {
            dw_service_type: SERVICE_WIN32_OWN_PROCESS,
            dw_current_state: state,
            dw_controls_accepted: controls_accepted,
            dw_win32_exit_code: NO_ERROR,
            dw_service_specific_exit_code: 0,
            dw_check_point: 0,
            dw_wait_hint: wait_hint,
        };
        // SAFETY: 仅向已注册的 SCM 状态句柄回报标准 SERVICE_STATUS 结构。
        unsafe {
            let _ = SetServiceStatus(handle, &raw const status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SERVICE_STOP_REQUESTED.store(true, Ordering::Release);
                report_status(SERVICE_STOP_PENDING, 0, 5000);
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE | SERVICE_CONTROL_SESSIONCHANGE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    fn spawn_agent_in_session(
        exe: &Path,
        config_path: Option<&Path>,
        session_id: u32,
    ) -> Option<*mut c_void> {
        let mut cmd_wide = to_wide_null(&build_session_agent_cmdline(exe, config_path));
        let mut desktop_wide = to_wide_null(r"winsta0\default");
        let work_dir_wide = to_wide_null(&system_data_dir().display().to_string());

        // SAFETY: 复制当前 LocalSystem 进程令牌，设置目标控制台 SessionId 并拉起子代理进程。
        unsafe {
            let mut proc_token: *mut c_void = std::ptr::null_mut();
            let access =
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_SESSIONID;
            if OpenProcessToken(GetCurrentProcess(), access, &raw mut proc_token) == 0 {
                return None;
            }
            let mut dup_token: *mut c_void = std::ptr::null_mut();
            let dup_ok = DuplicateTokenEx(
                proc_token,
                MAXIMUM_ALLOWED,
                std::ptr::null(),
                SECURITY_IMPERSONATION,
                TOKEN_PRIMARY,
                &raw mut dup_token,
            );
            let _ = CloseHandle(proc_token);
            if dup_ok == 0 || dup_token.is_null() {
                return None;
            }
            let sid = session_id;
            let set_ok = SetTokenInformation(
                dup_token,
                TOKEN_SESSION_ID,
                (&raw const sid).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            if set_ok == 0 {
                let _ = CloseHandle(dup_token);
                return None;
            }

            let mut si: StartupInfoW = std::mem::zeroed();
            si.cb = std::mem::size_of::<StartupInfoW>() as u32;
            si.lp_desktop = desktop_wide.as_mut_ptr();
            let mut pi: ProcessInformation = std::mem::zeroed();

            let created = CreateProcessAsUserW(
                dup_token,
                std::ptr::null(),
                cmd_wide.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                work_dir_wide.as_ptr(),
                &raw const si,
                &raw mut pi,
            );
            let _ = CloseHandle(dup_token);
            if created == 0 {
                return None;
            }
            if !pi.h_thread.is_null() {
                let _ = CloseHandle(pi.h_thread);
            }
            Some(pi.h_process)
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let svc_name = to_wide_null(WINDOWS_SERVICE_NAME);
        // SAFETY: 向 SCM 注册服务控制回调函数。
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                svc_name.as_ptr(),
                service_ctrl_handler,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() {
            return;
        }
        SERVICE_STATUS_HANDLE.store(handle as isize, Ordering::Release);
        report_status(SERVICE_START_PENDING, 0, 5000);
        report_status(
            SERVICE_RUNNING,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
            0,
        );

        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("meshdesk.exe"));
        let cfg = SERVICE_CONFIG_PATH.get().and_then(|opt| opt.as_deref());

        let mut active_child: Option<(u32, *mut c_void)> = None;
        while !SERVICE_STOP_REQUESTED.load(Ordering::Acquire) {
            // SAFETY: 无参数查询当前活动物理控制台会话 ID。
            let console_sid = unsafe { WTSGetActiveConsoleSessionId() };

            if let Some((child_sid, h_proc)) = active_child {
                let alive = unsafe { WaitForSingleObject(h_proc, 0) == WAIT_TIMEOUT };
                if !alive || (console_sid != u32::MAX && child_sid != console_sid) {
                    unsafe {
                        if alive {
                            let _ = TerminateProcess(h_proc, 0);
                            let _ = WaitForSingleObject(h_proc, 2000);
                        }
                        let _ = CloseHandle(h_proc);
                    }
                    active_child = None;
                }
            }

            if active_child.is_none()
                && console_sid != u32::MAX
                && let Some(h_proc) = spawn_agent_in_session(&exe, cfg, console_sid)
            {
                active_child = Some((console_sid, h_proc));
            }

            std::thread::sleep(Duration::from_millis(1000));
        }

        if let Some((_, h_proc)) = active_child.take() {
            unsafe {
                let _ = TerminateProcess(h_proc, 0);
                let _ = WaitForSingleObject(h_proc, 3000);
                let _ = CloseHandle(h_proc);
            }
        }
        report_status(SERVICE_STOPPED, 0, 0);
    }

    pub fn run_service_dispatcher(config_path: Option<&Path>) -> Result<()> {
        let _ = SERVICE_CONFIG_PATH.set(config_path.map(Path::to_path_buf));
        let mut svc_name = to_wide_null(WINDOWS_SERVICE_NAME);
        let table = [
            ServiceTableEntryW {
                lp_service_name: svc_name.as_mut_ptr(),
                lp_service_proc: Some(service_main),
            },
            ServiceTableEntryW {
                lp_service_name: std::ptr::null_mut(),
                lp_service_proc: None,
            },
        ];
        // SAFETY: 传入以空条目结尾的标准 SERVICE_TABLE_ENTRYW 数组。
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            bail!("StartServiceCtrlDispatcherW failed (must be started by Windows SCM)");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "win_service_test.rs"]
mod tests;
