//! core 主循环：状态机 FOLLOWER / LEADER / 候选，100% safe Rust。
//!
//! 事件流：ffi 事件泵 → mpsc → run_core；本地状态变化即时上报；
//! 仅 LEADER 聚合成员状态并做 DBus 上报。

pub mod aggregate;
pub mod dbus;
pub mod election;
pub mod ipc;
pub mod opts;
pub mod player;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aggregate::{aggregate_all, Aggregator, LauncherUpdate};
use dbus::Notifier;
use election::{base_dir, take_handoff, write_handoff, ElectOutcome, Identity, Registry};
use ipc::{FramedConn, Wire};
use player::{Member, PlayerState};

/// 来自 ffi 事件泵的 owned 事件（core 不接触任何原始指针）。
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    Position(Option<f64>),
    Duration(Option<f64>),
    Paused(Option<bool>),
    Idle(bool),
    /// mpv `seeking` 属性变化：SEEK 开始/结束。
    Seeking(bool),
    Shutdown,
}

/// ffi → core 的初始化数据（全部 owned）。
#[derive(Debug, Clone, Default)]
pub struct FfiInit {
    pub config_dir: Option<String>,
    pub script_opts: Option<String>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 环境变量 LE_DEBUG 控制的调试日志。
pub fn dlog(msg: impl std::fmt::Display) {
    if std::env::var_os("LE_DEBUG").is_some() {
        eprintln!("[launcher_entry pid={}] {}", std::process::id(), msg);
    }
}

const HANDOFF_SNAPSHOT_MAX_AGE_MS: u64 = 10_000;

/// 上报节流：两次发送之间的最小间隔。
const MIN_EMIT_INTERVAL: Duration = Duration::from_millis(500);
/// 纯进度变化的上报门槛：差值 ≥1% 才值得发（其余字段变化不受此限）。
const PROGRESS_DELTA_THRESHOLD: f64 = 0.01;

enum Role {
    /// 尚未入网（下一轮触发选举）。
    Detached,
    Follower(FramedConn),
    Leader(LeaderState),
}

struct LeaderState {
    listener: UnixListener,
    conns: HashMap<u32, FramedConn>,
    pending: Vec<FramedConn>,
    members: Vec<Member>,
    /// SEEK 间隙兜底（随任期创建，易主自动重置）。
    aggregator: Aggregator,
    last_beat: Instant,
    last_lease: Instant,
}

/// 上报节流门（唯一去重/限速层）。
///
/// `propose` 判定是否该发；发送成功后调用 `confirm` 提交。
/// 发送失败不提交 → 下一轮自动重试，不会出现"缓存以为发过、实际没发"。
struct EmitGate {
    /// desktop → (最后成功下发的状态, 时间)
    last_sent: HashMap<String, (LauncherUpdate, Instant)>,
}

impl EmitGate {
    fn new() -> Self {
        EmitGate { last_sent: HashMap::new() }
    }

    fn propose(&self, desktop: &str, u: &LauncherUpdate) -> bool {
        match self.last_sent.get(desktop) {
            None => true,
            Some((prev, ts)) => {
                if prev == u {
                    return false; // 无任何变化
                }
                if Instant::now().duration_since(*ts) < MIN_EMIT_INTERVAL {
                    return false; // 距上次发送太近
                }
                // 纯进度微变（<1%）不单独上报；其余字段变化（如 visible 翻转）放行
                !(prev.progress_visible == u.progress_visible
                    && (prev.progress - u.progress).abs() < PROGRESS_DELTA_THRESHOLD)
            }
        }
    }

    fn confirm(&mut self, desktop: &str, u: LauncherUpdate) {
        self.last_sent.insert(desktop.to_string(), (u, Instant::now()));
    }
}

/// 插件主入口（在独立线程上运行；panic 自吞，不影响 mpv）。
pub fn run_core(rx: Receiver<PlayerEvent>, init: FfiInit) {
    let (done, _) = std::sync::mpsc::channel();
    run_core_with_done(rx, init, done);
}

/// 同 [`run_core`]，但在收尾（含 panic 路径）后向 `done` 发送完成信号，
/// 供 ffi 入口在返回前等待插件完全收尾（mpv 生命周期契约）。
pub fn run_core_with_done(rx: Receiver<PlayerEvent>, init: FfiInit, done: std::sync::mpsc::Sender<()>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_inner(rx, init);
    }));
    if let Err(p) = result {
        dlog(format!(
            "core thread panicked: {}",
            p.downcast_ref::<String>().cloned().unwrap_or_else(|| "non-string panic".into())
        ));
    }
    let _ = done.send(());
}

