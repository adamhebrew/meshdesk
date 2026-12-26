# Deepen Desktop Console State and Async Coordination Out of `desktop_ui.rs`

`crates/meshdesk/src/desktop_ui.rs` grew to 3,862 LOC with 74 flat fields on `MeshDeskApp` and zero unit tests, mixing `egui` layout/theme state with `AppConfig` validation, live **Host** hot-reload, **Peer** address-book mutations, **Access Gate** allowlist parsing, and 7 hand-rolled Tokio/thread task spawners. We extract two GUI-free deep modules — **Console State** (`crates/meshdesk/src/console_state.rs`) and **Console Task Coordinator** (`crates/meshdesk/src/console_tasks.rs`) — leaving `desktop_ui.rs` as a thin `egui` view adapter.

## Considered Options

- **Split `desktop_ui.rs` into per-tab UI files first**: Reduces file length mechanically, but every tab still reads and mutates raw `MeshDeskApp` fields; depth stays flat and headless test coverage remains zero.
- **Pure immutable projection + `ConsoleAction` enum for all 74 fields**: `egui` immediate-mode widgets (`TextEdit`, `Slider`, `Checkbox`, `DragValue`) require direct `&mut` bindings on 26 configuration draft fields every frame; routing those through action variants would introduce 26+ shallow boilerplate setters or per-frame cloning.
- **Hybrid deep modules (`ConsoleState` with bindable `ConfigDraft` + narrow domain methods, and `ConsoleTaskCoordinator` with `mpsc` + `drain()`) (chosen)**: Keeps `egui` widget bindings zero-copy via `state.draft.*` while encapsulating all validation, persistence, hot-reload, address-book invariants, and async **Remote Client** orchestration behind narrow, headless-testable interfaces.

## Consequences

- Both `console_state.rs` and `console_tasks.rs` have **zero `egui`/`eframe` dependencies**, allowing deterministic CI unit tests without a display server.
- `ConsoleTaskCoordinator` directly consumes `ADR-0001`'s `Arc<dyn RemoteClient>` seam, proving a second real adapter (`FakeRemoteClient` in tests alongside `IrohRemoteClient` in production) without inventing a new transport abstraction.
- `MeshDeskApp` drops from 74 fields to 25 (2 deep modules + 3 read-only runtime identifiers + 20 UI-ephemeral view fields), and future splitting of static theme primitives or tab renderers can proceed safely without duplicating business rules.
