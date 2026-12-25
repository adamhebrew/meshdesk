# Operation-Level Seam for Remote Client

MeshDesk previously duplicated `ALPN_FILE` file transfer logic and `ALPN` connectivity probing across the desktop GUI (`desktop_ui.rs`) and CLI (`client_app.rs`). We extract a single deep **Remote Client** module in `crates/meshdesk/src/remote_client.rs` that owns **File Transfers** (list, push, pull) and **Probes** (single-shot and persistent **Probe Sessions**), while explicitly excluding real-time remote desktop video/audio streaming.

## Considered Options

- **Transport-level seam (`AsyncRead + AsyncWrite` port)**: Would allow pure in-memory protocol testing via `tokio::io::duplex`, but exposes a lower-level transport abstraction across the module interface.
- **Operation-level seam + loopback integration tests (chosen)**: Places the seam at `RemoteClient` (`list_files`, `push_file`, `pull_file`, `open_probe`, `ping_once`) so UI and CLI callers can swap in fake adapters, while `IrohRemoteClient` is verified end-to-end against real local loopback `iroh::Endpoint` instances and `host_service` handlers.

## Consequences

- `meshdesk-transport` stays decoupled from `meshdesk-proto`; `Remote Client` lives in the `meshdesk` crate where both callers reside.
- Filename sanitization for directory downloads (`PullDestination::IntoDir`), `.meshdesk.part` atomic staging and cleanup, CRC32 verification, progress reporting, and configurable timeouts are enforced in one place for both GUI and CLI.
- Real-time remote desktop streaming (`StartStream`, video/audio pipelines) remains separate so `Remote Client` stays focused and free of media/windowing dependencies.
