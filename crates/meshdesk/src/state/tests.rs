use super::home::{IncomingApprovalPrompt, SettingsSection};
use super::session::{LinkPathKind, QualityPreset, SessionTelemetry, ToolbarPopover};
use super::tabs::TabId;
use super::{StateEffect, UiAction, WorkspaceState};

#[test]
fn multi_tab_open_dedup_background_pause_and_resume_follow_1a_policy() {
    let mut ws = WorkspaceState::new();
    assert_eq!(ws.tabs.active(), TabId::Home);
    assert!(ws.tabs.close(TabId::Home).is_none(), "Home tab must never close");

    // Open Remote A
    let eff_a = ws.apply(UiAction::OpenRemote {
        peer_id: "peer-a".to_string(),
        display_name: "Mac Studio".to_string(),
        view_only: false,
    });
    let id_a = match ws.tabs.active() {
        TabId::Remote(id) => id,
        other => panic!("expected Remote tab, got {other:?}"),
    };
    assert_eq!(
        eff_a,
        vec![StateEffect::StartRemoteSession {
            session_id: id_a,
            peer_id: "peer-a".to_string(),
            view_only: false,
        }]
    );

    // Dedup opening same peer does not spawn a second session
    let eff_dup = ws.apply(UiAction::OpenRemote {
        peer_id: "peer-a".to_string(),
        display_name: "Mac Studio".to_string(),
        view_only: false,
    });
    assert!(eff_dup.is_empty());
    assert_eq!(ws.remotes.len(), 1);

    // Open Remote B -> pauses Remote A (1A) and starts Remote B
    let eff_b = ws.apply(UiAction::OpenRemote {
        peer_id: "peer-b".to_string(),
        display_name: "Win Workstation".to_string(),
        view_only: true,
    });
    let id_b = match ws.tabs.active() {
        TabId::Remote(id) => id,
        other => panic!("expected Remote B tab, got {other:?}"),
    };
    assert_eq!(
        eff_b,
        vec![
            StateEffect::ReleaseSessionInputs(id_a),
            StateEffect::PauseSessionVideo(id_a),
            StateEffect::StartRemoteSession {
                session_id: id_b,
                peer_id: "peer-b".to_string(),
                view_only: true,
            }
        ]
    );
    assert!(ws.remotes[&id_a].background_paused);
    assert!(!ws.remotes[&id_a].can_forward_input());
    assert!(!ws.remotes[&id_b].can_forward_input(), "view-only blocks input");

    // Switch back to Remote A -> pauses B, resumes A
    let eff_switch = ws.apply(UiAction::ActivateTab(TabId::Remote(id_a)));
    assert_eq!(
        eff_switch,
        vec![
            StateEffect::ReleaseSessionInputs(id_b),
            StateEffect::PauseSessionVideo(id_b),
            StateEffect::ResumeSessionVideo(id_a),
        ]
    );
    assert!(!ws.remotes[&id_a].background_paused);
    assert!(ws.remotes[&id_a].can_forward_input());
    assert!(ws.remotes[&id_b].background_paused);

    // Close Remote A -> closes A and falls back to Home (index 0)
    let eff_close_a = ws.apply(UiAction::CloseTab(TabId::Remote(id_a)));
    assert_eq!(eff_close_a, vec![StateEffect::CloseSession(id_a)]);
    assert!(!ws.remotes.contains_key(&id_a));
    assert_eq!(ws.tabs.active(), TabId::Home);

    // Switch to Settings & back to Remote B -> resumes B
    ws.apply(UiAction::OpenSettings(SettingsSection::Display));
    assert_eq!(ws.tabs.active(), TabId::Settings);
    let eff_res_b = ws.apply(UiAction::ActivateTab(TabId::Remote(id_b)));
    assert_eq!(eff_res_b, vec![StateEffect::ResumeSessionVideo(id_b)]);
}

