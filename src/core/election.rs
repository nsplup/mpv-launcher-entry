//! Leader 选举 / 禅让 / 再选举（UDS + flock 保护的注册表）。
//!
//! ## socket 布局
//! - `$XDG_RUNTIME_DIR/mpv-le/`，不可用时回退 `/tmp/mpv-le-<uid>/`（0700，UID 隔离）
//! - `hub.sock`      —— LEADER 持有的唯一众所周知 socket
//! - `registry.lock` —— flock 串行化的租约/候选/交接记录（防脑裂）
//!
//! ## LEADER 规则（符合直觉）
//! **谁先来谁主持；它走了就传给资历最老的幸存者。**
//! 判序键 `(start_ms, pid)` 升序。
//!
//! ## 禅让
//! leader 干净退出时：写交接快照 → unlink hub.sock → 通过继任者专属连接单播
//! Handoff → 等待继任者确认（≤300ms，收到任意一帧即可，不校验内容）→ Goodbye → 退出。
//! 进度上报零中断。
//!
//! ## 再选举
//! follower 检测到 hub 断连 / 心跳超时后进入候选流程（flock 串行）：
//! 租约有效、hub.sock 在位且可达则回归追随；租约有效但 socket 文件缺失视作
//! 孤儿租约（leader 已退出），直接登记候选并留出稳定窗让“资历更老者”先登记；
//! 稳定窗后仍是候选中最老者 → 抢绑 hub.sock 成为新 leader。
//!
//! **连接成功 ≠ leader 存活**：内核会在 leader 进程停摆时照样完成 connect
//! （backlog），所以追随前必须先发 Hello 并在 [`LEADER_SILENCE_MS`] 内收到
//! leader 的心跳帧；收不到即视为陈旧 socket，剔除后转入候选流程。
//!
//! ## 防脑裂
//! 任一时刻至多一个进程绑着 hub.sock；租约 + flock 双保险。
//! - 续租时校验租约归属，未过期的他人租约不会被覆盖；leader 发现租约易主
//!   会立即退位（释放 listener），其 follower 随即重新选举。
//! - 新 leader 绑定 hub.sock 后**强制接管**租约（[`claim_lease`]），这样被
//!   unlink 了 socket 的旧 leader 才能在下一次续租时察觉并退位。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::ipc::{FramedConn, Wire};
use super::player::Member;
use super::{dlog, now_ms};

pub const HUB_SOCK_NAME: &str = "hub.sock";
pub const REGISTRY_NAME: &str = "registry.lock";

pub const LEASE_MS: u64 = 2000; // 租约时长；leader 每 1s 续期
pub const HEARTBEAT_MS: u64 = 500;
pub const STALE_MEMBER_MS: u64 = 4000; // follower 心跳超时 / leader 剔除失活成员
const CLAIM_TTL_MS: u64 = 600;
const STABLE_WINDOW_MS: u64 = 120; // 候选稳定窗，随后追加随机抖动
/// 追随前等待 leader 首帧的上限。leader 每 HEARTBEAT_MS 广播一次 Members，
/// 超过此值仍无任何帧，说明 socket 文件在位但 leader 已停摆。
const LEADER_SILENCE_MS: u64 = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub pid: u32,
    pub start_ms: u64,
}

// ---------------------------------------------------------------------------
// 目录与路径
// ---------------------------------------------------------------------------

/// 运行时基目录。XDG_RUNTIME_DIR 不可用时回退 /tmp/mpv-le-<uid>（UID 隔离）。
pub fn base_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.trim().is_empty() {
            if let Some(p) = ensure_private_dir(Path::new(&dir.trim()).join("mpv-le")) {
                return Some(p);
            }
        }
    }
    ensure_private_dir(Path::new("/tmp").join(format!("mpv-le-{}", uid())))
}

fn ensure_private_dir(path: PathBuf) -> Option<PathBuf> {
    match fs::create_dir_all(&path) {
        Ok(()) => {}
        Err(_) => return None,
    }
    let perms = fs::Permissions::from_mode(0o700);
    if fs::set_permissions(&path, perms).is_err() {
        return None;
    }
    Some(path)
}

/// 读取 UID（解析 /proc/self/status），避免引入 libc。
fn uid() -> u32 {
    if let Ok(text) = fs::read_to_string("/proc/self/status") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_whitespace().next() {
                    if let Ok(v) = first.parse::<u32>() {
                        return v;
                    }
                }
            }
        }
    }
    0
}

