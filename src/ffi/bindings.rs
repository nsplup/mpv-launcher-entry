//! 手写的 mpv client.h 函数子集绑定。
//!
//! 常量由 `build.rs` 在构建期生成：优先解析系统 mpv/client.h（可用环境变量
//! `MPV_CLIENT_H` 显式指定路径），未找到时回退到与上游核对过的固定值。
//! 所有符号由 mpv 在运行期通过 dlopen 解析，构建期无需安装 mpv。
#![allow(non_camel_case_types, dead_code)]

use std::os::raw::{c_char, c_double, c_int, c_void};

/// mpv_handle —— 对 core 完全不透明，仅存在于本模块。
pub type mpv_handle = c_void;

// 常量（MPV_FORMAT_* / MPV_EVENT_*）由 build.rs 生成：
include!(concat!(env!("OUT_DIR"), "/mpv_constants.rs"));

/// struct mpv_event
#[repr(C)]
pub struct mpv_event {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

/// struct mpv_event_property
#[repr(C)]
pub struct mpv_event_property {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

extern "C" {
    pub fn mpv_observe_property(
        ctx: *mut mpv_handle,
        reply_userdata: u64,
        name: *const c_char,
        format: c_int,
    ) -> c_int;
    pub fn mpv_wait_event(ctx: *mut mpv_handle, timeout: c_double) -> *mut mpv_event;
    pub fn mpv_wakeup(ctx: *mut mpv_handle);
    pub fn mpv_get_property_string(ctx: *mut mpv_handle, name: *const c_char) -> *mut c_char;
    pub fn mpv_free(data: *mut c_void);
}
