//! DBus 上报：广播 `com.canonical.Unity.LauncherEntry.Update` 信号。
//!
//! 仅 LEADER 会调用本模块。信号广播到 Session Bus，由 dash-to-dock / Plank /
//! Unity 等 launcher 监听接收。只携带 `progress` / `progress-visible` 两个
//! 属性（count/count-visible 不再上报）。去重与节流由 core 侧的 EmitGate
//! 统一负责（单层），本模块只负责发送与失败处理（失败时丢弃连接，下轮重试）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::message::Message;
use zbus::zvariant::Value;

use super::aggregate::LauncherUpdate;
use super::dlog;

pub const SIGNAL_IFACE: &str = "com.canonical.Unity.LauncherEntry";
pub const SIGNAL_MEMBER: &str = "Update";

/// 连续连接/发送失败后的重试退避：避免 session bus 不可用时每 20ms 重连一次。
const RETRY_BACKOFF: Duration = Duration::from_millis(1000);

pub struct Notifier {
    conn: Option<Connection>,
    /// 上次失败时刻；在此之前 `emit` 直接返回 false，不再尝试连接。
    last_failure: Option<Instant>,
}

impl Notifier {
    pub fn new() -> Self {
        Notifier { conn: None, last_failure: None }
    }

    /// 确保 Session Bus 连接存在（惰性建立；失败不致命，退避后重试）。
    pub fn ensure(&mut self) -> bool {
        if self.conn.is_some() {
            return true;
        }
        if let Some(t) = self.last_failure {
            if t.elapsed() < RETRY_BACKOFF {
                return false;
            }
        }
        match Connection::session() {
            Ok(c) => {
                self.conn = Some(c);
                self.last_failure = None;
                true
            }
            Err(e) => {
                dlog(format!("dbus: session bus unavailable: {e}"));
                self.last_failure = Some(Instant::now());
                false
            }
        }
    }

    /// 发送一条 Update 信号。返回是否成功；失败时丢弃连接并进入退避，下轮再重连。
    pub fn emit(&mut self, desktop: &str, u: &LauncherUpdate) -> bool {
        if !self.ensure() {
            return false;
        }
        match self.send_raw(desktop, &u) {
            Ok(()) => true,
            Err(e) => {
                dlog(format!("dbus: emit failed: {e}"));
                // 连接可能已死，丢弃以触发退避后的重连
                self.conn = None;
                self.last_failure = Some(Instant::now());
                false
            }
        }
    }

    fn send_raw(&self, desktop: &str, u: &LauncherUpdate) -> zbus::Result<()> {
        let uri = format!("application://{}", desktop);
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("progress", Value::F64(u.progress));
        props.insert("progress-visible", Value::Bool(u.progress_visible));
        let path = format!("/com/canonical/unity/launcherentry/{}", std::process::id());
        let msg = Message::signal(path, SIGNAL_IFACE, SIGNAL_MEMBER)?.build(&(uri, props))?;
        self.conn.as_ref().expect("checked").send(&msg)?;
        Ok(())
    }
}
