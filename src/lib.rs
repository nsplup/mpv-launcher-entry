//! MPV C 插件（Rust 实现）：向 Unity LauncherEntry 上报播放进度。
//!
//! 架构与安全边界：
//! - [`ffi`]：唯一允许 `unsafe` 的模块。对接 mpv client.h（手写绑定，构建期不需要安装 mpv），
//!   将原始 `mpv_handle*` 上的一切交互收拢为 owned 的消息（`core::PlayerEvent`）。
//! - [`core`]：整个模块树强制 `#[forbid(unsafe_code)]`，100% safe Rust。
//!   包含状态机、script-opts 解析、UDS IPC、leader 选举/禅让/再选举、聚合与 DBus 上报。
//!
//! 两个模块之间只通过 `std::sync::mpsc` 传递 owned 数据，`mpv_handle*` 永不进入 core。

#[forbid(unsafe_code)]
pub mod core;
pub mod ffi;
