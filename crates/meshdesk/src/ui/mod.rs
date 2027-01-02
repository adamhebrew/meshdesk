//! 纯视图展示层（无状态 egui 组件）。
//! 门禁强制：严禁在本目录下直接 `use iroh` / `meshdesk_transport` / `tokio`。

pub mod file_transfer_view;
pub mod home_devices;
pub mod home_identity;
pub mod host_session_panel;
#[cfg(test)]
mod layout_tests;
pub mod modals;
pub mod palette;
pub mod session_hud;
pub mod session_toolbar;
pub mod session_viewport;
mod settings_sections;
pub mod settings_view;
pub mod tab_bar;
pub mod viewport_input;
