use super::*;
use iroh::SecretKey;
use meshdesk_transport::config::AppConfig;

fn sample_peer_id(seed: u8) -> String {
    SecretKey::from_bytes(&[seed; 32]).public().to_string()
}

fn local_relay_str(port: u16) -> String {
    format!("http://{}:{}", "127.0.0.1", port)
}

#[test]
fn resolve_runtime_enforces_precedence_and_clamps() {
    let peer_a = sample_peer_id(1);
    let peer_b = sample_peer_id(2);
    let top_relay = local_relay_str(3340);
    let cli_relay = local_relay_str(3341);

    let mut app = AppConfig {
        relay_url: Some(top_relay),
        access_token: Some("top-secret".to_string()),
        ..AppConfig::default()
    };
    app.host.access_token = Some("host-secret".to_string());
    app.host.allow_peers = vec![peer_a.clone()];
    app.host.max_upload_file_mb = Some(999_999);
    app.host.max_transfer_dir_mb = Some(1);
    app.client.peer_id = Some(peer_a);
    app.client.fps = Some(120);
    app.client.max_screenshots_mb = Some(9999);
    app.client.clipboard = Some(true);

    let cli = CliOverrides {
        relay_url: Some(cli_relay.parse().unwrap()),
        access_token: Some("cli-secret".to_string()),
        allow_peers: vec![peer_b],
        no_clipboard: true,
        ping_only: true,
        count: 5,
        interval_ms: 250,
        ..Default::default()
    };

    let resolved = resolve_runtime(&app, &cli).unwrap();
    assert_eq!(
        resolved
            .relay_url
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some(format!("{cli_relay}/").as_str())
    );
    assert_eq!(
        resolved.host.access_token.as_deref().map(String::as_str),
        Some("cli-secret")
    );
    assert_eq!(resolved.session.access_token.as_deref(), Some("cli-secret"));
    assert_eq!(resolved.host.allow_peers.len(), 2);
    assert_eq!(resolved.host.max_upload_file_mb, MAX_UPLOAD_FILE_MB);
    assert_eq!(resolved.host.max_transfer_dir_mb, MIN_TRANSFER_DIR_MB);
    assert_eq!(resolved.session.fps, MAX_FPS);
    assert_eq!(resolved.session.max_screenshots_mb, MAX_SCREENSHOTS_MB);
    assert!(!resolved.host.enable_clipboard);
    assert!(!resolved.session.enable_clipboard);
    assert!(resolved.file_transfer.is_none());
    match resolved.diagnostic.expect("diagnostic job").mode {
        DiagnosticMode::Ping { count, interval_ms } => {
            assert_eq!(count, 5);
            assert_eq!(interval_ms, 250);
        }
        DiagnosticMode::Interactive => panic!("expected ping mode"),
    }
}

#[test]
fn session_spec_json_roundtrip_preserves_secret_and_clamps_bounds() {
    let mut spec = RemoteSessionSpec {
        ticket: None,
        peer_id: Some(sample_peer_id(7)),
        relay_url: Some(local_relay_str(3342)),
        relay_ca_cert: None,
        key_path: PathBuf::from("/tmp/meshdesk.key"),
        access_token: Some("super-secret-token!@#".to_string()),
        enable_n0_discovery: true,
        max_width: 1920,
        fps: 250,
        bitrate_kbps: 8000,
        monitor: 1,
        view_only: true,
        enable_clipboard: false,
        enable_audio: true,
        auto_reconnect: false,
        max_screenshots_mb: 1,
        auto_aspect_snap: false,
        scale_filter: "bilinear".to_string(),
        match_host_display_mode: true,
        preferred_remote_resolution: Some("1920x1080".to_string()),
    };

    let json = spec.to_json().unwrap();
    let decoded = RemoteSessionSpec::from_json(&json).unwrap();
    spec.fps = MAX_FPS;
    spec.max_screenshots_mb = MIN_SCREENSHOTS_MB;
    assert_eq!(decoded, spec);
    assert!(decoded.parsed_relay_url().unwrap().is_some());
    assert_eq!(parse_resolution_preset("2560×1440"), Some((2560, 1440)));
    assert_eq!(parse_resolution_preset("auto"), None);
}

#[test]
fn build_session_spec_from_app_inherits_fallbacks_and_view_only() {
    let target_peer = sample_peer_id(9);
    let fallback_str = local_relay_str(3343);
    let fallback_relay: RelayUrl = fallback_str.parse().unwrap();
    let fallback_key = PathBuf::from("/tmp/custom.key");

    let mut app = AppConfig {
        access_token: Some("shared-pass".to_string()),
        ..AppConfig::default()
    };
    app.client.max_width = Some(2560);
    app.client.fps = Some(60);
    app.client.max_screenshots_mb = Some(512);

    let spec = build_session_spec_from_app(
        &app,
        &target_peer,
        true,
        Some(&fallback_relay),
        Some(&fallback_key),
    )
    .unwrap();

    assert_eq!(spec.peer_id.as_deref(), Some(target_peer.as_str()));
    assert!(spec.ticket.is_none());
    assert_eq!(
        spec.relay_url.as_deref(),
        Some(format!("{fallback_str}/").as_str())
    );
    assert_eq!(spec.key_path, fallback_key);
    assert_eq!(spec.access_token.as_deref(), Some("shared-pass"));
    assert_eq!(spec.max_width, 2560);
    assert_eq!(spec.fps, 60);
    assert_eq!(spec.max_screenshots_mb, 512);
    assert!(spec.view_only);

    let err = build_session_spec_from_app(&app, "not-a-valid-peer", false, None, None);
    assert!(err.is_err());
}
