use super::file_transfer::resolve_pull_destination;
use super::iroh_client::{now_us, with_optional_timeout};
use super::*;
use std::collections::HashSet;
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use iroh::{Endpoint, RelayMode, endpoint::presets, protocol::Router};
use meshdesk_proto::{ALPN, ALPN_FILE, FILE_CHUNK_SIZE};

use crate::host_service::{HostRuntimeConfig, spawn_host_router};

struct LoopbackHarness {
    host_addr: EndpointAddr,
    router: Router,
    client_ep: Endpoint,
    client: IrohRemoteClient,
    temp_root: PathBuf,
    host_dir: PathBuf,
}

impl LoopbackHarness {
    async fn start(access_token: Option<&str>) -> Result<Self> {
        let unique = format!("meshdesk-test-{}-{}", std::process::id(), now_us());
        let temp_root = std::env::temp_dir().join(unique);
        let host_dir = temp_root.join("host-shared");
        tokio::fs::create_dir_all(&host_dir).await?;

        let host_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec(), ALPN_FILE.to_vec()])
            .bind()
            .await?;
        let host_addr = host_ep.addr();

        let host_cfg = HostRuntimeConfig {
            unattended_access: true,
            allow_peers: Arc::new(HashSet::new()),
            access_token: access_token.map(|s| Arc::new(s.to_string())),
            transfer_dir: Arc::new(host_dir.clone()),
            enable_file_transfer: true,
            max_upload_file_mb: 64,
            max_transfer_dir_mb: 128,
            allow_input: false,
            enable_clipboard: false,
            enable_audio: false,
            default_monitor: 0,
            default_bitrate_kbps: 2000,
            codec_backend: None,
        };

        let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

        let client_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await?;
        let client = IrohRemoteClient::new(client_ep.clone());

        Ok(Self {
            host_addr,
            router,
            client_ep,
            client,
            temp_root,
            host_dir,
        })
    }

    async fn shutdown(self) {
        self.client_ep.close().await;
        let _ = self.router.shutdown().await;
        let _ = tokio::fs::remove_dir_all(&self.temp_root).await;
    }
}

#[test]
fn sanitize_remote_filename_blocks_path_traversal() {
    let dir = PathBuf::from("/tmp/meshdesk-safe");
    let resolved =
        resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "../../etc/passwd")
            .expect("should strip traversal prefix");
    assert_eq!(resolved, dir.join("passwd"));

    let win_resolved = resolve_pull_destination(
        &PullDestination::IntoDir(dir.clone()),
        r"..\..\Windows\System32\calc.exe",
    )
    .expect("should strip windows traversal prefix");
    assert_eq!(win_resolved, dir.join("calc.exe"));

    assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "..").is_err());
    assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "   ").is_err());

    let exact = PathBuf::from("/custom/out/file.bin");
    assert_eq!(
        resolve_pull_destination(&PullDestination::ExactPath(exact.clone()), "../../ignored")
            .unwrap(),
        exact
    );
}

