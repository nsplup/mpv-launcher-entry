//! core 主循环：状态机 FOLLOWER / LEADER / 候选，100% safe Rust。
//!
//! 事件流：ffi 事件泵 → mpsc → run_core；本地状态变化即时上报；
//! 仅 LEADER 聚合成员状态并做 DBus 上报。
//!
//! ## primary 仲裁
//!
//! 事件驱动粘性持有者（见 `aggregate` 模块文档）。夺权事件
//! （`FileLoaded` / `Paused(false)` / `Seeking(true)` / `Fullscreen(true)`）
//! 由 `apply_event` 返回的 `intent` 标记；leader 侧调用
//! `Aggregator::on_intent` 锁定 primary，follower 侧通过 `Wire::State.intent`
//! 上报给 leader。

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

use aggregate::{group_by_desktop, Aggregator, LauncherUpdate};
use dbus::Notifier;
use election::{
    base_dir, can_remove_hub, claim_lease, take_handoff, write_handoff, ElectOutcome, Identity,
    Registry,
};
use ipc::{FramedConn, Wire};
use player::{Member, PlayerState};

/// 来自 ffi 事件泵的 owned 事件（core 不接触任何原始指针）。
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    Position(Option<f64>),
    Duration(Option<f64>),
    Paused(Option<bool>),
    Idle(bool),
    /// mpv `seeking` 属性变化。`Seeking(true)` 是夺权事件（开始拖拽）。
    Seeking(bool),
    /// mpv `file-loaded` 事件。夺权事件（启动 / 切歌）。
    FileLoaded,
    /// mpv `fullscreen` 属性变化。进入全屏是夺权事件，退出不是。
    Fullscreen(bool),
    /// mpv `focused` 属性变化。**非夺权**，仅用于兜底排序。
    Focused(bool),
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
/// leader 侧等待 follower 发送 Hello 的上限；超时即丢弃该待握手连接。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// 上报节流：两次发送之间的最小间隔。
const MIN_EMIT_INTERVAL: Duration = Duration::from_millis(500);
/// 纯进度变化的上报门槛：差值 ≥1% 才值得发（其余字段变化不受此限）。
const PROGRESS_DELTA_THRESHOLD: f64 = 0.01;

enum Role {
    Detached,
    Follower(FramedConn),
    Leader(LeaderState),
}

struct LeaderState {
    listener: UnixListener,
    conns: HashMap<u32, FramedConn>,
    pending: Vec<FramedConn>,
    members: Vec<Member>,
    /// pid → (start_ms, desktop)：成员被 prune 后重建所需的身份信息。
    meta: HashMap<u32, (u64, String)>,
    /// 事件驱动持有者 + SEEK 间隙兜底（随任期创建，易主自动重置）。
    aggregator: Aggregator,
    last_beat: Instant,
    last_lease: Instant,
}

/// 上报节流门（唯一去重/限速层）。
struct EmitGate {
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
                    return false;
                }
                // primary 实例切换是语义跳变：立即下发，不受节流约束。
                if prev.primary_pid != u.primary_pid {
                    return true;
                }
                if Instant::now().duration_since(*ts) < MIN_EMIT_INTERVAL {
                    return false;
                }
                !(prev.progress_visible == u.progress_visible
                    && (prev.progress - u.progress).abs() < PROGRESS_DELTA_THRESHOLD)
            }
        }
    }

    fn confirm(&mut self, desktop: &str, u: LauncherUpdate) {
        self.last_sent.insert(desktop.to_string(), (u, Instant::now()));
    }

    /// 已成功上报过的 desktop 集合。
    fn known_desktops(&self) -> impl Iterator<Item = &str> {
        self.last_sent.keys().map(|s| s.as_str())
    }

    /// 上轮已上报、但本轮成员表里已经没有任何成员的 desktop。
    /// 这些 desktop 必须补发一次“隐藏进度”，否则 launcher 上的徽标会残留。
    fn departed(&self, groups: &[(String, Vec<&Member>)]) -> Vec<String> {
        self.last_sent
            .keys()
            .filter(|d| !groups.iter().any(|(g, _)| g == *d))
            .cloned()
            .collect()
    }
}

