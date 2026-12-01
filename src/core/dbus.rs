//! DBus 上报：广播 `com.canonical.Unity.LauncherEntry.Update` 信号。
//!
//! 仅 LEADER 会调用本模块。信号广播到 Session Bus，由 dash-to-dock / Plank /
//! Unity 等 launcher 监听接收。只携带 `progress` / `progress-visible` 两个
//! 属性（count/count-visible 不再上报）。去重与节流由 core 侧的 EmitGate
//! 统一负责（单层），本模块只负责发送与失败处理（失败时丢弃连接，下轮重试）。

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
}

impl Notifier {
    pub fn new() -> Self {
        Notifier { conn: None }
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

    /// 发送一条 Update 信号。返回是否成功；失败时丢弃连接以便下轮重连重试。
    pub fn emit(&mut self, desktop: &str, u: LauncherUpdate) -> bool {
        if !self.ensure() {
            return false;
        }
        match self.send_raw(desktop, &u) {
            Ok(()) => true,
            Err(e) => {
                dlog(format!("dbus: emit failed: {e}"));
                // 连接可能已死，丢弃以触发下次重连
                self.conn = None;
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

/// 供测试/外部检查属性字典构成（无副作用）。
#[allow(dead_code)]
pub(crate) fn props_for_test(u: &LauncherUpdate) -> HashMap<&'static str, Value<'_>> {
    let mut props: HashMap<&str, Value> = HashMap::new();
    props.insert("progress", Value::F64(u.progress));
    props.insert("progress-visible", Value::Bool(u.progress_visible));
    props
}