#[tokio::test]
async fn timeout_enforced_when_operation_exceeds_limit() {
    let err = with_optional_timeout(Some(Duration::from_millis(20)), "测试超时", async {
        tokio::time::sleep(Duration::from_millis(120)).await;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .expect_err("should time out");
    assert!(err.to_string().contains("测试超时"));
}

#[tokio::test]
async fn loopback_push_list_pull_roundtrip_with_crc32_and_progress() -> Result<()> {
    let h = LoopbackHarness::start(Some("secret-pass-42")).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: Some("secret-pass-42".to_string()),
        timeout: Some(Duration::from_secs(10)),
    };

    let payload: Vec<u8> = (0..(FILE_CHUNK_SIZE * 3 + 123))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let src_file = h.temp_root.join("sample.bin");
    tokio::fs::write(&src_file, &payload).await?;

    let push_ticks = Arc::new(AtomicUsize::new(0));
    let push_ticks_cb = Arc::clone(&push_ticks);
    let push_receipt = h
        .client
        .push_file(
            &target,
            &src_file,
            Some("uploaded.bin"),
            Some(Arc::new(move |_| {
                push_ticks_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .await?;

    assert_eq!(push_receipt.filename, "uploaded.bin");
    assert_eq!(push_receipt.bytes, payload.len() as u64);
    assert!(push_ticks.load(Ordering::Relaxed) >= 2);
    assert!(h.host_dir.join("uploaded.bin").exists());
    assert!(!h.host_dir.join("uploaded.bin.meshdesk.part").exists());

    let listing = h.client.list_files(&target).await?;
    assert_eq!(listing.files.len(), 1);
    assert_eq!(listing.files[0].name, "uploaded.bin");
    assert_eq!(listing.files[0].size, payload.len() as u64);

    let dl_dir = h.temp_root.join("downloads");
    let pull_ticks = Arc::new(AtomicUsize::new(0));
    let pull_ticks_cb = Arc::clone(&pull_ticks);
    let pull_receipt = h
        .client
        .pull_file(
            &target,
            "uploaded.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            Some(Arc::new(move |_| {
                pull_ticks_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .await?;

    assert_eq!(pull_receipt.bytes, payload.len() as u64);
    assert_eq!(pull_receipt.crc32, push_receipt.crc32);
    assert!(pull_ticks.load(Ordering::Relaxed) >= 2);
    let saved = pull_receipt.saved_path.expect("saved_path should be set");
    assert_eq!(saved, dl_dir.join("uploaded.bin"));
    assert!(!dl_dir.join("uploaded.bin.meshdesk.part").exists());
    assert_eq!(tokio::fs::read(&saved).await?, payload);

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_rejects_wrong_access_token() -> Result<()> {
    let h = LoopbackHarness::start(Some("right-token")).await?;
    let bad_target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: Some("wrong-token".to_string()),
        timeout: Some(Duration::from_secs(5)),
    };

    let err = h
        .client
        .list_files(&bad_target)
        .await
        .expect_err("wrong token must fail");
    assert!(err.to_string().contains("invalid or missing access token"));

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_probe_session_and_ping_once() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(5)),
    };

    let mut session = h.client.open_probe(&target).await?;
    let s1 = session.ping("hello-1").await?;
    let s2 = session.ping("hello-2").await?;
    assert_eq!(s1.seq, 1);
    assert_eq!(s1.payload, "hello-1");
    assert!(!s1.host_note.is_empty());
    assert_eq!(s2.seq, 2);
    assert_eq!(s2.payload, "hello-2");
    session.close().await;

    let single = h.client.ping_once(&target, "oneshot").await?;
    assert_eq!(single.seq, 1);
    assert_eq!(single.payload, "oneshot");

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_allowlist_denial_surfaces_structured_reason() -> Result<()> {
    let unique = format!("meshdesk-allowlist-{}-{}", std::process::id(), now_us());
    let temp_root = std::env::temp_dir().join(unique);
    let host_dir = temp_root.join("host-shared");
    tokio::fs::create_dir_all(&host_dir).await?;

    let host_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    let host_addr = host_ep.addr();
    let only_allowed = iroh::SecretKey::from_bytes(&[9u8; 32]).public();
    let host_cfg = HostRuntimeConfig {
        unattended_access: true,
        allow_peers: Arc::new(HashSet::from([only_allowed])),
        access_token: None,
        transfer_dir: Arc::new(host_dir),
        enable_file_transfer: false,
        max_upload_file_mb: 64,
        max_transfer_dir_mb: 128,
        allow_input: false,
        enable_clipboard: false,
        enable_audio: false,
        default_monitor: 0,
        default_bitrate_kbps: 2000,
        codec_backend: None,
    };
    let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await?;
    let client = IrohRemoteClient::new(client_ep.clone());
    let target = PeerTarget {
        addr: host_addr,
        access_token: None,
        timeout: Some(Duration::from_secs(5)),
    };

    let err = client
        .ping_once(&target, "allowlist-check")
        .await
        .expect_err("unlisted peer must be rejected");
    let msg = format!("{err:#}");
    // 入口前置白名单拦截会在 accept() 阶段直接断开 QUIC 连接，或返回显式 AuthFailed 拒绝原因
    assert!(
        msg.contains("peer not in allowlist")
            || msg.contains("read frame length")
            || msg.contains("read v2 control header")
            || msg.contains("打开控制流失败")
            || msg.contains("closed")
            || msg.contains("reset")
            || msg.contains("PermissionDenied"),
        "unexpected error: {msg}"
    );

    client_ep.close().await;
    let _ = router.shutdown().await;
    let _ = tokio::fs::remove_dir_all(&temp_root).await;
    Ok(())
}

#[test]
fn pacing_delay_scales_with_video_rtt() {
    assert_eq!(compute_pacing_delay(0), Duration::ZERO);
    assert_eq!(compute_pacing_delay(35), Duration::ZERO);
    assert_eq!(compute_pacing_delay(65), Duration::from_millis(2));
    assert_eq!(compute_pacing_delay(140), Duration::from_millis(8));
    assert_eq!(compute_pacing_delay(280), Duration::from_millis(20));
}

#[tokio::test]
async fn loopback_resumable_push_and_pull_from_existing_part_file() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(10)),
    };

    let payload: Vec<u8> = (0..(FILE_CHUNK_SIZE * 3 + 517))
        .map(|i| ((i * 19 + 3) % 251) as u8)
        .collect();
    let src_file = h.temp_root.join("big.bin");
    tokio::fs::write(&src_file, &payload).await?;

    let push_offset = FILE_CHUNK_SIZE + 77;
    tokio::fs::write(
        h.host_dir.join("resumed.bin.meshdesk.part"),
        &payload[..push_offset],
    )
    .await?;

    let push_receipt = h
        .client
        .push_file(&target, &src_file, Some("resumed.bin"), None)
        .await?;
    assert_eq!(push_receipt.bytes, payload.len() as u64);
    assert_eq!(push_receipt.resumed_bytes, push_offset as u64);
    assert!(!h.host_dir.join("resumed.bin.meshdesk.part").exists());
    assert_eq!(
        tokio::fs::read(h.host_dir.join("resumed.bin")).await?,
        payload
    );

    let dl_dir = h.temp_root.join("downloads");
    tokio::fs::create_dir_all(&dl_dir).await?;
    let pull_offset = FILE_CHUNK_SIZE * 2 + 11;
    tokio::fs::write(
        dl_dir.join("resumed.bin.meshdesk.part"),
        &payload[..pull_offset],
    )
    .await?;

    let pull_receipt = h
        .client
        .pull_file(
            &target,
            "resumed.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            None,
        )
        .await?;
    assert_eq!(pull_receipt.bytes, payload.len() as u64);
    assert_eq!(pull_receipt.resumed_bytes, pull_offset as u64);
    assert!(!dl_dir.join("resumed.bin.meshdesk.part").exists());
    assert_eq!(tokio::fs::read(dl_dir.join("resumed.bin")).await?, payload);

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_recursive_directory_push_list_and_pull() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(10)),
    };

    let proj_dir = h.temp_root.join("project");
    tokio::fs::create_dir_all(proj_dir.join("sub")).await?;
    let a_bytes = b"hello meshdesk directory transfer".to_vec();
    let b_bytes: Vec<u8> = (0..(FILE_CHUNK_SIZE + 99))
        .map(|i| ((i * 13 + 5) % 251) as u8)
        .collect();
    tokio::fs::write(proj_dir.join("a.txt"), &a_bytes).await?;
    tokio::fs::write(proj_dir.join("sub").join("b.bin"), &b_bytes).await?;

    let batch = h.client.push_path(&target, &proj_dir, None, None).await?;
    assert_eq!(batch.files_transferred, 2);
    assert_eq!(batch.total_bytes, (a_bytes.len() + b_bytes.len()) as u64);

    let listing = h.client.list_files(&target).await?;
    let names: Vec<&str> = listing.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["project/a.txt", "project/sub/b.bin"]);

    let dl_dir = h.temp_root.join("dl-nested");
    let pulled = h
        .client
        .pull_file(
            &target,
            "project/sub/b.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            None,
        )
        .await?;
    let saved = pulled.saved_path.expect("saved_path");
    assert_eq!(saved, dl_dir.join("project").join("sub").join("b.bin"));
    assert_eq!(tokio::fs::read(&saved).await?, b_bytes);

    h.shutdown().await;
    Ok(())
}

