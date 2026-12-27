use std::path::{Path, PathBuf};

use super::*;

#[test]
fn safe_cleanup_guard_rejects_root_home_traversal_and_unrelated_paths() {
    let home = PathBuf::from("/tmp/fake-user-home");
    assert!(!is_safe_cleanup_path(Path::new("/"), Some(&home)));
    assert!(!is_safe_cleanup_path(&home, Some(&home)));
    assert!(!is_safe_cleanup_path(&home.join("Desktop"), Some(&home)));
    assert!(!is_safe_cleanup_path(
        &home.join("Library/Caches/../MeshDesk"),
        Some(&home)
    ));
    assert!(is_safe_cleanup_path(
        &home.join("Library/Caches/com.meshdesk.remote"),
        Some(&home)
    ));
    assert!(is_safe_cleanup_path(
        &home.join("Library/Preferences/com.meshdesk.remote.plist"),
        Some(&home)
    ));
    assert!(is_safe_cleanup_path(
        Path::new("/Applications/MeshDesk.app"),
        Some(&home)
    ));
}

#[test]
fn macos_sandbox_cleanup_removes_all_meshdesk_artifacts_and_preserves_unrelated_files() {
    let root = std::env::temp_dir().join(format!(
        "meshdesk-uninstall-sandbox-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();

    for p in macos_user_cleanup_paths(&root) {
        if p.extension().and_then(|e| e.to_str()) == Some("plist") {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"plist").unwrap();
        } else {
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("artifact.dat"), b"data").unwrap();
        }
    }
    let diag_dir = root.join("Library/Logs/DiagnosticReports");
    std::fs::create_dir_all(&diag_dir).unwrap();
    let crash = diag_dir.join("MeshDesk-2026-12-28.ips");
    let unrelated_crash = diag_dir.join("Finder-2026-12-28.ips");
    let unrelated_plist = root.join("Library/Preferences/com.apple.finder.plist");
    std::fs::write(&crash, b"ips").unwrap();
    std::fs::write(&unrelated_crash, b"keep").unwrap();
    std::fs::write(&unrelated_plist, b"keep").unwrap();

    for p in macos_user_cleanup_paths(&root) {
        // 兼容 Windows/macOS 大小写不敏感文件系统（如 Caches/MeshDesk 与 Caches/meshdesk 指向同一目录）
        if p.exists() {
            assert!(
                remove_safe_path(&p, Some(&root)),
                "failed to remove {}",
                p.display()
            );
        }
        assert!(!p.exists());
    }
    assert_eq!(remove_prefixed_entries(&diag_dir, "meshdesk"), 1);
    assert!(!crash.exists());
    assert!(unrelated_crash.exists());
    assert!(unrelated_plist.exists());

    let _ = std::fs::remove_dir_all(&root);
}