fn run_inner(rx: Receiver<PlayerEvent>, init: FfiInit) {
    let opts = opts::load(init.config_dir.as_deref(), init.script_opts.as_deref());
    dlog(format!("starting, desktop={}", opts.desktop));

    let Some(base) = base_dir() else {
        dlog("no usable runtime dir (XDG_RUNTIME_DIR and /tmp fallback both failed)");
        return;
    };
    let registry = Registry::new(&base);
    let mut me = Member {
        pid: std::process::id(),
        start_ms: now_ms(),
        desktop: opts.desktop.clone(),
        state: PlayerState::default(),
        playing_since_ms: None,
        last_seen_ms: now_ms(),
        last_action_ms: now_ms(),
    };
    let identity = Identity { pid: me.pid, start_ms: me.start_ms };

    let mut state = PlayerState::default();
    let mut notifier = Notifier::new();
    let mut emit_gate = EmitGate::new();
    let mut role = Role::Detached;
    let mut last_leader_seen = Instant::now();

    loop {
        // 1) 消费本地播放事件
        let mut changed = false;
        let mut shutdown = false;
        loop {
            match rx.try_recv() {
                Ok(PlayerEvent::Shutdown) => {
                    dlog("received MPV_EVENT_SHUTDOWN → leaving");
                    shutdown = true;
                    break;
                }
                Ok(ev) => changed |= apply_event(
                    &mut state,
                    &mut me.playing_since_ms,
                    &mut me.last_action_ms,
                    ev,
                ),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    dlog("event channel disconnected (pump exited) → leaving");
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            leave(&mut role, &base, &registry, &me);
            return;
        }
        me.last_seen_ms = now_ms();

        // 2) 状态机推进（mem::replace 避免跨轮次的所有权问题）
        let mut taken = std::mem::replace(&mut role, Role::Detached);
        match &mut taken {
            Role::Detached => {
                match election::elect(&base, &identity) {
                    ElectOutcome::Followed(stream) => {
                        let mut fc = FramedConn::new(stream);
                        let _ = fc.send(&Wire::Hello {
                            pid: me.pid,
                            start_ms: me.start_ms,
                            desktop: me.desktop.clone(),
                        });
                        let _ = fc.send(&Wire::State {
                            state: state.clone(),
                            playing_since_ms: me.playing_since_ms,
                            last_action_ms: me.last_action_ms,
                        });
                        dlog("joined existing leader as follower");
                        last_leader_seen = Instant::now();
                        taken = Role::Follower(fc);
                    }
                    ElectOutcome::Elected(listener) => {
                        dlog("became LEADER");
                        let members = bootstrap_members(&registry, &me);
                        let mut ls = LeaderState {
                            listener,
                            conns: HashMap::new(),
                            pending: Vec::new(),
                            members,
                            aggregator: Aggregator::new(),
                            last_beat: Instant::now(),
                            last_lease: Instant::now(),
                        };
                        renew_lease(&registry, &identity);
                        ls.upsert_self(&me);
                        taken = Role::Leader(ls);
                    }
                    ElectOutcome::Failed => {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
            Role::Follower(fc) => {
                if changed {
                    let _ = fc.send(&Wire::State {
                        state: state.clone(),
                        playing_since_ms: me.playing_since_ms,
                        last_action_ms: me.last_action_ms,
                    });
                }
                match fc.poll() {
                    Ok(Some(Wire::Members { .. })) | Ok(Some(Wire::Pong { .. })) => {
                        last_leader_seen = Instant::now();
                    }
                    Ok(Some(Wire::Ping { ts_ms })) => {
                        last_leader_seen = Instant::now();
                        let _ = fc.send(&Wire::Pong { ts_ms });
                    }
                    Ok(Some(Wire::Handoff { members })) => {
                        // 禅让：leader 已 unlink hub.sock，立即接管
                        dlog("received HANDOFF → taking over as LEADER");
                        let _ = fc.send(&Wire::HandoffAck);
                        match election::bind_hub(&base) {
                            election::BindResult::Bound(listener) => {
                                let mut members = members;
                                for m in members.iter_mut() {
                                    m.last_seen_ms = now_ms();
                                }
                                let mut ls = LeaderState {
                                    listener,
                                    conns: HashMap::new(),
                                    pending: Vec::new(),
                                    members,
                                    aggregator: Aggregator::new(),
                                    last_beat: Instant::now(),
                                    last_lease: Instant::now(),
                                };
                                renew_lease(&registry, &identity);
                                ls.upsert_self(&me);
                                taken = Role::Leader(ls);
                            }
                            election::BindResult::AlreadyServed(stream) => {
                                // 有别的成员抢先接管 → 变 follower
                                let mut nfc = FramedConn::new(stream);
                                let _ = nfc.send(&Wire::Hello {
                                    pid: me.pid,
                                    start_ms: me.start_ms,
                                    desktop: me.desktop.clone(),
                                });
                                let _ = nfc.send(&Wire::State {
                                    state: state.clone(),
                                    playing_since_ms: me.playing_since_ms,
                                    last_action_ms: me.last_action_ms,
                                });
                                last_leader_seen = Instant::now();
                                taken = Role::Follower(nfc);
                            }
                            election::BindResult::Failed(e) => {
                                dlog(format!("handoff bind failed: {e}"));
                                taken = Role::Detached;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {}
                    Err(_) => {
                        dlog("hub connection lost → re-election");
                        taken = Role::Detached;
                    }
                }
                // 心跳看门狗：超过 4s 无 leader 消息 → 再选举
                if let Role::Follower(_) = taken {
                    if last_leader_seen.elapsed() > Duration::from_millis(election::STALE_MEMBER_MS) {
                        dlog("leader heartbeat timeout → re-election");
                        taken = Role::Detached;
                    }
                }
            }
            Role::Leader(ls) => {
                if changed {
                    let mut me2 = me.clone();
                    me2.state = state.clone();
                    me2.playing_since_ms = me.playing_since_ms;
                    me2.last_seen_ms = now_ms();
                    ls.upsert_self(&me2);
                }
                ls.accept();
                let member_delta = ls.poll_conns();
                let pruned = ls.prune_stale();
                if member_delta || pruned || changed {
                    dlog(format!("members: {:?}", ls.members.iter().map(|m| (m.pid, m.state.playing())).collect::<Vec<_>>()));
                }
                if ls.last_beat.elapsed() > Duration::from_millis(election::HEARTBEAT_MS) {
                    let mut me2 = me.clone();
                    me2.state = state.clone();
                    me2.last_seen_ms = now_ms();
                    ls.upsert_self(&me2);
                    ls.broadcast(&Wire::Members { members: ls.members.clone() });
                    ls.last_beat = Instant::now();
                }
                if ls.last_lease.elapsed() > Duration::from_millis(election::LEASE_MS / 2) {
                    renew_lease(&registry, &identity);
                    ls.last_lease = Instant::now();
                }
            }
        }
        role = taken;

        // 3) 仅 LEADER 聚合并上报（EmitGate 单层去重/限速；SEEK 间隙兜底）
        if let Role::Leader(ls) = &mut role {
            let updates = aggregate_all(&ls.members);
            for (desktop, raw) in updates {
                let u = ls.aggregator.apply_fallback(&desktop, raw);
                if emit_gate.propose(&desktop, &u) {
                    if notifier.emit(&desktop, u.clone()) {
                        emit_gate.confirm(&desktop, u.clone());
                        dlog(format!(
                            "emit {} progress={:.3} visible={}",
                            desktop, u.progress, u.progress_visible
                        ));
                    }
                    // 发送失败不 confirm，下一轮自动重试
                }
            }
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------
// 本地状态
// ---------------------------------------------------------------------------

/// 将播放事件合并进本地状态，返回是否发生变化。
fn apply_event(
    state: &mut PlayerState,
    playing_since: &mut Option<u64>,
    last_action: &mut u64,
    ev: PlayerEvent,
) -> bool {
    match ev {
        PlayerEvent::Position(p) => {
            if state.pos != p {
                state.pos = p;
                true
            } else {
                false
            }
        }
        PlayerEvent::Duration(d) => {
            let changed = state.duration != d;
            state.duration = d;
            if changed {
                *last_action = now_ms(); // 切歌大致会经过 duration 变化
            }
            changed
        }
        PlayerEvent::Paused(None) => false,
        PlayerEvent::Paused(p) => {
            let changed = state.paused != p;
            state.paused = p;
            match p {
                Some(false) => {
                    // 仅"暂停→播放"的切换刷新，重复事件不刷
                    if playing_since.is_none() {
                        *playing_since = Some(now_ms());
                        *last_action = now_ms();
                    }
                }
                Some(true) => {
                    *playing_since = None;
                }
                None => {}
            }
            changed
        }
        PlayerEvent::Seeking(s) => {
            let was = state.seeking.unwrap_or(false);
            state.seeking = Some(s);
            if was && !s {
                *last_action = now_ms(); // SEEK 完成 → 视为用户操作
            }
            was != s
        }
        PlayerEvent::Idle(i) => {
            let mut changed = state.idle != Some(i);
            state.idle = Some(i);
            if i {
                if state.pos.take().is_some() {
                    changed = true;
                }
                if state.duration.take().is_some() {
                    changed = true;
                }
                *playing_since = None;
            }
            changed
        }
        PlayerEvent::Shutdown => false,
    }
}

// ---------------------------------------------------------------------------
// Leader 侧
// ---------------------------------------------------------------------------

impl LeaderState {
    fn upsert_self(&mut self, me: &Member) {
        if let Some(m) = self.members.iter_mut().find(|m| m.pid == me.pid) {
            *m = me.clone();
        } else {
            self.members.push(me.clone());
        }
    }

    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    self.pending.push(FramedConn::new(sock));
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    /// 轮询所有连接；返回成员表是否有变化。
    fn poll_conns(&mut self) -> bool {
        let mut changed = false;

        // 待握手连接：等 Hello
        let mut keep = Vec::new();
        let mut pending = std::mem::take(&mut self.pending);
        for mut pc in pending.drain(..) {
            match pc.poll() {
                Ok(Some(Wire::Hello { pid, start_ms, desktop })) => {
                    if let Some(m) = self.members.iter_mut().find(|m| m.pid == pid) {
                        m.start_ms = start_ms;
                        m.desktop = desktop;
                        m.last_seen_ms = now_ms();
                    } else {
                        self.members.push(Member {
                            pid,
                            start_ms,
                            desktop,
                            state: PlayerState::default(),
                            playing_since_ms: None,
                            last_seen_ms: now_ms(),
                            last_action_ms: now_ms(), // 避免 0 值排最后
                        });
                    }
                    self.conns.insert(pid, pc);
                    changed = true;
                }
                Ok(Some(_)) => keep.push(pc),
                Ok(None) => keep.push(pc),
                Err(_) => { /* 握手前断开，直接丢弃 */ }
            }
        }
        self.pending = keep;

        // 已入会连接
        let mut dead: Vec<u32> = Vec::new();
        for (pid, fc) in self.conns.iter_mut() {
            loop {
                match fc.poll() {
                    Ok(Some(Wire::State { state, playing_since_ms, last_action_ms })) => {
                        if let Some(m) = self.members.iter_mut().find(|m| m.pid == *pid) {
                            if m.state != state
                                || m.playing_since_ms != playing_since_ms
                                || m.last_action_ms != last_action_ms
                            {
                                m.state = state;
                                m.playing_since_ms = playing_since_ms;
                                m.last_action_ms = last_action_ms;
                                changed = true;
                            }
                            m.last_seen_ms = now_ms();
                        }
                    }
                    Ok(Some(Wire::Ping { ts_ms })) => {
                        let _ = fc.send(&Wire::Pong { ts_ms });
                        if let Some(m) = self.members.iter_mut().find(|m| m.pid == *pid) {
                            m.last_seen_ms = now_ms();
                        }
                    }
                    Ok(Some(Wire::Goodbye { pid })) => {
                        // 放入 dead 列表统一处理，避免在迭代 conns 时修改它
                        if !dead.contains(&pid) {
                            dead.push(pid);
                        }
                        changed = true;
                        break;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        dead.push(*pid);
                        break;
                    }
                }
            }
        }
        for pid in dead {
            self.conns.remove(&pid);
            self.members.retain(|m| m.pid != pid);
            changed = true;
        }
        changed
    }

    /// 剔除失活成员（崩溃的 follower 不会发 Goodbye）。
    fn prune_stale(&mut self) -> bool {
        let cutoff = now_ms().saturating_sub(election::STALE_MEMBER_MS);
        let before = self.members.len();
        self.members.retain(|m| m.last_seen_ms > cutoff || m.pid == std::process::id());
        before != self.members.len()
    }

    fn broadcast(&mut self, msg: &Wire) {
        let mut dead: Vec<u32> = Vec::new();
        for (pid, fc) in self.conns.iter_mut() {
            if fc.send(msg).is_err() {
                dead.push(*pid);
            }
        }
        for pid in dead {
            self.conns.remove(&pid);
            self.members.retain(|m| m.pid != pid);
        }
    }
}

/// 新 leader 的初始成员表：本实例 + 未过期的禅让快照（若有）。
fn bootstrap_members(registry: &Registry, me: &Member) -> Vec<Member> {
    let mut members = vec![me.clone()];
    if let Some(mut snapshot) = take_handoff(registry, HANDOFF_SNAPSHOT_MAX_AGE_MS) {
        dlog(format!("adopting handoff snapshot with {} members", snapshot.len()));
        for m in snapshot.iter_mut() {
            if m.pid == me.pid {
                continue;
            }
            m.last_seen_ms = now_ms(); // 先视作存活，心跳/剔除机制会收敛
            members.push(m.clone());
        }
    }
    members
}

fn renew_lease(registry: &Registry, identity: &Identity) {
    election::renew_lease(registry, identity);
}

// ---------------------------------------------------------------------------
// 退出：禅让（leader）或退会（follower）
// ---------------------------------------------------------------------------

fn leave(role: &mut Role, base: &PathBuf, registry: &Registry, me: &Member) {
    match role {
        Role::Leader(ls) => {
            // 1) 快照 + 清租约（继任者选举的依据）
            write_handoff(registry, ls.members.clone());
            // 2) unlink hub.sock，为继任者腾位（先于 Handoff 发送）
            let _ = std::fs::remove_file(election::hub_sock(base));
            // 3) 选资历最老的存活继任者
            let cutoff = now_ms().saturating_sub(election::STALE_MEMBER_MS);
            let mut cands: Vec<&Member> = ls
                .members
                .iter()
                .filter(|m| m.pid != me.pid && m.last_seen_ms > cutoff)
                .collect();
            cands.sort_by_key(|m| (m.start_ms, m.pid));
            if let Some(succ) = cands.first() {
                dlog(format!("handing off to pid={}", succ.pid));
                if let Some(fc) = ls.conns.get_mut(&succ.pid) {
                    let _ = fc.send(&Wire::Handoff { members: ls.members.clone() });
                    // 等 ACK（有界）
                    let _ = fc.stream().set_read_timeout(Some(Duration::from_millis(300)));
                    let _ = fc.poll();
                }
            } else {
                dlog("no living member to hand off to");
            }
            // 4) 告别全员
            ls.broadcast(&Wire::Goodbye { pid: me.pid });
            let _ = std::fs::remove_file(election::hub_sock(base));
            dlog("leader left cleanly");
        }
        Role::Follower(fc) => {
            let _ = fc.send(&Wire::Goodbye { pid: me.pid });
            dlog("follower left cleanly");
        }
        Role::Detached => {
            // 无网络角色，仅快照供未来实例参考
            write_handoff(registry, vec![me.clone()]);
        }
    }
    dlog("leave() done");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_completion_refreshes_last_action() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(true));
        let t0 = action;
        std::thread::sleep(Duration::from_millis(5));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(false));
        assert!(action > t0);
        assert_eq!(st.seeking, Some(false));
    }

    #[test]
    fn resume_refreshes_last_action_only_on_transition() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Paused(Some(true)));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Paused(Some(false)));
        let after_resume = action;
        assert!(after_resume > 0);
        std::thread::sleep(Duration::from_millis(5));
        // 重复的 paused=false 不应刷新
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Paused(Some(false)));
        assert_eq!(action, after_resume);
    }

    #[test]
    fn duration_change_refreshes_last_action() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(Some(100.0)));
        let t0 = action;
        std::thread::sleep(Duration::from_millis(5));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(Some(200.0)));
        assert!(action > t0);
    }
}
