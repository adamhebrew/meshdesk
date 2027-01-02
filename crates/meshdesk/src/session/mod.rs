//! 同进程多标签会话管理层：共享单一 `iroh::Endpoint` 与全局有界 RGBA 帧缓冲池。

mod aux_workers;
pub mod file_worker;
pub mod manager;
mod reconnect;
mod viewport_sync;
mod worker;
