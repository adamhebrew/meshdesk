# MeshDesk

MeshDesk is a self-hosted remote desktop and virtual mesh networking system connecting **Peers** directly or through a **Relay**.

## Language

**Peer**:
A MeshDesk node in the mesh network, identified by a persistent cryptographic identity.
_Avoid_: Target, remote, node

**Host**:
A **Peer** acting in the controlled role, sharing its desktop, audio, clipboard, or **Shared Directory** with authorized callers.
_Avoid_: Server, controlled

**Client**:
A **Peer** acting in the controlling role, initiating remote desktop sessions, **File Transfers**, or **Probes** against a **Host**.
_Avoid_: Controller

**Relay**:
An intermediary server that forwards encrypted traffic between **Peers** until a direct peer-to-peer path is established.
_Avoid_: Proxy, gateway

**Shared Directory**:
The bounded local folder on a **Host** exposed for listing, uploading, and downloading during a **File Transfer**.
_Avoid_: Transfer folder, sync folder

**File Transfer**:
An operation initiated by a **Client** against a **Host** over `ALPN_FILE` to list the **Shared Directory** (including nested subdirectories), upload a file or directory (including drag-and-drop into the remote viewer window), or download a file with automatic `.meshdesk.part` offset resumption, video-RTT-aware chunk pacing, and end-to-end CRC32 verification.
_Avoid_: File sync

**Probe**:
A connectivity check initiated by a **Client** against a **Host** that measures round-trip latency and observes whether traffic flows directly or through a **Relay**.
_Avoid_: Healthcheck, ping test

**Probe Session**:
A persistent **Probe** channel held open by a **Client** across multiple checks to observe path upgrades from **Relay** to direct connectivity.

**Remote Client**:
The module a **Client** uses to perform **File Transfers** and **Probes** against a **Host** behind a single interface.

**Storage Governance**:
The module that enforces disk quotas, tracks local directory usage, and runs **Storage Hygiene** across a **Peer**'s **Shared Directory**, screenshots, and logs.

**Storage Hygiene**:
A cleanup pass that removes abandoned partial transfers, prunes excess screenshots to budget, and trims oversized log files.

**Remote Session Spec**:
The typed launch specification passed when opening a **Client** remote desktop window, unifying configuration precedence, bounds clamping, and target identity without CLI flag round-trips.

**Access Gate**:
The **Host** module that centralizes allowlist checks, access-token verification, capability switches, and RAII concurrency permits across desktop, **File Transfer**, and audio channels.

**Video Pipeline**:
The **Host** lifecycle module that captures frames, encodes H.264 video, applies adaptive bitrate and idle static-frame throttling, and streams frames over QUIC.

**Console State**:
The GUI-free desktop console domain module that owns configuration drafts, TOML persistence with live **Host** hot-reload, the **Peer** address book, **Access Gate** allowlist editing, **Storage Governance** statistics, and **Remote Session Spec** construction.

**Console Task Coordinator**:
The GUI-free desktop console async module layered over the **Remote Client** seam that schedules **Probes**, **File Transfers**, monitor discovery, and autostart actions while enforcing transfer busy-guards and bounded history via main-thread `drain()` polling.

**View Scale Mode**:
The client-side viewport presentation policy (`Adaptive` aspect-fit or `Original1x` 1:1 centered without upscaling) paired with `ScaleFilter` (`Auto`, `Nearest`, `Bilinear`, including a `2×` integer fast path and SWAR 8-bit fixed-point bilinear interpolation) and shared identically between GPU texture presentation and physical cursor-to-normalized coordinate mapping so displayed pixels and pointer hits never diverge.

