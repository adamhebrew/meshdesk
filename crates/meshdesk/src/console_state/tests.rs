use super::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use iroh::SecretKey;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestEnv {
    root: PathBuf,
    state: ConsoleState,
    host_cfg: Arc<RwLock<HostRuntimeConfig>>,
}

impl TestEnv {
    fn new(app_cfg: AppConfig) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "meshdesk-console-state-test-{}-{}",
            std::process::id(),
            seq
        ));
        let shared_dir = root.join("shared");
        let _ = std::fs::create_dir_all(&shared_dir);
        let config_path = root.join("meshdesk.toml");
        let key_path = PathBuf::from(DEFAULT_KEY_FILE);

        let host_cfg = Arc::new(RwLock::new(HostRuntimeConfig {
            unattended_access: true,
            allow_peers: Arc::new(HashSet::new()),
            access_token: None,
            transfer_dir: Arc::new(shared_dir.clone()),
            enable_file_transfer: true,
            max_upload_file_mb: DEFAULT_MAX_UPLOAD_FILE_MB,
            max_transfer_dir_mb: DEFAULT_MAX_TRANSFER_DIR_MB,
            allow_input: true,
            enable_clipboard: true,
            enable_audio: true,
            default_monitor: 0,
            default_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            codec_backend: None,
        }));

        let mut cfg = app_cfg;
        if cfg.host.transfer_dir.is_none() {
            cfg.host.transfer_dir = Some(shared_dir);
        }

        let state = ConsoleState::new(
            cfg,
            Arc::clone(&host_cfg),
            config_path,
            None,
            None,
            key_path,
        );
        Self {
            root,
            state,
            host_cfg,
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn sample_peer_id(seed: u8) -> String {
    SecretKey::from_bytes(&[seed; 32]).public().to_string()
}

#[test]
fn config_save_hot_reloads_host_and_tracks_restart_requirement() {
    let mut env = TestEnv::new(AppConfig::default());
    let peer_a = sample_peer_id(11);

    env.state.draft.host_allow_input = false;
    env.state.draft.host_bitrate_kbps = 9000;
    env.state.draft.access_token_str = "mesh-secret".to_string();
    assert_eq!(env.state.add_allow_peers_raw(&peer_a), 1);
    assert!(env.state.dirty());

    let outcome = env.state.save().expect("valid save must succeed");
    assert!(!outcome.restart_required);
    assert!(!env.state.dirty());
    assert!(env.state.config_path().exists());
    assert!(
        outcome
            .rendered_toml
            .contains(meshdesk_transport::keystore::KEYSTORE_TOKEN_SENTINEL)
            || outcome.rendered_toml.contains("mesh-secret")
    );
    let reloaded = meshdesk_transport::config::load_app_config(Some(env.state.config_path()))
        .expect("reloaded config must hydrate token from keystore");
    assert_eq!(reloaded.access_token.as_deref(), Some("mesh-secret"));

    // HostRuntimeConfig should be hot-reloaded in place
    let guard = env.host_cfg.read().unwrap();
    assert!(!guard.allow_input);
    assert_eq!(guard.default_bitrate_kbps, 9000);
    assert_eq!(guard.allow_peers.len(), 1);
    assert_eq!(
        guard.access_token.as_deref().map(String::as_str),
        Some("mesh-secret")
    );
    drop(guard);

    // Changing relay_url requires restart
    env.state.draft.relay_url_str = "http://127.0.0.1:3340".to_string();
    let outcome2 = env.state.save().expect("valid relay save must succeed");
    assert!(outcome2.restart_required);

    // Unsaved draft edits automatically flip dirty() without manual mark_dirty()
    env.state.draft.host_bitrate_kbps = 1234;
    assert!(env.state.dirty());
    // Transient quick_target edits do not make settings dirty once reverted
    env.state.discard_changes();
    assert_eq!(env.state.draft.host_bitrate_kbps, 9000);
    assert!(!env.state.dirty());
    env.state.draft.quick_target = "some-peer".to_string();
    assert!(!env.state.dirty());
}

#[test]
fn save_rejects_invalid_relay_or_allowlist_without_corrupting_state() {
    let mut env = TestEnv::new(AppConfig::default());
    env.state.draft.relay_url_str = "not a url".to_string();
    let err = env.state.save().expect_err("invalid relay must fail");
    assert!(err.to_string().contains("中继地址无效"));

    env.state.draft.relay_url_str.clear();
    env.state.add_allow_peers_raw("bad-peer-id");
    let err = env.state.save().expect_err("invalid allowlist must fail");
    assert!(err.to_string().contains("被控端配置校验失败"));
    assert!(!env.state.config_path().exists());
}

#[test]
fn import_relay_ca_pem_persists_valid_cert_and_marks_restart_required() {
    let mut env = TestEnv::new(AppConfig::default());
    assert!(env.state.import_relay_ca_pem("not a pem").is_err());

    let sample_pem = "-----BEGIN CERTIFICATE-----\nMAYCAQECAQIA\n-----END CERTIFICATE-----\n";
    let saved = env.state.import_relay_ca_pem(sample_pem).unwrap();
    assert!(saved.exists());
    assert!(env.state.dirty());
    let outcome = env.state.save().expect("valid imported CA must save");
    assert!(outcome.restart_required);
    assert!(!env.state.dirty());
}

#[test]
fn device_book_crud_dedup_pin_sort_filter_and_cap() {
    let mut env = TestEnv::new(AppConfig::default());
    let p1 = sample_peer_id(1);
    let p2 = sample_peer_id(2);

    let (name1, _) = env
        .state
        .upsert_device(
            None,
            DeviceDraft {
                name: "办公室主机".to_string(),
                peer_id: p1.clone(),
                group: "公司".to_string(),
                note: "Win11".to_string(),
                pinned: false,
            },
        )
        .unwrap();
    assert_eq!(name1, "办公室主机");

    env.state
        .upsert_device(
            None,
            DeviceDraft {
                name: "家里 Mac".to_string(),
                peer_id: p2.clone(),
                group: "家用".to_string(),
                note: "M4".to_string(),
                pinned: true,
            },
        )
        .unwrap();

    // Dedup by peer_id updates existing record instead of duplicating
    env.state
        .upsert_device(
            None,
            DeviceDraft {
                name: "办公室主力机".to_string(),
                peer_id: p1.clone(),
                group: "公司".to_string(),
                note: "Updated".to_string(),
                pinned: false,
            },
        )
        .unwrap();
    assert_eq!(env.state.devices().len(), 2);

    // Pinned device sorts first
    let visible_all = env.state.visible_device_indices("全部", "");
    assert_eq!(env.state.devices()[visible_all[0]].peer_id, p2);
    assert_eq!(env.state.devices()[visible_all[1]].name, "办公室主力机");

    // Group & keyword filtering
    assert_eq!(env.state.visible_device_indices("★ 置顶", "").len(), 1);
    assert_eq!(env.state.visible_device_indices("公司", "主力").len(), 1);
    assert_eq!(
        env.state.device_groups(),
        vec!["全部", "★ 置顶", "公司", "家用"]
    );

    // Toggle pin & delete
    env.state.toggle_device_pin(0).unwrap();
    assert!(env.state.devices()[0].pinned);
    let removed = env.state.delete_device(1).unwrap().unwrap();
    assert_eq!(removed.0, "家里 Mac");
    assert_eq!(env.state.devices().len(), 1);

    // Empty validation
    assert!(
        env.state
            .upsert_device(None, DeviceDraft::default())
            .is_err()
    );
}

#[test]
fn allowlist_batch_parse_and_security_posture_scoring() {
    let mut env = TestEnv::new(AppConfig::default());
    let p0 = env.state.security_posture();
    assert_eq!(p0.score, 0);

    let a = sample_peer_id(21);
    let b = sample_peer_id(22);
    let added = env.state.add_allow_peers_raw(&format!(" {a}, {b}; {a} \n"));
    assert_eq!(added, 2);
    assert_eq!(env.state.allow_peers(), &[a.clone(), b.clone()]);

    env.state.draft.relay_url_str = "https://relay.example.com".to_string();
    env.state.draft.host_access_token = "host-only-token".to_string();
    let p3 = env.state.security_posture();
    assert_eq!(p3.score, 3);
    assert!(p3.has_relay && p3.has_token && p3.has_allowlist);

    assert!(env.state.remove_allow_peer(0));
    assert_eq!(env.state.allow_peers(), &[b]);
}

#[test]
fn preset_token_precedence_and_target_resolution() {
    let mut env = TestEnv::new(AppConfig::default());
    let peer = sample_peer_id(33);

    env.state.apply_preset(1920, 120, 8000, false);
    assert_eq!(env.state.draft.client_fps, 60); // clamped
    assert!(env.state.dirty());

    env.state.draft.access_token_str = "global-token".to_string();
    assert_eq!(
        env.state.effective_client_token().as_deref(),
        Some("global-token")
    );
    env.state.draft.client_access_token = "client-override".to_string();
    assert_eq!(
        env.state.effective_client_token().as_deref(),
        Some("client-override")
    );

    env.state.draft.quick_target = peer.clone();
    let target = env
        .state
        .resolve_peer_target(None, Some(Duration::from_secs(5)))
        .expect("valid peer_id resolves");
    assert_eq!(target.access_token.as_deref(), Some("client-override"));
    assert_eq!(target.timeout, Some(Duration::from_secs(5)));

    let (resolved_target, spec) = env
        .state
        .build_session_spec(None, true)
        .expect("session spec builds");
    assert_eq!(resolved_target, peer);
    assert!(spec.view_only);
    assert_eq!(spec.max_width, 1920);
    assert_eq!(spec.bitrate_kbps, 8000);
}

#[test]
fn favorite_toggle_dedups_by_canonical_endpoint_and_syncs_with_persistence() {
    let mut env = TestEnv::new(AppConfig::default());
    let pub_id = SecretKey::from_bytes(&[55; 32]).public();
    let peer_id = pub_id.to_string();
    let ticket = meshdesk_transport::EndpointTicket::new(iroh::EndpointAddr::new(pub_id)).to_string();
    let short_code = meshdesk_transport::identity::short_node_code(&peer_id);

    // 首次连接未保存节点：自动写入最近记录（非收藏）
    env.state.touch_or_record_connected_device(&peer_id, "测试主机");
    assert_eq!(env.state.devices().len(), 1);
    assert!(!env.state.is_peer_pinned(&peer_id));

    // 会话内点击收藏（即使以 ticket 传入，也按规范 EndpointId 去重更新）
    let (pinned, _) = env.state.toggle_favorite_for_peer(&ticket, "测试主机").unwrap();
    assert!(pinned);
    assert_eq!(env.state.devices()[0].name, "测试主机");
    assert_eq!(env.state.devices().len(), 1);
    assert!(env.state.is_peer_pinned(&peer_id));
    assert!(env.state.is_peer_pinned(&ticket));

    // 别名与短码都能通过 resolve_peer_target 解析到规范 EndpointId
    let via_alias = env.state.resolve_peer_target(Some("测试主机"), None).unwrap();
    assert_eq!(via_alias.addr.id.to_string(), peer_id);
    let via_code = env.state.resolve_peer_target(Some(&short_code), None).unwrap();
    assert_eq!(via_code.addr.id.to_string(), peer_id);

    // 持久化落盘后重新加载，收藏状态保持一致
    let reloaded = meshdesk_transport::config::load_app_config(Some(env.state.config_path())).unwrap();
    assert_eq!(reloaded.devices.len(), 1);
    assert!(reloaded.devices[0].pinned);

    // 再次切换取消收藏
    let (pinned2, _) = env.state.toggle_favorite_for_peer(&peer_id, "").unwrap();
    assert!(!pinned2);
    assert!(!env.state.is_peer_pinned(&peer_id));
}
