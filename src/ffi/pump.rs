//! 事件泵：mpv 属性观察 + mpv_wait_event 循环。
//!
//! 本模块把 FFI 世界（原始指针 / mpv_handle*）的全部操作收拢于此，
//! 对外只产出 owned 的 [`PlayerEvent`]（定义在 core，避免反向依赖）。
//!
//! ## 夺权事件来源
//!
//! core 侧的事件驱动仲裁需要以下夺权事件，全部由本模块产生：
//! - `FileLoaded`：`MPV_EVENT_FILE_LOADED`（启动 / 切歌）；
//! - `Paused(false)`：`pause` 属性变为 false（resume）；
//! - `Seeking(true)`：`seeking` 属性变为 true（开始拖拽）；
//! - `Fullscreen(true)`：`fullscreen` 属性变为 true（进入全屏）。
//!
//! `focused` 属性只用于兜底排序，不产生夺权语义；在部分 VO（SDL、终端）
//! 上可能不可用，`mpv_observe_property` 失败时静默忽略即可——缺失该属性
//! 不影响正确性，仅少一个 tie-breaker。

use std::ffi::{CStr, CString};
use std::os::raw::c_int;
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::bindings::{self, mpv_handle};
use crate::core::PlayerEvent;

/// 事件泵主循环。在独立线程上运行，独占 `mpv_wait_event`。
///
/// 生命周期遵循 mpv cplugin 语义：mpv 卸载/退出时会销毁 handle 并投递
/// MPV_EVENT_SHUTDOWN，收到后必须立刻停止使用 handle 并结束线程。
/// `stop` 是兜底停止标志（SHUTDOWN 丢失时由入口置位），`done` 在线程
/// 结束时发信号，供入口等待后再返回。
pub(crate) fn run(
    handle: *mut mpv_handle,
    tx: Sender<PlayerEvent>,
    stop: Arc<AtomicBool>,
    done: Sender<()>,
) {
    unsafe {
        observe(handle, "time-pos", bindings::MPV_FORMAT_DOUBLE);
        observe(handle, "duration", bindings::MPV_FORMAT_DOUBLE);
        observe(handle, "pause", bindings::MPV_FORMAT_FLAG);
        observe(handle, "idle-active", bindings::MPV_FORMAT_FLAG);
        observe(handle, "seeking", bindings::MPV_FORMAT_FLAG);
        // 进入全屏是夺权事件；退出全屏仅刷新 last_action。
        observe(handle, "fullscreen", bindings::MPV_FORMAT_FLAG);
        // 焦点仅用于兜底排序；部分 VO 不支持，observe 失败可忽略。
        observe(handle, "focused", bindings::MPV_FORMAT_FLAG);
    }

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let ev = unsafe { bindings::mpv_wait_event(handle, 1.5) };
        if ev.is_null() {
            continue;
        }
        let (event_id, data) = unsafe { ((*ev).event_id, (*ev).data) };
        match event_id {
            bindings::MPV_EVENT_PROPERTY_CHANGE => {
                if data.is_null() {
                    continue;
                }
                let prop = unsafe { &*(data as *const bindings::mpv_event_property) };
                if let Some((_name, value)) = unsafe { read_property(prop) } {
                    // 发送失败说明 core 已退出（进程退出中），直接结束。
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
            bindings::MPV_EVENT_FILE_LOADED => {
                // 新文件已加载并开始播放：夺权事件（启动 / 切歌）。
                // data 恒为 null，无需读取。
                if tx.send(PlayerEvent::FileLoaded).is_err() {
                    break;
                }
            }
            bindings::MPV_EVENT_SHUTDOWN => {
                let _ = tx.send(PlayerEvent::Shutdown);
                break; // 此后不得再触碰 handle
            }
            bindings::MPV_EVENT_NONE => { /* 等待超时，继续 */ }
            bindings::MPV_EVENT_QUEUE_OVERFLOW => { /* 事件丢失，属性观察会自动补齐 */ }
            _ => {}
        }
    }
    let _ = done.send(());
}

unsafe fn observe(handle: *mut mpv_handle, name: &str, format: c_int) {
    if let Ok(cname) = CString::new(name) {
        // 返回值为错误码；不支持该属性的 VO 会失败，静默忽略即可。
        let _ = bindings::mpv_observe_property(handle, 0, cname.as_ptr(), format);
    }
}

/// 读取一条属性变更，转换为安全的 owned 值。
unsafe fn read_property(
    prop: &bindings::mpv_event_property,
) -> Option<(String, PlayerEvent)> {
    if prop.name.is_null() {
        return None;
    }
    let name = CStr::from_ptr(prop.name).to_string_lossy().into_owned();
    let ev = match (name.as_str(), prop.format) {
        ("time-pos", bindings::MPV_FORMAT_DOUBLE) if !prop.data.is_null() => {
            PlayerEvent::Position(Some(unsafe { *(prop.data as *const f64) }))
        }
        ("time-pos", _) => PlayerEvent::Position(None),
        ("duration", bindings::MPV_FORMAT_DOUBLE) if !prop.data.is_null() => {
            PlayerEvent::Duration(Some(unsafe { *(prop.data as *const f64) }))
        }
        ("duration", _) => PlayerEvent::Duration(None),
        ("pause", bindings::MPV_FORMAT_FLAG) if !prop.data.is_null() => {
            let v = unsafe { *(prop.data as *const c_int) };
            PlayerEvent::Paused(Some(v != 0))
        }
        ("pause", _) => PlayerEvent::Paused(None),
        ("idle-active", bindings::MPV_FORMAT_FLAG) if !prop.data.is_null() => {
            let v = unsafe { *(prop.data as *const c_int) };
            PlayerEvent::Idle(v != 0)
        }
        // seeking 的 data 为 null 表示"属性暂不可用"（seek 进行中会周期性出现），
        // 不能据此伪造 Seeking(false)，否则 seeking 状态抖动、primary 会切走。
        // 直接忽略该事件，保持上一次 seeking 状态。
        ("seeking", bindings::MPV_FORMAT_FLAG) if !prop.data.is_null() => {
            let v = unsafe { *(prop.data as *const c_int) };
            PlayerEvent::Seeking(v != 0)
        }
        ("seeking", _) => return None,
        // fullscreen data 为 null 表示暂不可用：保持上次值，不伪造 false
        // （否则会在全屏切换期间产生一次多余的 Fullscreen(false)，
        //  虽非夺权事件，但会刷新 last_action 并触发无谓上报）。
        ("fullscreen", bindings::MPV_FORMAT_FLAG) if !prop.data.is_null() => {
            let v = unsafe { *(prop.data as *const c_int) };
            PlayerEvent::Fullscreen(v != 0)
        }
        ("fullscreen", _) => return None,
        // focused 同上：不可用时保持上次值。
        ("focused", bindings::MPV_FORMAT_FLAG) if !prop.data.is_null() => {
            let v = unsafe { *(prop.data as *const c_int) };
            PlayerEvent::Focused(v != 0)
        }
        ("focused", _) => return None,
        _ => return None,
    };
    Some((name, ev))
}