**Dynamic Viewport Adaptation**:
The display adaptation protocol (`DISPLAY_PROTOCOL_V1_VIEWPORT = 1` and `DISPLAY_PROTOCOL_V2_HOST_MODE = 2`, negotiated via `StreamInfo.display_protocol_version` with `StreamInfo.available_modes` enumeration) where the **Client** persists viewport preferences (`auto_aspect_snap`, `scale_filter`, `match_host_display_mode`, `preferred_remote_resolution`) in `meshdesk.toml`, snaps its logical window aspect ratio to the remote desktop, and sends debounced `ControlMessage::SetViewport` hints so the **Host** **Video Pipeline** dynamically updates its H.264 encode `max_width` by default, or—when opted in via `<前缀> + D` / `<前缀> + P` or desktop console preset—performs Windows/macOS native user-space display mode matching protected by `DisplayModeGuard` (RAII disconnect restore, monitor-switch/`RestoreHostDisplay` restore, and startup `display_restore.json` crash self-healing).

**Physical Key Input**:
The V2 keyboard input protocol (`INPUT_PROTOCOL_V2_SCANCODE = 1`, negotiated via `StreamInfo.input_protocol_version`) that transmits platform-neutral USB HID Usage Page 0x07 physical keycodes (`InputEvent::PhysicalKey`) with `InputEvent::Text` fallback and explicit `InputEvent::ReleaseAll` stuck-key recovery, automatically falling back to legacy logical `KeyCode` when connected to older **Hosts**.

**Single-Window Multi-Tab Shell**:
The unified `eframe (glow)` desktop **Client** shell (`app/`, `state/`, `session/`, `render/`, `ui/`) running in one event-driven window sharing a single Tokio runtime and `iroh::Endpoint`, enforcing strict ≤ 400-line production module limits and layer isolation via `scripts/check_module_limits.sh`.

**Global Frame Buffer Pool**:
The bounded shared RGBA frame pool (`render/frame_pool.rs`, max 3 buffers) coupled with per-session `FreshnessSlot::push_returning_evicted` and `VideoTexturePresenter` that eliminates per-frame heap churn, decodes I420 directly to RGBA8 in a single pass, and pauses background tab video decoding (releasing GPU textures and CPU buffers until returning triggers `RequestKeyframe`).

**Control Protocol v2**:
The versioned binary control framing protocol (`ALPN_V2 = b"/sync-media/v2"`, 10-byte envelope `[magic "MD"][ver][flags][tag u16][len u32][payload]`) that encodes high-frequency input, telemetry, and chat events (`MouseMove`, `MouseButton`, `MouseWheel`, `PhysicalKey`, `StreamFeedback`, `SetViewport`, `ChatText` `TAG_CHAT_TEXT = 0x0036`) into compact binary payloads (paired with 10-byte QUIC unreliable Datagrams for `MouseMove`) while skipping unknown future tags forward-compatibly and automatically falling back to `ALPN` v1 JSON for older **Hosts**.

**Hardware Codec Backend**:
The pluggable H.264 encoder/decoder seam (`meshdesk-media/src/codec_backend.rs`, configured via `codec_backend` / `MESHDESK_CODEC_BACKEND`) that selects macOS VideoToolbox or Windows Media Foundation hardware acceleration when available and transparently falls back to OpenH264 software codecs on unsupported platforms or runtime errors.

**Host UI Bridge**:
The event-driven thread-safe bridge (`host_service/ui_bridge.rs`) connecting the async **Host** service with the native desktop UI to handle 30-second fail-closed interactive approval prompts for tokenless incoming sessions, bidirectional session `ChatText` replies, and one-click host-side disconnection.

**System Keystore**:
The OS-native credential storage layer (`meshdesk-transport/src/keystore.rs`) that stores the **Peer** private key (`meshdesk.key`) and `access_token` in macOS Keychain (`/usr/bin/security`) or Windows DPAPI (`crypt32.dll`, `CRYPTPROTECT_LOCAL_MACHINE` in service mode), replacing plaintext tokens in `meshdesk.toml` with the `__KEYSTORE__` sentinel and migrating/wiping legacy plaintext files automatically.

**Relay Connectivity Check**:
The client-side `--check-relay` self-check (`probe_relay_connectivity`) that verifies **Relay** reachability and handshake latency directly over an iroh WebSocket `/relay` handshake without relying on public `/ping` or `/generate_204` endpoints.