pub fn hub_sock(base: &Path) -> PathBuf {
    base.join(HUB_SOCK_NAME)
}

// ---------------------------------------------------------------------------
// 注册表（flock 串行化）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryData {
    /// 当前 leader 租约；过期视为失效。
    pub lease: Option<Lease>,
    /// 选举期间的临时候选记录。
    pub claims: Vec<Claim>,
    /// 禅让时的状态快照（成员表）。
    pub handoff: Option<HandoffRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub leader_pid: u32,
    pub leader_start_ms: u64,
    pub expires_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub pid: u32,
    pub start_ms: u64,
    pub expires_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub members: Vec<Member>,
    pub ms: u64,
}

pub struct Registry {
    path: PathBuf,
}

impl Registry {
    pub fn new(base: &Path) -> Self {
        Registry { path: base.join(REGISTRY_NAME) }
    }

    /// 加锁（阻塞有界重试）。同一进程内可重入调用方需自行避免。
    fn lock(&self) -> Option<RegistryGuard> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.path)
            .ok()?;
        for _ in 0..25 {
            match file.try_lock_exclusive() {
                Ok(()) => return Some(RegistryGuard { file }),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn load(&self) -> RegistryData {
        match self.lock() {
            Some(g) => g.load(),
            None => RegistryData::default(),
        }
    }

    /// 原子修改注册表。
    pub fn mutate(&self, f: impl FnOnce(&mut RegistryData)) {
        if let Some(g) = self.lock() {
            let mut data = g.load();
            f(&mut data);
            g.store(&data);
        }
    }
}

pub struct RegistryGuard {
    file: File,
}

impl RegistryGuard {
    pub fn load(&self) -> RegistryData {
        let mut file = &self.file;
        let mut buf = String::new();
        if file.seek(SeekFrom::Start(0)).is_err() {
            return RegistryData::default();
        }
        if file.read_to_string(&mut buf).is_err() {
            return RegistryData::default();
        }
        serde_json::from_str(&buf).unwrap_or_default()
    }

    pub fn store(&self, data: &RegistryData) {
        let mut file = &self.file;
        if file.seek(SeekFrom::Start(0)).is_err() {
            return;
        }
        match serde_json::to_vec(data) {
            Ok(bytes) => {
                if file.write_all(&bytes).is_ok() {
                    let _ = file.flush();
                    let _ = file.set_len(bytes.len() as u64);
                }
            }
            Err(_) => {}
        }
    }
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

// ---------------------------------------------------------------------------
// hub socket 操作
// ---------------------------------------------------------------------------

pub fn connect_hub(base: &Path, _timeout: Duration) -> Option<UnixStream> {
    let path = hub_sock(base);
    // 本机 unix domain socket，connect 即时返回，无需超时机制。
    UnixStream::connect(path).ok()
}

/// 连接 hub 并验证 leader 确实在工作；成功时返回已入会（已发 Hello）的连接。
///
/// 内核 backlog 会让 connect 在 leader 停摆（被挂起、线程卡死）时照样成功，
/// 所以 connect 成功不能作为“leader 健在”的依据。这里先发 Hello 入会，
/// 再等待 leader 的第一条心跳帧（leader 每 `HEARTBEAT_MS` 广播一次 Members）；
/// 超过 [`LEADER_SILENCE_MS`] 仍无帧则判定为陈旧连接并放弃。
/// 返回 `FramedConn` 而非裸流，是为了保留接收缓冲里可能已经到达的后续帧。
pub fn connect_verified(base: &Path, me: &Identity, desktop: &str) -> Option<FramedConn> {
    let stream = connect_hub(base, Duration::from_millis(250))?;
    let mut fc = FramedConn::new(stream);
    if fc
        .send(&Wire::Hello { pid: me.pid, start_ms: me.start_ms, desktop: desktop.to_string() })
        .is_err()
    {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(LEADER_SILENCE_MS);
    loop {
        let got_frame = match fc.poll() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => return None,
        };
        if got_frame {
            return Some(fc);
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// 在注册表锁保护下剔除陈旧的 hub.sock。
///
/// 调用方必须已经确认 socket 可连接但 leader 无响应（见 [`connect_verified`]）。
/// 持锁是为了不与正在禅让 / 绑定的新 leader 交错删文件。
fn remove_stale_hub(base: &Path) {
    let registry = Registry::new(base);
    let _guard = registry.lock();
    match fs::remove_file(hub_sock(base)) {
        Ok(()) => dlog("election: removed unresponsive hub.sock"),
        Err(_) => {}
    }
}

pub enum BindResult {
    /// 成功绑定（成为 leader 的前提）。
    Bound(UnixListener),
    /// 已有 leader 在位（返回与之的连接）。
    AlreadyServed(UnixStream),
    Failed(std::io::Error),
}

/// 抢绑 hub.sock。绑定前先做 connect 探测，剔除陈旧 socket。
pub fn bind_hub(base: &Path) -> BindResult {
    let path = hub_sock(base);
    if path.exists() {
        if let Some(s) = connect_hub(base, Duration::from_millis(250)) {
            return BindResult::AlreadyServed(s);
        }
        // 陈旧 socket（旧 leader 崩溃残留），清掉。
        let _ = fs::remove_file(&path);
    }
    match UnixListener::bind(&path) {
        Ok(listener) => {
            let _ = listener.set_nonblocking(true);
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            BindResult::Bound(listener)
        }
        Err(e) => {
            // 绑定竞态：可能有人刚好抢先，再探测一次。
            if let Some(s) = connect_hub(base, Duration::from_millis(250)) {
                BindResult::AlreadyServed(s)
            } else {
                BindResult::Failed(e)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 选举
// ---------------------------------------------------------------------------

pub enum ElectOutcome {
    Elected(UnixListener),
    /// 已验证 leader 有心跳、且已发送 Hello 的连接。
    Followed(FramedConn),
    Failed,
}

/// 按资历（start_ms, pid）比较候选优先级。
fn earlier(a: (u64, u32), b: (u64, u32)) -> bool {
    a < b
}

/// 完整选举流程（含回归追随）。可安全地反复调用。
///
/// `desktop` 仅用于追随时的 Hello 入会（leader 需要先收到 Hello 才会把连接
/// 纳入心跳广播，否则无法验证 leader 是否存活）。
pub fn elect(base: &Path, me: &Identity, desktop: &str) -> ElectOutcome {
    let mut jitter_seed = (me.pid as u64) ^ now_ms();
    for _attempt in 0..10 {
        // 0) hub 已在位 → 验证 leader 有心跳后直接追随。
        //    connect 成功不代表 leader 存活：停摆的 leader 仍由内核完成握手。
        if hub_sock(base).exists() {
            match connect_verified(base, me, desktop) {
                Some(s) => return ElectOutcome::Followed(s),
                None => remove_stale_hub(base),
            }
        }

        // 1) 抢注册表锁（串行化候选流程）
        let Some(guard) = Registry::new(base).lock() else {
            std::thread::sleep(Duration::from_millis(30));
            continue;
        };
        let mut data = guard.load();

        // 2) 租约仍有效 → 说明 leader 或许健在，多试几次连接。
        //    例外：hub.sock 文件根本不存在 —— 在位的 leader 必然持有该文件，
        //    文件缺失说明租约对应 leader 已退出/其 socket 已丢失（孤儿租约），
        //    视作失效，直接进入候选流程，避免"租约有效但不可达"的空转卡死。
        if let Some(lease) = &data.lease {
            if lease.expires_ms > now_ms() {
                if !base.join(HUB_SOCK_NAME).exists() {
                    dlog("election: lease present but hub.sock missing → treating lease as stale");
                } else {
                    drop(guard);
                    if let Some(s) = connect_verified(base, me, desktop) {
                        return ElectOutcome::Followed(s);
                    }
                    continue; // 租约名义有效但不可达 → 下一轮视作失效
                }
            }
        }

        // 3) 清理过期候选；若已有更资深的候选在场，让它先赢
        let now = now_ms();
        data.claims.retain(|c| c.expires_ms > now);
        let mine = (me.start_ms, me.pid);
        if data.claims.iter().any(|c| earlier((c.start_ms, c.pid), mine)) {
            drop(guard);
            dlog(format!("election: standing down for senior candidate"));
            if let Some(s) = connect_verified(base, me, desktop) {
                return ElectOutcome::Followed(s);
            }
            continue;
        }

        // 4) 登记候选并保持锁，留出稳定窗供“更老者”插队
        data.claims.retain(|c| !(c.pid == me.pid && c.start_ms == me.start_ms));
        data.claims.push(Claim { pid: me.pid, start_ms: me.start_ms, expires_ms: now + CLAIM_TTL_MS });
        guard.store(&data);
        jitter_seed = jitter_seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let jitter = (jitter_seed >> 33) % 80;
        std::thread::sleep(Duration::from_millis(STABLE_WINDOW_MS + jitter));

        let data2 = guard.load(); // 仍持锁，读到的候选集合可信
        let now2 = now_ms();
        if data2
            .claims
            .iter()
            .any(|c| c.expires_ms > now2 && earlier((c.start_ms, c.pid), mine))
        {
            // 有更资深者插队：撤回候选，等待它就位
            let mut d = data2;
            d.claims.retain(|c| !(c.pid == me.pid && c.start_ms == me.start_ms));
            guard.store(&d);
            drop(guard);
            if let Some(s) = connect_verified(base, me, desktop) {
                return ElectOutcome::Followed(s);
            }
            continue;
        }

        // 5) 我赢了：清空候选，释放锁，抢绑 hub
        let mut d = data2;
        d.claims.clear();
        guard.store(&d);
        drop(guard);
        dlog(format!("election: won (pid={} start={})", me.pid, me.start_ms));
        return match bind_hub(base) {
            BindResult::Bound(l) => ElectOutcome::Elected(l),
            BindResult::AlreadyServed(s) => ElectOutcome::Followed(FramedConn::new(s)),
            BindResult::Failed(e) => {
                dlog(format!("election: bind_hub failed after winning claims: {e}"));
                ElectOutcome::Failed
            }
        };
    }
    ElectOutcome::Failed
}

// ---------------------------------------------------------------------------
// 禅让 / 快照
// ---------------------------------------------------------------------------

/// leader 干净退出前调用：写入交接快照（成员表）并清空租约/候选。
pub fn write_handoff(registry: &Registry, members: Vec<Member>) {
    registry.mutate(|d| {
        d.handoff = Some(HandoffRecord { members, ms: now_ms() });
        d.lease = None;
        d.claims.clear();
    });
}

/// 读取（并消费）未过期的交接快照。新 leader 接任时恢复聚合状态用。
pub fn take_handoff(registry: &Registry, max_age_ms: u64) -> Option<Vec<Member>> {
    let data = registry.load();
    let rec = data.handoff?;
    if now_ms().saturating_sub(rec.ms) > max_age_ms {
        return None;
    }
    registry.mutate(|d| d.handoff = None);
    Some(rec.members)
}

/// leader 任期内的租约续期。返回租约是否仍归自己。
///
/// 只在租约空闲（无租约或已过期）或归属自己时才写入；租约已易主且未过期时
/// 不覆盖并返回 `false`——调用方（core 主循环）必须据此立即退位，否则会形成
/// 旧 leader（socket 已被 unlink）与新 leader 并行上报的双 leader 局面。
pub fn renew_lease(registry: &Registry, me: &Identity) -> bool {
    let mut ok = true;
    registry.mutate(|d| {
        let now = now_ms();
        let takeover_ok = match &d.lease {
            None => true,
            Some(l) => {
                (l.leader_pid == me.pid && l.leader_start_ms == me.start_ms)
                    || l.expires_ms <= now
            }
        };
        if !takeover_ok {
            dlog(format!(
                "renew_lease: lease held by pid={} start={} (unexpired) — stepping down",
                d.lease.as_ref().unwrap().leader_pid,
                d.lease.as_ref().unwrap().leader_start_ms,
            ));
            ok = false;
            return;
        }
        d.lease = Some(Lease {
            leader_pid: me.pid,
            leader_start_ms: me.start_ms,
            expires_ms: now_ms() + LEASE_MS,
        });
    });
    // 注册表锁拿不到时 mutate 静默失败；此时租约状态未知，按“仍是自己的”处理，
    // 下一轮续租再判定。
    ok
}

/// 新 leader 绑定 hub.sock 成功后调用：无条件写入自己的租约。
///
/// 只有持有唯一 hub.sock 的进程才会走到这里，因此允许接管旧 leader 的租约
/// （典型场景：`/tmp` 清理器删掉了旧 leader 的 socket 文件，新实例据“孤儿租约”
/// 完成选举）。旧 leader 会在下一次 [`renew_lease`] 时发现租约易主并退位。
pub fn claim_lease(registry: &Registry, me: &Identity) {
    registry.mutate(|d| {
        d.lease = Some(Lease {
            leader_pid: me.pid,
            leader_start_ms: me.start_ms,
            expires_ms: now_ms() + LEASE_MS,
        });
        d.claims.clear();
    });
}

/// 退出时是否可以 unlink hub.sock：只有租约归属自己（或当前无租约）才行。
/// 已被新 leader 接管的旧 leader 不得删掉新 leader 的 socket 文件。
pub fn can_remove_hub(registry: &Registry, me: &Identity) -> bool {
    match registry.load().lease {
        None => true,
        Some(l) => l.leader_pid == me.pid && l.leader_start_ms == me.start_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_orders_by_start_then_pid() {
        assert!(earlier((100, 5), (200, 1)));
        assert!(earlier((100, 1), (100, 2)));
        assert!(!earlier((100, 2), (100, 2)));
        assert!(!earlier((200, 1), (100, 5)));
    }

    #[test]
    fn uid_parses() {
        // LDAP / 企业域账号的 UID 经常 ≥ 100000，root 为 0；不能假设具体数值，
        // 只要求解析结果不是 u32::MAX（解析失败路径不会产生它，此处仅作烟测）。
        assert_ne!(uid(), u32::MAX);
    }

    /// 回归：他人未过期的租约不得被续租覆盖（防"复活"旧 leader 劫持租约），
    /// 且续租失败必须返回 false 以便调用方退位。
    #[test]
    fn renew_lease_does_not_hijack_foreign_lease() {
        let dir = std::env::temp_dir().join(format!("le-election-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg = Registry::new(&dir);
        let me = Identity { pid: 1000, start_ms: 5000 };
        let other = Identity { pid: 2000, start_ms: 4000 };

        // 他人未过期租约 → 续租必须失败且不改写
        reg.mutate(|d| {
            d.lease = Some(Lease { leader_pid: 2000, leader_start_ms: 4000, expires_ms: now_ms() + 10_000 })
        });
        assert!(!renew_lease(&reg, &me), "他人未过期租约必须导致续租失败");
        let l = reg.load().lease.unwrap();
        assert_eq!(l.leader_pid, 2000);

        // 他人已过期租约 → 可接管
        reg.mutate(|d| {
            d.lease = Some(Lease { leader_pid: 2000, leader_start_ms: 4000, expires_ms: now_ms().saturating_sub(1) })
        });
        assert!(renew_lease(&reg, &me));
        let l = reg.load().lease.unwrap();
        assert_eq!(l.leader_pid, 1000);
        assert_eq!(l.leader_start_ms, 5000);

        // 自己的租约 → 正常续期
        assert!(renew_lease(&reg, &me));
        assert_eq!(reg.load().lease.unwrap().leader_pid, 1000);

        // 新 leader 绑定 socket 后强制接管租约；旧 leader 随后续租必须失败并退位
        claim_lease(&reg, &other);
        assert_eq!(reg.load().lease.unwrap().leader_pid, 2000);
        assert!(!renew_lease(&reg, &me), "租约易主后旧 leader 续租必须失败");
        assert_eq!(reg.load().lease.unwrap().leader_pid, 2000, "旧 leader 不得覆盖新租约");

        // 退出时的 unlink 权限：只有租约归属自己（或无租约）才允许
        assert!(!can_remove_hub(&reg, &me));
        assert!(can_remove_hub(&reg, &other));
        reg.mutate(|d| d.lease = None);
        assert!(can_remove_hub(&reg, &me));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：socket 可连接但 leader 从不发送心跳（进程停摆）时，
    /// 不得把该连接当作可用 leader。
    #[test]
    fn connect_verified_rejects_silent_listener() {
        let dir = std::env::temp_dir().join(format!("le-silent-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = Identity { pid: 1, start_ms: 1 };
        assert!(connect_verified(&dir, &me, "d").is_none(), "无 socket 时应失败");

        // 有 listener、内核会完成 connect，但永远不 accept / 不发帧
        let silent = UnixListener::bind(hub_sock(&dir)).unwrap();
        let t0 = Instant::now();
        assert!(connect_verified(&dir, &me, "d").is_none(), "停摆的 leader 不得被追随");
        assert!(t0.elapsed() >= Duration::from_millis(LEADER_SILENCE_MS));
        drop(silent);
        let _ = fs::remove_file(hub_sock(&dir));

        // 有心跳的 leader：accept 后回一帧 Members → 验证通过
        let l2 = UnixListener::bind(hub_sock(&dir)).unwrap();
        let _ = std::thread::spawn(move || {
            let (s, _) = l2.accept().unwrap();
            let mut fc = FramedConn::new(s);
            let _ = fc.poll(); // Hello
            let _ = fc.send(&Wire::Members { members: vec![] });
            let _ = fc.poll();
        });
        assert!(connect_verified(&dir, &me, "d").is_some(), "有心跳的 leader 应被追随");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
