//! DBus 上报：广播 `com.canonical.Unity.LauncherEntry.Update` 信号。
//!
//! 仅 LEADER 会调用本模块。信号广播到 Session Bus，由 dash-to-dock / Plank /
//! Unity 等 launcher 监听接收。去重：属性未变化时静默跳过。

use std::collections::HashMap;

use zbus::blocking::Connection;
use zbus::message::Message;
use zbus::zvariant::Value;

use super::aggregate::LauncherUpdate;
use super::dlog;

pub const SIGNAL_IFACE: &str = "com.canonical.Unity.LauncherEntry";
pub const SIGNAL_MEMBER: &str = "Update";

pub struct Notifier {
    conn: Option<Connection>,
    last_by_desktop: HashMap<String, String>,
}

impl Notifier {
    pub fn new() -> Self {
        Notifier { conn: None, last_by_desktop: HashMap::new() }
    }

    /// 确保 Session Bus 连接存在（惰性建立；失败不致命，可稍后重试）。
    pub fn ensure(&mut self) -> bool {
        if self.conn.is_some() {
            return true;
        }
        match Connection::session() {
            Ok(c) => {
                self.conn = Some(c);
                true
            }
            Err(e) => {
                dlog(format!("dbus: session bus unavailable: {e}"));
                false
            }
        }
    }

    /// 发送一条 Update 信号。返回是否（尝试）成功。
    pub fn emit(&mut self, desktop: &str, u: LauncherUpdate) -> bool {
        if !self.ensure() {
            return false;
        }
        let key = format!(
            "{}|{:.4}|{}|{}|{}",
            desktop, u.progress, u.progress_visible, u.count, u.count_visible
        );
        if self.last_by_desktop.get(desktop) == Some(&key) {
            return true; // 无变化，静默
        }
        match self.send_raw(desktop, &u) {
            Ok(()) => {
                self.last_by_desktop.insert(desktop.to_string(), key);
                true
            }
            Err(e) => {
                dlog(format!("dbus: emit failed: {e}"));
                // 连接可能已死，丢弃以触发下次重连
                self.conn = None;
                self.last_by_desktop.remove(desktop);
                false
            }
        }
    }

    fn send_raw(&self, desktop: &str, u: &LauncherUpdate) -> zbus::Result<()> {
        let uri = format!("application://{}", desktop);
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("progress", Value::F64(u.progress));
        props.insert("progress-visible", Value::Bool(u.progress_visible));
        props.insert("count", Value::I64(u.count));
        props.insert("count-visible", Value::Bool(u.count_visible));
        let path = format!("/com/canonical/unity/launcherentry/{}", std::process::id());
        let msg = Message::signal(path, SIGNAL_IFACE, SIGNAL_MEMBER)?
            .build(&(uri, props))?;
        self.conn.as_ref().expect("checked").send(&msg)?;
        Ok(())
    }
}
