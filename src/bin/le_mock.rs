//! le-mock：模拟 mpv 实例的 core 运行器（无 mpv 依赖）。
//!
//! 用途：在没有 mpv 的环境（CI/容器）里联调 UDS 选举 / 禅让 / 再选举 / DBus 上报。
//! 行为：模拟播放进度每秒 +1；stdin 收到 "q" 或 EOF 时触发与 mpv 退出一致的
//! Shutdown 流程（leader 执行禅让）；"p" 切换暂停（原子变量同步给模拟泵）。
//!
//! 用法：
//!   le-mock --desktop=a.desktop [--duration=900] [--pause-at=10] [--start-paused]

use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use mpv_launcher_entry::core::{run_core, FfiInit, PlayerEvent};

const TICK_MS: u64 = 1000;

fn main() {
    let mut desktop = "mpv.desktop".to_string();
    let mut duration = 900.0f64;
    let mut pause_at: Option<f64> = None;
    let mut start_paused = false;

    for a in std::env::args().skip(1) {
        if let Some(v) = a.strip_prefix("--desktop=") {
            desktop = v.to_string();
        } else if let Some(v) = a.strip_prefix("--duration=") {
            duration = v.parse().unwrap_or(900.0);
        } else if let Some(v) = a.strip_prefix("--pause-at=") {
            pause_at = v.parse().ok();
        } else if a == "--start-paused" {
            start_paused = true;
        }
    }

    let (tx, rx) = mpsc::channel::<PlayerEvent>();
    let paused = Arc::new(AtomicBool::new(start_paused));

    // stdin 监听：EOF 或 "q" → Shutdown（与 mpv 退出等价）；"p" → 暂停切换
    let tx_in = tx.clone();
    let paused_in = Arc::clone(&paused);
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    let l = l.trim();
                    if l == "q" || l == "quit" {
                        let _ = tx_in.send(PlayerEvent::Shutdown);
                        return;
                    }
                    if l == "p" {
                        let now = !paused_in.load(Ordering::SeqCst);
                        paused_in.store(now, Ordering::SeqCst);
                        let _ = tx_in.send(PlayerEvent::Paused(Some(now)));
                    }
                }
                Err(_) => {
                    let _ = tx_in.send(PlayerEvent::Shutdown);
                    return;
                }
            }
        }
        let _ = tx_in.send(PlayerEvent::Shutdown);
    });

    // 模拟事件泵：进度每秒 +1（暂停时冻结）
    let tx_pump = tx.clone();
    let paused_pump = Arc::clone(&paused);
    thread::spawn(move || {
        let mut t = 0.0f64;
        let mut duration_sent = false;
        let mut last_paused: Option<bool> = None;
        loop {
            if !duration_sent {
                let _ = tx_pump.send(PlayerEvent::Duration(Some(duration)));
                duration_sent = true;
            }
            let p = paused_pump.load(Ordering::SeqCst);
            if last_paused != Some(p) {
                let _ = tx_pump.send(PlayerEvent::Paused(Some(p)));
                last_paused = Some(p);
            }
            let _ = tx_pump.send(PlayerEvent::Position(Some(t)));
            if !p {
                t += TICK_MS as f64 / 1000.0;
                if let Some(pat) = pause_at {
                    if t >= pat {
                        paused_pump.store(true, Ordering::SeqCst);
                    }
                }
            }
            thread::sleep(Duration::from_millis(TICK_MS));
        }
    });

    run_core(
        rx,
        FfiInit {
            config_dir: None,
            // 通过 --script-opts 通道传入 desktop，走真实解析路径
            script_opts: Some(format!(
                "{}desktop={}",
                mpv_launcher_entry::core::opts::SCRIPT_OPTS_PREFIX,
                desktop
            )),
        },
    );
}
