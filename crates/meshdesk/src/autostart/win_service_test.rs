use std::path::Path;

use super::{build_service_bin_path, build_session_agent_cmdline};

#[test]
fn service_and_agent_command_lines_format_cleanly() {
    let exe = Path::new(r"C:\Program Files\MeshDesk\meshdesk.exe");
    let cfg = Path::new(r"C:\ProgramData\MeshDesk\meshdesk.toml");
    assert_eq!(
        build_service_bin_path(exe, Some(cfg)),
        "\"C:\\Program Files\\MeshDesk\\meshdesk.exe\" --windows-service --config \"C:\\ProgramData\\MeshDesk\\meshdesk.toml\""
    );
    assert_eq!(
        build_session_agent_cmdline(exe, Some(cfg)),
        "\"C:\\Program Files\\MeshDesk\\meshdesk.exe\" --session-agent --host-only --config \"C:\\ProgramData\\MeshDesk\\meshdesk.toml\""
    );
    assert_eq!(
        build_service_bin_path(exe, None),
        "\"C:\\Program Files\\MeshDesk\\meshdesk.exe\" --windows-service"
    );
}