pub fn run_core(rx: Receiver<PlayerEvent>, init: FfiInit) {
    let (done, _) = std::sync::mpsc::channel();
    run_core_with_done(rx, init, done);
}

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
    // follower 侧累积的未发送夺权意图；发送成功后清空。
    // 角色转换时按分支处理（Leader 直接消费，Detached 丢弃）。
    let mut pending_intent = false;

    loop {
        // 1) 消费本地播放事件
        let mut changed = false;
        let mut had_intent = false;
        let mut shutdown = false;
        loop {
            match rx.try_recv() {
                Ok(PlayerEvent::Shutdown) => {
                    dlog("received MPV_EVENT_SHUTDOWN → leaving");
                    shutdown = true;
                    break;
                }
                Ok(ev) => {
                    let (c, i) = apply_event(
                        &mut state,
                        &mut me.playing_since_ms,
                        &mut me.last_action_ms,
                        ev,
                    );
                    changed |= c;
                    had_intent |= i;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    dlog("event channel disconnected (pump exited) → leaving");
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            let mut me2 = me.clone();
            me2.state = state.clone();
            leave(&mut role, &base, &registry, &me2, &mut notifier, &mut emit_gate);
            return;
        }
        me.last_seen_ms = now_ms();

        // 2) 状态机推进
        let mut step_down = false;
        let mut taken = std::mem::replace(&mut role, Role::Detached);
        match &mut taken {
            Role::Detached => {
                // 未入会期间产生的夺权意图不丢弃：带入下一个角色
                // （follower 通过 State.intent 上报，leader 直接应用）。
                pending_intent |= had_intent;
                match election::elect(&base, &identity, &me.desktop) {
                    ElectOutcome::Followed(mut fc) => {
                        // elect() 内部已用 Hello 验证过 leader 心跳；这里再发一次
                        // Hello + 完整状态，确保 leader 以最新身份重建成员表。
                        let _ = fc.send(&Wire::Hello {
                            pid: me.pid,
                            start_ms: me.start_ms,
                            desktop: me.desktop.clone(),
                        });
                        let r = fc.send(&Wire::State {
                            state: state.clone(),
                            playing_since_ms: me.playing_since_ms,
                            last_action_ms: me.last_action_ms,
                            intent: pending_intent,
                        });
                        if r.is_ok() {
                            pending_intent = false;
                        }
                        dlog("joined existing leader as follower");
                        last_leader_seen = Instant::now();
                        taken = Role::Follower(fc);
                    }
                    ElectOutcome::Elected(listener) => {
                        dlog("became LEADER");
                        let mut me2 = me.clone();
                        me2.state = state.clone();
                        me2.last_seen_ms = now_ms();
                        let members = bootstrap_members(&registry, &me2);
                        let meta: HashMap<u32, (u64, String)> = members
                            .iter()
                            .map(|m| (m.pid, (m.start_ms, m.desktop.clone())))
                            .collect();
                        let mut ls = LeaderState {
                            listener,
                            conns: HashMap::new(),
                            pending: Vec::new(),
                            members,
                            meta,
                            aggregator: Aggregator::new(),
                            last_beat: Instant::now(),
                            last_lease: Instant::now(),
                        };
                        // 已持有唯一 hub.sock → 强制接管租约（旧 leader 若还活着会在续租时退位）
                        claim_lease(&registry, &identity);
                        ls.upsert_self(&me2);
                        if pending_intent {
                            ls.aggregator.on_intent(&me.desktop, me.pid);
                            pending_intent = false;
                        }
                        taken = Role::Leader(ls);
                    }
                    ElectOutcome::Failed => {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
            Role::Follower(fc) => {
                pending_intent |= had_intent;
                if changed || pending_intent {
                    let r = fc.send(&Wire::State {
                        state: state.clone(),
                        playing_since_ms: me.playing_since_ms,
                        last_action_ms: me.last_action_ms,
                        intent: pending_intent,
                    });
                    if r.is_ok() {
                        pending_intent = false;
                    }
                }
                match fc.poll() {
                    Ok(Some(Wire::Members { .. })) => {
                        last_leader_seen = Instant::now();
                        // 心跳 ack 携带完整本地状态 + 未发送意图
                        let r = fc.send(&Wire::State {
                            state: state.clone(),
                            playing_since_ms: me.playing_since_ms,
                            last_action_ms: me.last_action_ms,
                            intent: pending_intent,
                        });
                        if r.is_ok() {
                            pending_intent = false;
                        }
                    }
                    Ok(Some(Wire::Pong { .. })) => {
                        last_leader_seen = Instant::now();
                    }
                    Ok(Some(Wire::Ping { ts_ms })) => {
                        last_leader_seen = Instant::now();
                        let _ = fc.send(&Wire::Pong { ts_ms });
                    }
                    Ok(Some(Wire::Handoff { members })) => {
                        dlog("received HANDOFF → taking over as LEADER");
                        let _ = fc.send(&Wire::HandoffAck);
                        match election::bind_hub(&base) {
                            election::BindResult::Bound(listener) => {
                                let mut members = members;
                                for m in members.iter_mut() {
                                    m.last_seen_ms = now_ms();
                                }
                                let mut me2 = me.clone();
                                me2.state = state.clone();
                                me2.last_seen_ms = now_ms();
                                let meta: HashMap<u32, (u64, String)> = members
                                    .iter()
                                    .map(|m| (m.pid, (m.start_ms, m.desktop.clone())))
                                    .collect();
                                let mut ls = LeaderState {
                                    listener,
                                    conns: HashMap::new(),
                                    pending: Vec::new(),
                                    members,
                                    meta,
                                    aggregator: Aggregator::new(),
                                    last_beat: Instant::now(),
                                    last_lease: Instant::now(),
                                };
                                // 绑定成功即持有唯一 hub.sock → 强制接管租约
                                claim_lease(&registry, &identity);
                                ls.upsert_self(&me2);
                                if pending_intent {
                                    ls.aggregator.on_intent(&me.desktop, me.pid);
                                    pending_intent = false;
                                }
                                taken = Role::Leader(ls);
                            }
                            election::BindResult::AlreadyServed(stream) => {
                                let mut nfc = FramedConn::new(stream);
                                let _ = nfc.send(&Wire::Hello {
                                    pid: me.pid,
                                    start_ms: me.start_ms,
                                    desktop: me.desktop.clone(),
                                });
                                let r = nfc.send(&Wire::State {
                                    state: state.clone(),
                                    playing_since_ms: me.playing_since_ms,
                                    last_action_ms: me.last_action_ms,
                                    intent: pending_intent,
                                });
                                if r.is_ok() {
                                    pending_intent = false;
                                }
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
                if let Role::Follower(_) = taken {
                    if last_leader_seen.elapsed() > Duration::from_millis(election::STALE_MEMBER_MS) {
                        dlog("leader heartbeat timeout → re-election");
                        taken = Role::Detached;
                    }
                }
            }
            Role::Leader(ls) => {
                // 本地夺权事件（或 follower 遗留下来的未发送意图）→ 锁定 primary
                if had_intent || pending_intent {
                    ls.aggregator.on_intent(&me.desktop, me.pid);
                    pending_intent = false;
                }
                if changed {
                    let mut me2 = me.clone();
                    me2.state = state.clone();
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
                    if renew_lease(&registry, &identity) {
                        ls.last_lease = Instant::now();
                    } else {
                        // 租约已被新 leader 接管（本实例的 hub.sock 已被 unlink）：
                        // 立即退位，释放 listener；旧 follower 会因 EOF 重新选举。
                        dlog("lease taken over → stepping down as leader");
                        step_down = true;
                    }
                }
            }
        }
        role = if step_down { Role::Detached } else { taken };

        // 3) 仅 LEADER 聚合并上报
        if let Role::Leader(ls) = &mut role {
            let LeaderState { aggregator, members, .. } = ls;
            let groups = group_by_desktop(members.as_slice());
            let desktops: Vec<String> = groups.iter().map(|(d, _)| d.clone()).collect();
            aggregator.retain_desktops(&desktops);
            for (desktop, group) in &groups {
                let u = aggregator.apply(desktop, group);
                if emit_gate.propose(desktop, &u) {
                    if notifier.emit(desktop, u.clone()) {
                        emit_gate.confirm(desktop, u.clone());
                        dlog(format!(
                            "emit {} progress={:.3} visible={} primary={}",
                            desktop, u.progress, u.progress_visible, u.primary_pid
                        ));
                    }
                }
            }
            // 某 desktop 的最后一个成员已退出：补发隐藏信号，清掉 launcher 上的残留进度
            for desktop in emit_gate.departed(&groups) {
                let u = LauncherUpdate::hidden();
                if emit_gate.propose(&desktop, &u) && notifier.emit(&desktop, u.clone()) {
                    emit_gate.confirm(&desktop, u);
                    dlog(format!("emit {} progress hidden (no members left)", desktop));
                }
            }
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------------
// 本地状态
// ---------------------------------------------------------------------------

/// 将播放事件合并进本地状态。
/// 返回 `(changed, intent)`：
/// - `changed`：状态是否变化（用于触发上报 / 广播）；
/// - `intent`：是否为夺权事件（`FileLoaded` / `Paused(false)` /
///   `Seeking(true)` / `Fullscreen(true)`）。
fn apply_event(
    state: &mut PlayerState,
    playing_since: &mut Option<u64>,
    last_action: &mut u64,
    ev: PlayerEvent,
) -> (bool, bool) {
    match ev {
        PlayerEvent::Position(p) => match p {
            Some(v) => {
                if state.pos != Some(v) {
                    state.pos = Some(v);
                    (true, false)
                } else {
                    (false, false)
                }
            }
            // SEEK 期间 time-pos 短暂不可用：保留上次有效值。
            None => (false, false),
        },
        PlayerEvent::Duration(d) => match d {
            Some(v) => {
                let changed = state.duration != Some(v);
                state.duration = Some(v);
                if changed {
                    *last_action = now_ms();
                }
                // Duration 变化**不是**夺权事件：切歌意图由 FileLoaded 表达。
                (changed, false)
            }
            None => (false, false),
        },
        PlayerEvent::Paused(None) => (false, false),
        PlayerEvent::Paused(p) => {
            let changed = state.paused != p;
            state.paused = p;
            let mut intent = false;
            match p {
                Some(false) => {
                    if playing_since.is_none() {
                        *playing_since = Some(now_ms());
                        *last_action = now_ms();
                        // resume 是夺权事件（用户明确要继续看/听）
                        intent = true;
                    }
                }
                Some(true) => {
                    *playing_since = None;
                    if changed {
                        *last_action = now_ms();
                    }
                    // 暂停是**非夺权**事件（用户可能正在退场）
                }
                None => {}
            }
            (changed, intent)
        }
        PlayerEvent::Seeking(s) => {
            let was = state.seeking.unwrap_or(false);
            state.seeking = Some(s);
            let changed = was != s;
            if changed {
                *last_action = now_ms();
            }
            // 开始拖拽是夺权事件；松手不是
            (changed, changed && s)
        }
        PlayerEvent::FileLoaded => {
            *last_action = now_ms();
            // 启动 / 切歌总是夺权事件
            (true, true)
        }
        PlayerEvent::Fullscreen(f) => {
            let changed = state.fullscreen != f;
            state.fullscreen = f;
            if changed {
                *last_action = now_ms();
            }
            // 进入全屏夺权；退出全屏不夺权
            (changed, changed && f)
        }
        PlayerEvent::Focused(f) => {
            let changed = state.focused != f;
            state.focused = f;
            // 焦点变化不是夺权事件（仅用于兜底排序）
            (changed, false)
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
            (changed, false)
        }
        PlayerEvent::Shutdown => (false, false),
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
        // 本轮收到的夺权意图，循环结束后统一应用到 aggregator
        // （避免在 `self.conns.iter_mut()` 借用期间再借用 `self.aggregator`）。
        let mut intents: Vec<(String, u32)> = Vec::new();

        // 待握手连接：等 Hello
        let mut keep = Vec::new();
        let mut pending = std::mem::take(&mut self.pending);
        for mut pc in pending.drain(..) {
            match pc.poll() {
                Ok(Some(Wire::Hello { pid, start_ms, desktop })) => {
                    self.meta.insert(pid, (start_ms, desktop.clone()));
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
                            last_action_ms: now_ms(),
                        });
                    }
                    self.conns.insert(pid, pc);
                    changed = true;
                }
                Ok(Some(_)) => keep.push(pc),
                // 握手前长时间无数据（connect 后从不发 Hello）→ 丢弃，避免无限累积
                Ok(None) => {
                    if pc.age() < HANDSHAKE_TIMEOUT {
                        keep.push(pc);
                    } else {
                        dlog("dropping pending connection without Hello");
                    }
                }
                Err(_) => { /* 握手前断开，直接丢弃 */ }
            }
        }
        self.pending = keep;

        // 已入会连接
        let mut dead: Vec<u32> = Vec::new();
        for (pid, fc) in self.conns.iter_mut() {
            loop {
                match fc.poll() {
                    Ok(Some(Wire::State { state, playing_since_ms, last_action_ms, intent })) => {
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
                            if intent {
                                intents.push((m.desktop.clone(), *pid));
                            }
                        } else if let Some((start_ms, desktop)) = self.meta.get(pid).cloned() {
                            // 曾被 prune：心跳到达即重建
                            dlog(format!("re-admit pruned member pid={pid}"));
                            if intent {
                                intents.push((desktop.clone(), *pid));
                            }
                            self.members.push(Member {
                                pid: *pid,
                                start_ms,
                                desktop,
                                state,
                                playing_since_ms,
                                last_seen_ms: now_ms(),
                                last_action_ms,
                            });
                            changed = true;
                        }
                    }
                    Ok(Some(Wire::Ping { ts_ms })) => {
                        let _ = fc.send(&Wire::Pong { ts_ms });
                        if let Some(m) = self.members.iter_mut().find(|m| m.pid == *pid) {
                            m.last_seen_ms = now_ms();
                        }
                    }
                    Ok(Some(Wire::Pong { .. })) => {
                        if let Some(m) = self.members.iter_mut().find(|m| m.pid == *pid) {
                            m.last_seen_ms = now_ms();
                        }
                    }
                    Ok(Some(Wire::Goodbye { .. })) => {
                        // 以连接本身的 key 为准，不信任消息里声称的 pid：
                        // 否则任一 follower 都能把别的成员踢下线。
                        if !dead.contains(pid) {
                            dead.push(*pid);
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

        // 应用本轮收集到的夺权意图
        for (desktop, pid) in intents {
            self.aggregator.on_intent(&desktop, pid);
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
            m.last_seen_ms = now_ms();
            members.push(m.clone());
        }
    }
    members
}

fn renew_lease(registry: &Registry, identity: &Identity) -> bool {
    election::renew_lease(registry, identity)
}

// ---------------------------------------------------------------------------
// 退出：禅让（leader）或退会（follower）
// ---------------------------------------------------------------------------

fn leave(
    role: &mut Role,
    base: &PathBuf,
    registry: &Registry,
    me: &Member,
    notifier: &mut Notifier,
    emit_gate: &mut EmitGate,
) {
    match role {
        Role::Leader(ls) => {
            // 0) 没有存活连接成员的 desktop：补发隐藏信号，清掉 launcher 上的残留进度
            //    （有幸存者的 desktop 交给继任者继续上报，避免闪烁）。
            let with_survivor: Vec<String> = ls
                .members
                .iter()
                .filter(|m| m.pid != me.pid && ls.conns.contains_key(&m.pid))
                .map(|m| m.desktop.clone())
                .collect();
            let known: Vec<String> = emit_gate.known_desktops().map(str::to_string).collect();
            for desktop in known {
                if with_survivor.contains(&desktop) {
                    continue;
                }
                let u = LauncherUpdate::hidden();
                if emit_gate.propose(&desktop, &u) && notifier.emit(&desktop, u.clone()) {
                    emit_gate.confirm(&desktop, u);
                    dlog(format!("emit {} progress hidden (leader leaving)", desktop));
                }
            }

            let survivors: Vec<Member> = ls
                .members
                .iter()
                .filter(|m| m.pid != me.pid)
                .cloned()
                .collect();

            write_handoff(registry, survivors.clone());
            // 只有租约仍归自己（或已无租约）才能删 hub.sock；
            // 若已被新 leader 接管，删掉的是对方的 socket 文件。
            let identity = Identity { pid: me.pid, start_ms: me.start_ms };
            if can_remove_hub(registry, &identity) {
                let _ = std::fs::remove_file(election::hub_sock(base));
            } else {
                dlog("leave: hub.sock belongs to a newer leader — leaving it untouched");
            }

            let cutoff = now_ms().saturating_sub(election::STALE_MEMBER_MS);
            // Handoff 只能通过现存连接送达：只考虑仍在线且未过期的成员。
            let mut cands: Vec<&Member> = survivors
                .iter()
                .filter(|m| m.last_seen_ms > cutoff && ls.conns.contains_key(&m.pid))
                .collect();
            cands.sort_by_key(|m| (m.start_ms, m.pid));
            if let Some(succ) = cands.first() {
                dlog(format!("handing off to pid={}", succ.pid));
                if let Some(fc) = ls.conns.get_mut(&succ.pid) {
                    let _ = fc.send(&Wire::Handoff { members: survivors.clone() });
                    // 等待继任者确认：只要求在 300ms 内收到任意一帧，不校验内容。
                    let _ = fc.stream().set_read_timeout(Some(Duration::from_millis(300)));
                    let _ = fc.poll();
                }
            } else {
                dlog("no connected member to hand off to");
            }
            ls.broadcast(&Wire::Goodbye { pid: me.pid });
            dlog("leader left cleanly");
        }
        Role::Follower(fc) => {
            let _ = fc.send(&Wire::Goodbye { pid: me.pid });
            dlog("follower left cleanly");
        }
        Role::Detached => {
            // 未入会（选举失败 / 心跳超时后尚未重连）的实例不持有任何 leader 专属状态，
            // 绝不能改写注册表：否则会抹掉真实 leader 的租约、覆盖它的禅让快照。
            dlog("detached instance left (registry untouched)");
        }
    }
    dlog("leave() done");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_start_is_intent_seek_end_is_not() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;

        let (c, i) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(true));
        assert!(c);
        assert!(i, "Seeking(true) 应是夺权事件");
        let t0 = action;

        std::thread::sleep(Duration::from_millis(5));
        let (c2, i2) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(false));
        assert!(c2);
        assert!(!i2, "Seeking(false) 不应是夺权事件");
        assert!(action > t0);
    }

    #[test]
    fn resume_is_intent_pause_is_not() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;

        let (_, i_resume) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Paused(Some(false)));
        assert!(i_resume, "resume 应是夺权事件");

        let (_, i_pause) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Paused(Some(true)));
        assert!(!i_pause, "暂停不应是夺权事件");
    }

    #[test]
    fn file_loaded_is_intent() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        let (c, i) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::FileLoaded);
        assert!(c);
        assert!(i);
        assert!(action > 0);
    }

    #[test]
    fn fullscreen_enter_is_intent_exit_is_not() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;

        let (_, i_enter) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Fullscreen(true));
        assert!(i_enter, "进入全屏应是夺权事件");

        let (_, i_exit) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Fullscreen(false));
        assert!(!i_exit, "退出全屏不应是夺权事件");
    }

    #[test]
    fn focused_is_never_intent() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;

        let (c, i) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Focused(true));
        assert!(c);
        assert!(!i, "Focused 变化不应是夺权事件");
        assert_eq!(st.focused, true);

        let (_, i2) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Focused(false));
        assert!(!i2);
        assert_eq!(st.focused, false);
    }

    #[test]
    fn duration_change_is_not_intent() {
        // 切歌意图由 FileLoaded 表达，Duration 变化不得夺权
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        let (c, i) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(Some(200.0)));
        assert!(c);
        assert!(!i);
    }

    #[test]
    fn repeated_seeking_true_does_not_re_intent() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        let (_, i1) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(true));
        assert!(i1);
        let (_, i2) = apply_event(&mut st, &mut since, &mut action, PlayerEvent::Seeking(true));
        assert!(!i2, "重复的 Seeking(true) 不应重复夺权");
    }

    #[test]
    fn duration_none_keeps_last_known_value() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(Some(100.0)));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(None));
        assert_eq!(st.duration, Some(100.0));
    }

    #[test]
    fn position_none_keeps_last_known_value() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Position(Some(42.0)));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Position(None));
        assert_eq!(st.pos, Some(42.0));
    }

    #[test]
    fn idle_still_clears_position_and_duration() {
        let mut st = PlayerState::default();
        let mut since = None;
        let mut action = 0u64;
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Position(Some(42.0)));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Duration(Some(100.0)));
        apply_event(&mut st, &mut since, &mut action, PlayerEvent::Idle(true));
        assert_eq!(st.pos, None);
        assert_eq!(st.duration, None);
    }

    #[test]
    fn emit_gate_bypasses_throttle_on_primary_switch() {
        let mut g = EmitGate::new();
        let a = LauncherUpdate { progress: 0.5, progress_visible: true, has_playing: true, primary_pid: 1 };
        assert!(g.propose("d", &a));
        g.confirm("d", a.clone());

        let b = LauncherUpdate { progress: 0.3, progress_visible: true, has_playing: true, primary_pid: 2 };
        assert!(g.propose("d", &b), "primary 切换应绕过节流");

        g.confirm("d", b.clone());
        let b2 = LauncherUpdate { progress: 0.31, progress_visible: true, has_playing: true, primary_pid: 2 };
        assert!(!g.propose("d", &b2), "同 primary 的微变应被节流");
    }

    /// 回归：某 desktop 的最后一个成员退出后，必须补发一次隐藏信号，且只发一次。
    #[test]
    fn departed_desktop_gets_exactly_one_hidden_update() {
        let mut g = EmitGate::new();
        let a = LauncherUpdate { progress: 0.5, progress_visible: true, has_playing: true, primary_pid: 1 };
        g.confirm("a", a);
        let still: Vec<(String, Vec<&Member>)> = vec![("a".into(), vec![]), ("b".into(), vec![])];
        assert!(g.departed(&still).is_empty(), "仍有成员的 desktop 不算退出");

        let gone: Vec<(String, Vec<&Member>)> = vec![("b".into(), vec![])];
        assert_eq!(g.departed(&gone), vec!["a".to_string()]);

        let h = LauncherUpdate::hidden();
        assert!(g.propose("a", &h), "成员清空后应允许补发隐藏信号");
        g.confirm("a", h.clone());
        assert!(!g.propose("a", &h), "隐藏信号不应重复发送");
    }
}