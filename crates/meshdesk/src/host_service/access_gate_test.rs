use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use iroh::{EndpointId, SecretKey};

use super::*;

fn peer(seed: u8) -> EndpointId {
    SecretKey::from_bytes(&[seed; 32]).public()
}

fn base_cfg() -> HostRuntimeConfig {
    HostRuntimeConfig {
        allow_peers: Arc::new(HashSet::new()),
        access_token: Some(Arc::new("secret-pass".to_string())),
        transfer_dir: Arc::new(PathBuf::from("/tmp/meshdesk-test-shared")),
        enable_file_transfer: true,
        max_upload_file_mb: 256,
        max_transfer_dir_mb: 1024,
        allow_input: true,
        enable_clipboard: true,
        enable_audio: true,
        default_monitor: 0,
        default_bitrate_kbps: 4000,
        codec_backend: None,
    }
}

#[test]
fn allowlist_blocks_unknown_peer_and_permits_listed_peer() {
    let allowed = peer(1);
    let stranger = peer(2);
    let mut cfg = base_cfg();
    cfg.allow_peers = Arc::new(HashSet::from([allowed]));

    let gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
    assert!(gate.check_peer(allowed).is_ok());
    assert_eq!(
        gate.check_peer(stranger).unwrap_err(),
        AccessDenial::PeerNotAllowed
    );
}

#[test]
fn video_session_checks_token_and_enforces_single_concurrency_with_raii_release() {
    let p = peer(3);
    let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));

    assert_eq!(
        gate.authorize_video_session(p, Some("wrong")).unwrap_err(),
        AccessDenial::InvalidToken
    );
    assert_eq!(
        gate.authorize_video_session(p, None).unwrap_err(),
        AccessDenial::InvalidToken
    );

    let first = gate.authorize_video_session(p, Some("secret-pass")).unwrap();
    assert!(matches!(
        gate.authorize_video_session(p, Some("secret-pass")).unwrap_err(),
        AccessDenial::ConcurrencyLimitReached(_)
    ));

    drop(first);
    assert!(gate.authorize_video_session(p, Some("secret-pass")).is_ok());
}

#[test]
fn file_op_checks_feature_flag_token_and_upload_concurrency_limit() {
    let p = peer(4);
    let mut cfg = base_cfg();
    cfg.enable_file_transfer = false;
    let disabled_gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
    assert!(matches!(
        disabled_gate
            .authorize_file_op(p, Some("secret-pass"), false)
            .unwrap_err(),
        AccessDenial::FeatureDisabled(_)
    ));

    let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));
    assert_eq!(
        gate.authorize_file_op(p, Some("bad"), false).unwrap_err(),
        AccessDenial::InvalidToken
    );

    let push1 = gate
        .authorize_file_op(p, Some("secret-pass"), true)
        .unwrap();
    let push2 = gate
        .authorize_file_op(p, Some("secret-pass"), true)
        .unwrap();
    assert!(matches!(
        gate.authorize_file_op(p, Some("secret-pass"), true)
            .unwrap_err(),
        AccessDenial::ConcurrencyLimitReached(_)
    ));
    assert!(gate.authorize_file_op(p, Some("secret-pass"), false).is_ok());

    drop(push1);
    assert!(gate.authorize_file_op(p, Some("secret-pass"), true).is_ok());
    drop(push2);
}

#[test]
fn audio_session_checks_feature_flag_and_token() {
    let p = peer(5);
    let mut cfg = base_cfg();
    cfg.enable_audio = false;
    let disabled_gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
    assert!(matches!(
        disabled_gate
            .authorize_audio_session(p, Some("secret-pass"))
            .unwrap_err(),
        AccessDenial::FeatureDisabled(_)
    ));

    let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));
    assert_eq!(
        gate.authorize_audio_session(p, Some("nope")).unwrap_err(),
        AccessDenial::InvalidToken
    );
    assert!(gate.authorize_audio_session(p, Some("secret-pass")).is_ok());
}

#[test]
fn repeated_invalid_tokens_trigger_rate_limit_lockout_without_affecting_other_peers() {
    let attacker = peer(10);
    let legit = peer(11);
    let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));

    for _ in 0..(MAX_FAILED_AUTH_ATTEMPTS - 1) {
        assert_eq!(
            gate.authorize_video_session(attacker, Some("guess"))
                .unwrap_err(),
            AccessDenial::InvalidToken
        );
    }
    assert_eq!(
        gate.authorize_video_session(attacker, Some("guess"))
            .unwrap_err(),
        AccessDenial::RateLimited
    );
    assert_eq!(
        gate.authorize_video_session(attacker, Some("secret-pass"))
            .unwrap_err(),
        AccessDenial::RateLimited
    );
    assert!(gate.authorize_video_session(legit, Some("secret-pass")).is_ok());
}

#[test]
fn auth_rate_limiter_is_bounded_against_forged_peer_dos() {
    let mut limiter = AuthRateLimiter::default();
    let now = Instant::now();
    for i in 0..(MAX_TRACKED_AUTH_PEERS + 64) {
        let mut seed = [0u8; 32];
        seed[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        let forged_peer = SecretKey::from_bytes(&seed).public();
        limiter.record_failure(forged_peer, now + Duration::from_micros(i as u64));
    }
    assert!(
        limiter.records.len() <= MAX_TRACKED_AUTH_PEERS,
        "limiter map must never exceed MAX_TRACKED_AUTH_PEERS"
    );
}
