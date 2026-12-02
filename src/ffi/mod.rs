//! mpv_open_cplugin 入口与 FFI 初始化。
//!
//! mpv 生命周期契约（mpv(1) manual, "C plugins"）：
//! "This function must not return as long as your plugin is loaded ... The
//! handle will be deallocated as soon as the plugin function returns."
//!
//! 因此入口必须阻塞到插件卸载（mpv 发来 MPV_EVENT_SHUTDOWN）之后才能返回。
//! 返回后 mpv 会立即销毁 handle —— 此前必须保证没有任何线程再触碰它。
//!
//! **重要**：本入口在插件卸载前绝不能返回，故等待 core 收尾时**不得使用
//! 任何兜底超时**。core 只在收到 SHUTDOWN / 事件通道断开时才退出，正常
//! 播放期间会一直运行。此前使用 `recv_timeout(30s)` 导致插件加载 30 秒后
//! 被入口提前返回、mpv 随即销毁 handle 并卸载插件。

pub(crate) mod bindings;
pub(crate) mod pump;

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crate::core::{dlog, run_core_with_done, FfiInit};

/// mpv C 插件入口符号。mpv dlopen 加载本 .so 后调用。
///
/// 签名须与 client.h 约定一致：`int mpv_open_cplugin(mpv_handle *client, char **args)`。
#[no_mangle]
pub extern "C" fn mpv_open_cplugin(
    handle: *mut bindings::mpv_handle,
    _args: *mut *mut c_char,
) -> c_int {
    // 收集 owned 初始化数据（此后主线程不再触碰 handle）。
    let init = unsafe { collect_init(handle) };

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_until_unload(handle, init)
    }));
    match result {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// 拉起事件泵与 core 线程，然后阻塞直至插件卸载。
///
/// 时序：
/// ```text
/// 插件加载
///   ├─ pump 线程: mpv_wait_event 循环，观察属性
///   ├─ core 线程: 20ms 步进，状态机 + 聚合上报
///   └─ 入口线程: core_done_rx.recv()  ← 无限阻塞（契约要求）
///
/// mpv 退出 → 发 MPV_EVENT_SHUTDOWN
///   pump: 发 PlayerEvent::Shutdown → break → done.send
///   core: shutdown=true → leave()（leader 禅让 / follower 退会）→ done.send
/// 入口: recv() 返回 → stop=true → mpv_wakeup(handle)
///   pump: wait_event 立即返回 → 见 stop → 退出 → done.send
/// 入口: pump_done 收到 → 返回 → mpv 销毁 handle ✓
/// ```
fn run_until_unload(handle: *mut bindings::mpv_handle, init: FfiInit) {
    /// 跨线程传递 `mpv_handle*` 的封装。
    ///
    /// 安全依据：mpv client API 约定 handle 的各接口线程安全，仅 `mpv_wait_event`
    /// 要求同一时刻至多一个线程调用 —— 本插件严格满足（事件泵线程独占）。
    /// `mpv_wakeup` 可由任意线程调用（不受 wait_event 独占限制）。handle 存续期
    /// 覆盖整个插件生命周期（入口阻塞至卸载），SHUTDOWN 后不再触碰。
    #[derive(Clone, Copy)]
    struct SendHandle(*mut bindings::mpv_handle);
    unsafe impl Send for SendHandle {}

    let send_handle = SendHandle(handle);
    let (tx, rx) = mpsc::channel();
    let (core_done_tx, core_done_rx) = mpsc::channel::<()>();
    let (pump_done_tx, pump_done_rx) = mpsc::channel::<()>();
    let stop = Arc::new(AtomicBool::new(false));

    let pump_stop = Arc::clone(&stop);
    let pump_done_inner = pump_done_tx.clone();
    let pump_res = std::thread::Builder::new()
        .name("le-ffi-pump".into())
        .spawn(move || {
            // 捕获一切 panic，绝不让插件线程击穿到 mpv。
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let h = send_handle; // 整体捕获 SendHandle（否则 disjoint capture 会绕过 Send 实现）
                pump::run(h.0, tx, pump_stop, pump_done_inner);
            }));
            let _ = pump_done_tx.send(());
        });

    let core_res = std::thread::Builder::new()
        .name("le-core".into())
        .spawn(move || run_core_with_done(rx, init, core_done_tx));

    if pump_res.is_err() || core_res.is_err() {
        eprintln!(
            "[launcher_entry] failed to spawn worker threads (pump:{}, core:{})",
            pump_res.is_ok(),
            core_res.is_ok()
        );
        // 置位停止标志 + 唤醒事件泵，并等待已启动的线程退出。
        // 若 pump 未启动，pump_done_rx 会立即返回 Disconnected（错误，可忽略）。
        stop.store(true, Ordering::SeqCst);
        unsafe { bindings::mpv_wakeup(handle); }
        let _ = pump_done_rx.recv_timeout(Duration::from_secs(5));
        return;
    }

    // 无限等待 core 收尾。
    //
    // 契约要求：入口在插件卸载前不得返回。core 只在收到 SHUTDOWN 或事件
    // 通道断开（pump 已退出）时才退出，故此处的 recv() 正是"mpv 卸载路径"。
    // 绝不能用 recv_timeout——任何兜底超时都会导致插件到点自爆。
    let _ = core_done_rx.recv();

    // 置位停止标志并唤醒事件泵。
    //
    // mpv_wakeup 使阻塞中的 mpv_wait_event 立即返回（毫秒级），pump 在下一轮
    // 循环看到 stop 后退出，无需等待 wait_event 的 1.5s 超时。handle 此刻仍
    // 有效（入口尚未返回，mpv 未销毁）。
    stop.store(true, Ordering::SeqCst);
    unsafe { bindings::mpv_wakeup(handle); }

    // 防御性兜底：stop 置位后 pump 至多再跑一轮 1.5s wait_event，5s 足够。
    // 若 5s 内未退出（理论不可能），返回后仍可能触发 handle 使用 —— 但此时
    // mpv 已进入退出流程，进程即将终止，实际无风险。
    let _ = pump_done_rx.recv_timeout(Duration::from_secs(5));
    dlog("cplugin entry returning (handle about to be freed by mpv)");
}

/// 从 mpv 读取初始化所需的字符串属性（唯一与 handle 交互的地方）。
unsafe fn collect_init(handle: *mut bindings::mpv_handle) -> FfiInit {
    FfiInit {
        config_dir: get_string(handle, "config-dir"),
        script_opts: get_string(handle, "options/script-opts"),
    }
}

unsafe fn get_string(handle: *mut bindings::mpv_handle, name: &str) -> Option<String> {
    let cname = match std::ffi::CString::new(name) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let raw = bindings::mpv_get_property_string(handle, cname.as_ptr());
    if raw.is_null() {
        return None;
    }
    let s = CStr::from_ptr(raw).to_string_lossy().into_owned();
    bindings::mpv_free(raw.cast());
    Some(s)
}