#[derive(Debug, Clone)]
struct DatagramProbeHandler {
    tx: tokio::sync::mpsc::Sender<meshdesk_proto::InputEvent>,
}

impl iroh::protocol::ProtocolHandler for DatagramProbeHandler {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> std::result::Result<(), iroh::protocol::AcceptError> {
        while let Ok(bytes) = connection.read_datagram().await {
            if let Some(ev) = meshdesk_proto::decode_mouse_move_datagram(&bytes) {
                let _ = self.tx.send(ev).await;
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn loopback_quic_datagram_mouse_move_roundtrip() -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(meshdesk_transport::default_quic_transport_config())
        .alpns(vec![meshdesk_proto::ALPN_V2.to_vec()])
        .bind()
        .await?;
    let server_addr = server_ep.addr();
    let router = Router::builder(server_ep)
        .accept(meshdesk_proto::ALPN_V2, DatagramProbeHandler { tx })
        .spawn();

    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(meshdesk_transport::default_quic_transport_config())
        .bind()
        .await?;
    let conn = client_ep.connect(server_addr, meshdesk_proto::ALPN_V2).await?;
    let dg = meshdesk_proto::encode_mouse_move_datagram(0.75, 0.25);
    conn.send_datagram(bytes::Bytes::copy_from_slice(&dg))?;

    let received = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("datagram should arrive within 3s")
        .expect("channel should yield event");
    assert!(matches!(
        received,
        meshdesk_proto::InputEvent::MouseMove { x, y }
            if (x - 0.75).abs() < 1e-6 && (y - 0.25).abs() < 1e-6
    ));

    conn.close(0u32.into(), b"done");
    client_ep.close().await;
    let _ = router.shutdown().await;
    Ok(())
}

#[derive(Debug, Clone)]
struct VideoLoopbackBenchHandler {
    done_tx: tokio::sync::mpsc::UnboundedSender<(u64, std::time::Instant)>,
}

impl iroh::protocol::ProtocolHandler for VideoLoopbackBenchHandler {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> std::result::Result<(), iroh::protocol::AcceptError> {
        let mut decoder = match meshdesk_media::codec::H264Decoder::new() {
            Ok(d) => d,
            Err(_) => return Ok(()),
        };
        let mut reuse_rgba = Vec::new();
        while let Ok(mut uni) = connection.accept_uni().await {
            if let Ok((hdr, payload)) = meshdesk_proto::read_video_frame(&mut uni).await {
                let cs = if hdr.is_bt709_full() {
                    meshdesk_media::convert::ColorSpace::Bt709Full
                } else {
                    meshdesk_media::convert::ColorSpace::Bt601Studio
                };
                if let Ok(Some(_)) = decoder.decode_to_rgba_with_color_reuse(
                    hdr.frame_id,
                    &payload,
                    cs,
                    &mut reuse_rgba,
                ) {
                    let _ = self.done_tx.send((hdr.frame_id, std::time::Instant::now()));
                }
            }
        }
        Ok(())
    }
}

#[tokio::test]
#[ignore = "run with --release -- --ignored --nocapture"]
async fn bench_loopback_quic_video_and_datagram_latency() -> Result<()> {
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(meshdesk_transport::default_quic_transport_config())
        .alpns(vec![meshdesk_proto::ALPN_V2.to_vec()])
        .bind()
        .await?;
    let server_addr = server_ep.addr();
    let router = Router::builder(server_ep)
        .accept(meshdesk_proto::ALPN_V2, VideoLoopbackBenchHandler { done_tx })
        .spawn();

    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(meshdesk_transport::default_quic_transport_config())
        .bind()
        .await?;
    let conn = client_ep.connect(server_addr, meshdesk_proto::ALPN_V2).await?;

    let (w, h) = (1280usize, 720usize);
    let mut enc = meshdesk_media::codec::H264Encoder::with_settings_and_color(
        w,
        4000,
        30,
        meshdesk_media::convert::ColorSpace::Bt709Full,
    )?;
    let mut rgba = vec![0u8; w * h * 4];
    let mut latencies_ms = Vec::with_capacity(20);

    for i in 1..=20u64 {
        for (idx, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = ((idx + i as usize * 17) & 0xFF) as u8;
            px[1] = ((idx * 3 + i as usize * 7) & 0xFF) as u8;
            px[2] = ((idx * 5) & 0xFF) as u8;
            px[3] = 255;
        }
        let t0 = std::time::Instant::now();
        let pkt = enc.encode_rgba(&rgba, w, h, i == 1)?;
        let flags = (if pkt.keyframe {
            meshdesk_proto::FLAG_KEYFRAME
        } else {
            0
        }) | meshdesk_proto::FLAG_COLOR_BT709_FULL;
        let hdr = meshdesk_proto::VideoFrameHeader {
            frame_id: i,
            pts_us: i * 33_333,
            width: pkt.width,
            height: pkt.height,
            codec: meshdesk_proto::CODEC_H264,
            flags,
            payload_len: pkt.data.len() as u32,
        };
        let mut uni = conn.open_uni().await?;
        meshdesk_proto::write_video_frame(&mut uni, &hdr, &pkt.data).await?;
        let _ = uni.finish();

        let (ack_id, t_done) = tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
            .await
            .expect("decoded frame timeout")
            .expect("channel open");
        assert_eq!(ack_id, i);
        latencies_ms.push(t_done.saturating_duration_since(t0).as_secs_f64() * 1000.0);
    }

    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = latencies_ms[latencies_ms.len() / 2];
    let p95 = latencies_ms[(latencies_ms.len() * 95) / 100];
    println!(
        "[BENCH loopback QUIC 720p E2E] frames={} | P50={p50:.2}ms | P95={p95:.2}ms",
        latencies_ms.len()
    );

    conn.close(0u32.into(), b"bench done");
    client_ep.close().await;
    let _ = router.shutdown().await;
    Ok(())
}