#[test]
fn view_only_lock_toolbar_autohide_and_fullscreen_behavior() {
    let mut ws = WorkspaceState::new();
    ws.apply(UiAction::OpenRemote {
        peer_id: "peer-1".to_string(),
        display_name: "Ubuntu CI".to_string(),
        view_only: false,
    });
    let id = ws.tabs.active_remote_session().unwrap();

    // View-only toggle releases inputs immediately
    let eff = ws.apply(UiAction::ToggleSessionViewOnly(id));
    assert_eq!(eff, vec![StateEffect::ReleaseSessionInputs(id)]);
    assert!(!ws.remotes[&id].can_forward_input());
    ws.apply(UiAction::ToggleSessionViewOnly(id));
    assert!(ws.remotes[&id].can_forward_input());

    // Host locked blocks input and releases keys
    let eff_lock = ws.apply(UiAction::SetSessionHostLocked(
        id,
        true,
        "安全桌面".to_string(),
    ));
    assert_eq!(eff_lock, vec![StateEffect::ReleaseSessionInputs(id)]);
    assert!(!ws.remotes[&id].can_forward_input());

    // WakeHost clears lock & emits SendWakeHost
    let eff_wake = ws.apply(UiAction::WakeSessionHost(id));
    assert_eq!(eff_wake, vec![StateEffect::SendWakeHost(id)]);
    assert!(ws.remotes[&id].can_forward_input());

    // SendSessionSas emits SendSas
    let eff_sas = ws.apply(UiAction::SendSessionSas(id));
    assert_eq!(eff_sas, vec![StateEffect::SendSas(id)]);

    // Toolbar pin / unpin auto-hide & popover mutual exclusion
    ws.apply(UiAction::ToggleToolbarPin(id));
    assert!(!ws.remotes[&id].toolbar_pinned);
    ws.apply(UiAction::ToggleToolbarPopover(id, ToolbarPopover::Display));
    assert_eq!(ws.remotes[&id].open_popover, Some(ToolbarPopover::Display));
    // Pointer leave should NOT collapse while a popover is open
    ws.apply(UiAction::ToolbarPointerLeave(id));
    assert!(ws.remotes[&id].toolbar_expanded);
    // Closing popover then leaving collapses toolbar
    ws.apply(UiAction::ToggleToolbarPopover(id, ToolbarPopover::Display));
    assert_eq!(ws.remotes[&id].open_popover, None);
    ws.apply(UiAction::ToolbarPointerLeave(id));
    assert!(!ws.remotes[&id].toolbar_expanded);
    // Pointer enter expands again
    ws.apply(UiAction::ToolbarPointerEnter(id));
    assert!(ws.remotes[&id].toolbar_expanded);

    // Fullscreen toggle + Esc exit
    ws.apply(UiAction::ToggleSessionFullscreen(id));
    assert!(ws.is_immersive_fullscreen());
    ws.apply(UiAction::ExitFullscreenIfActive);
    assert!(!ws.is_immersive_fullscreen());

    // Quality preset & telemetry sync tab path indicator
    let eff_q = ws.apply(UiAction::SetSessionQuality(id, QualityPreset::Balanced));
    assert_eq!(
        eff_q,
        vec![StateEffect::ApplySessionQuality {
            session_id: id,
            max_width: 1920,
        }]
    );
    ws.apply(UiAction::UpdateSessionTelemetry(
        id,
        SessionTelemetry {
            path: LinkPathKind::DirectP2p,
            rtt_ms: 11,
            ..SessionTelemetry::default()
        },
    ));
    let tab = ws
        .tabs
        .tabs()
        .iter()
        .find(|t| t.id == TabId::Remote(id))
        .unwrap();
    assert_eq!(tab.path, LinkPathKind::DirectP2p);
}

#[test]
fn chat_unread_counter_and_incoming_approval_modal_work() {
    let mut ws = WorkspaceState::new();
    ws.apply(UiAction::OpenRemote {
        peer_id: "peer-chat".to_string(),
        display_name: "DevBox".to_string(),
        view_only: false,
    });
    let id = ws.tabs.active_remote_session().unwrap();

    ws.apply(UiAction::ReceiveSessionChat(id, "你好".to_string()));
    assert_eq!(ws.remotes[&id].chat_unread, 1);
    ws.apply(UiAction::ToggleSessionChat(id));
    assert_eq!(ws.remotes[&id].chat_unread, 0);

    let eff_send = ws.apply(UiAction::SendSessionChat(id, "  收到 ".to_string()));
    assert_eq!(
        eff_send,
        vec![StateEffect::SendChatText {
            session_id: id,
            text: "收到".to_string(),
        }]
    );

    ws.apply(UiAction::ShowIncomingPrompt(IncomingApprovalPrompt {
        request_id: 42,
        caller_peer_id: "caller-xyz".to_string(),
        caller_label: "同事 MacBook".to_string(),
        allow_input: true,
        allow_audio: false,
        allow_file_transfer: true,
        allow_clipboard: true,
    }));
    let eff_acc = ws.apply(UiAction::AcceptIncomingPrompt);
    assert_eq!(
        eff_acc,
        vec![StateEffect::ResolveIncomingApproval {
            request_id: 42,
            accepted: true,
            allow_input: true,
            allow_audio: false,
            allow_file_transfer: true,
            allow_clipboard: true,
        }]
    );
    assert!(ws.home.incoming_prompt.is_none());

    // Host display mode match toggle & restore effect
    assert!(!ws.remotes[&id].match_host_display);
    ws.apply(UiAction::ToggleSessionMatchHostDisplay(id));
    assert!(ws.remotes[&id].match_host_display);
    let eff_restore = ws.apply(UiAction::RestoreSessionHostDisplay(id));
    assert!(!ws.remotes[&id].match_host_display);
    assert_eq!(eff_restore, vec![StateEffect::RestoreHostDisplay(id)]);

    // 4K exclusive virtual display toggle & auto-reset on restore
    assert!(!ws.remotes[&id].virtual_display_4k);
    let eff_vdd_on = ws.apply(UiAction::ToggleSessionVirtualDisplay4k(id));
    assert!(ws.remotes[&id].virtual_display_4k);
    assert_eq!(
        eff_vdd_on,
        vec![StateEffect::SetVirtualDisplay {
            session_id: id,
            enabled: true,
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            exclusive: true,
        }]
    );
    let eff_vdd_restore = ws.apply(UiAction::RestoreSessionHostDisplay(id));
    assert!(!ws.remotes[&id].virtual_display_4k);
    assert_eq!(eff_vdd_restore, vec![StateEffect::RestoreHostDisplay(id)]);

    // 4:4:4 chroma sharpening mode toggle emits SetChromaMode
    assert_eq!(ws.remotes[&id].chroma_mode, meshdesk_proto::ChromaMode::AutoSmart);
    let eff_444 = ws.apply(UiAction::SetSessionChromaMode(
        id,
        meshdesk_proto::ChromaMode::Always444,
    ));
    assert_eq!(ws.remotes[&id].chroma_mode, meshdesk_proto::ChromaMode::Always444);
    assert_eq!(
        eff_444,
        vec![StateEffect::SetChromaMode {
            session_id: id,
            mode: meshdesk_proto::ChromaMode::Always444,
        }]
    );
}
