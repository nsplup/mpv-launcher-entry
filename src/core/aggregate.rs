//! 多实例状态聚合 → LauncherEntry 属性。
//!
//! ## 仲裁模型：事件驱动的粘性持有者
//!
//! primary 的切换**只由夺权事件触发**（见 `Aggregator::on_intent`）：
//! - `FileLoaded`（启动 / 切歌）
//! - `Paused(false)`（resume）
//! - `Seeking(true)`（开始拖拽）
//! - `Fullscreen(true)`（进入全屏）
//!
//! 非夺权事件（`Paused(true)`、`Seeking(false)`、`Position`/`Duration` 变化、
//! `Fullscreen(false)`、`Focused(*)`）只更新成员状态，**绝不改变当前 primary**。
//! 没有新夺权事件时，primary 是粘性的——这消除了"拖拽按住不动、超时后被
//! 其他播放实例抢走 primary"的遗漏。
//!
//! 让位仅在持有者消失时发生（退出 / EOF / idle），此时用兜底排序选继任者：
//! `(playing, focused, last_action_ms, pid)` 降序，idle 实例不参与。
//!
//! ## SEEK 间隙兜底
//!
//! ratio 短暂不可用（新 follower 首个 State 前、异常窗口）时，由
//! [`Aggregator`] 用**该 primary 自己**上次有效值顶住（按
//! `(desktop, primary_pid)` 分桶，≤3s）。正常 SEEK 不会走到这里——本地
//! 保留 pos/duration，且事件驱动模型下 primary 不会因 ratio 失效而切换。
//!
//! 注意：Unity LauncherEntry 协议中只上报 `progress` / `progress-visible`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::player::Member;

/// 上报所需属性 + 内部 primary 标记。
#[derive(Debug, Clone, PartialEq)]
pub struct LauncherUpdate {
    pub progress: f64,
    pub progress_visible: bool,
    /// 内部标记：组内是否有播放中实例。**不下发**，也不参与 EmitGate 的
    /// 发送判定（DBus 协议只带 `progress` / `progress-visible`，仅有 has_playing
    /// 翻转时不需要上报）。
    pub has_playing: bool,
    /// 内部标记：本轮选出的 primary 成员 pid；primary 切换时 EmitGate 绕过节流。
    pub primary_pid: u32,
}

impl LauncherUpdate {
    /// “隐藏进度”上报：某 desktop 的最后一个成员退出时使用，
    /// 否则 launcher 上的进度徽标会一直停留在旧值。
    pub fn hidden() -> Self {
        LauncherUpdate {
            progress: 0.0,
            progress_visible: false,
            has_playing: false,
            primary_pid: 0,
        }
    }
}

/// 计算某成员的播放进度比例（0.0–1.0）。
fn ratio(m: &Member) -> Option<f64> {
    let d = m.state.duration?;
    let p = m.state.pos?;
    if d > 0.0 {
        Some((p / d).clamp(0.0, 1.0))
    } else {
        None
    }
}

/// 兜底排序：仅在无持有者 / 持有者消失时调用。
///
/// 排序键（降序）：`(playing, focused, last_action_ms, pid)`。
/// idle 实例不参与；全员 idle 时返回 `primary_pid = 0`。
fn select_successor(group: &[&Member]) -> LauncherUpdate {
    let candidates: Vec<&Member> = group
        .iter()
        .filter(|m| m.state.idle != Some(true))
        .copied()
        .collect();

    if candidates.is_empty() {
        return LauncherUpdate::hidden();
    }

    let has_playing = group.iter().any(|m| m.state.playing());
    let primary = candidates
        .iter()
        .copied()
        .max_by_key(|m| {
            (
                m.state.playing(),
                m.state.focused,
                m.last_action_ms,
                m.pid,
            )
        })
        .unwrap();

    let prog = ratio(primary);
    LauncherUpdate {
        progress: prog.unwrap_or(0.0),
        progress_visible: prog.is_some(),
        has_playing,
        primary_pid: primary.pid,
    }
}

/// 纯函数聚合（无持有者状态）。供测试/参考；core 使用 [`Aggregator::apply`]。
pub fn aggregate(group: &[&Member]) -> LauncherUpdate {
    select_successor(group)
}

/// 按 desktop 分组（保持确定性顺序）。
/// 键借用自 `members`，避免在 20ms 主循环上重复分配 desktop 字符串。
pub fn group_by_desktop(members: &[Member]) -> Vec<(&str, Vec<&Member>)> {
    let mut desktops: Vec<&str> = members.iter().map(|m| m.desktop.as_str()).collect();
    desktops.sort();
    desktops.dedup();
    desktops
        .into_iter()
        .map(|d| {
            let group: Vec<&Member> = members
                .iter()
                .filter(|m| m.desktop == d)
                .collect();
            (d, group)
        })
        .collect()
}

/// 无粘性版本（保留供测试/参考；core 使用 [`Aggregator::apply`]）。
#[allow(dead_code)]
pub fn aggregate_all(members: &[Member]) -> Vec<(&str, LauncherUpdate)> {
    group_by_desktop(members)
        .into_iter()
        .map(|(d, g)| (d, aggregate(&g)))
        .collect()
}

/// 有状态聚合器：事件驱动的粘性持有者 + SEEK 间隙兜底。
///
/// 随 `LeaderState` 新建而重置，leader 易主 / handoff 接管自动归零。
pub struct Aggregator {
    /// desktop → 当前 primary 持有者 pid。由 [`on_intent`](Self::on_intent) 更新；
    /// 持有者消失（退出 / idle）时移除并触发兜底。
    holders: HashMap<String, u32>,
    /// (desktop, primary_pid) → 该 primary 最近一次合法采样的 (progress, 时间戳)。
    /// 必须按 primary 分桶：ratio 短暂失效时用**该实例自己**的旧值兜底，
    /// 而不是其他实例的值（否则 launcher 进度会"跳回另一个实例"）。
    last_good: HashMap<(String, u32), (f64, Instant)>,
    staleness: Duration,
}

impl Aggregator {
    pub fn new() -> Self {
        Aggregator {
            holders: HashMap::new(),
            last_good: HashMap::new(),
            staleness: Duration::from_secs(3),
        }
    }

    /// 夺权事件：用户对 `pid` 表达了"关注我"的意图，primary 锁定到该实例。
    ///
    /// 由 core 在收到以下事件时调用：`FileLoaded`、`Paused(false)`、
    /// `Seeking(true)`、`Fullscreen(true)`。非夺权事件**不得**调用本方法。
    ///
    /// 调用方无需保证 pid 当前在成员表中——`apply` 会在持有者不存在/idle 时
    /// 自动移除并走兜底。
    pub fn on_intent(&mut self, desktop: &str, pid: u32) {
        self.holders.insert(desktop.to_string(), pid);
    }

    /// 对一组成员产出最终 LauncherUpdate。
    pub fn apply(&mut self, desktop: &str, group: &[&Member]) -> LauncherUpdate {
        // 1) 尝试使用当前持有者（必须在组内且非 idle）
        if let Some(&holder_pid) = self.holders.get(desktop) {
            if let Some(m) = group
                .iter()
                .copied()
                .find(|m| m.pid == holder_pid && m.state.idle != Some(true))
            {
                let has_playing = group.iter().any(|m| m.state.playing());
                let prog = ratio(m);
                let u = LauncherUpdate {
                    progress: prog.unwrap_or(0.0),
                    progress_visible: prog.is_some(),
                    has_playing,
                    primary_pid: m.pid,
                };
                return self.apply_fallback(desktop, u);
            }
            // 持有者已退出或变为 idle → 释放
            self.holders.remove(desktop);
        }

        // 2) 无持有者 → 兜底排序选继任者，并锁定
        let u = select_successor(group);
        if u.primary_pid != 0 {
            self.holders.insert(desktop.to_string(), u.primary_pid);
        }
        self.apply_fallback(desktop, u)
    }

    /// 本轮 ratio 不可用 → 用该 primary 自己的上次有效值兜底。
    /// 仅真实采样成功才刷新时间戳；兜底不刷新，否则 staleness 永不生效。
    pub fn apply_fallback(&mut self, desktop: &str, mut u: LauncherUpdate) -> LauncherUpdate {
        let real_valid = u.progress_visible;
        let key = (desktop.to_string(), u.primary_pid);

        if !real_valid && u.primary_pid != 0 {
            match self.last_good.get(&key) {
                Some((p, ts)) if ts.elapsed() < self.staleness => {
                    u.progress = *p;
                    u.progress_visible = true;
                }
                Some(_) => {
                    self.last_good.remove(&key);
                }
                None => {}
            }
        }
        if real_valid && u.primary_pid != 0 {
            self.last_good.insert(key, (u.progress, Instant::now()));
        }
        u
    }

    /// 丢弃已没有任何成员的 desktop 的持有者/兜底缓存，避免长期运行时无限累积。
    pub fn retain_desktops(&mut self, keep: &[&str]) {
        self.holders.retain(|d, _| keep.contains(&d.as_str()));
        self.last_good.retain(|(d, _), _| keep.contains(&d.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::player::{Member, PlayerState};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn member(pid: u32, paused: bool, pos: f64, dur: f64, since: u64) -> Member {
        Member {
            pid,
            start_ms: 1000,
            desktop: "mpv.desktop".into(),
            state: PlayerState {
                paused: Some(paused),
                pos: Some(pos),
                duration: Some(dur),
                idle: Some(false),
                seeking: Some(false),
                focused: false,
                fullscreen: false,
            },
            playing_since_ms: Some(since),
            last_seen_ms: now(),
            last_action_ms: now(),
        }
    }

    fn lu(p: f64, vis: bool, playing: bool) -> LauncherUpdate {
        LauncherUpdate { progress: p, progress_visible: vis, has_playing: playing, primary_pid: 0 }
    }

    // ---- 兜底排序 ----

    #[test]
    fn select_successor_prefers_playing() {
        let mut a = member(1, true, 40.0, 100.0, 5);  // paused, 但 last_action 更新
        a.last_action_ms = 200;
        let mut b = member(2, false, 70.0, 100.0, 9); // playing
        b.last_action_ms = 50;
        let u = aggregate(&[&a, &b]);
        assert_eq!(u.primary_pid, 2);
        assert!(u.has_playing);
        assert!((u.progress - 0.7).abs() < 1e-9);
    }

    #[test]
    fn select_successor_uses_last_action_tiebreak() {
        let mut a = member(1, false, 30.0, 100.0, 5);
        a.last_action_ms = 100;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 200;
        let u = aggregate(&[&a, &b]);
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn select_successor_uses_focused_tiebreak() {
        let mut a = member(1, true, 30.0, 100.0, 5);
        a.last_action_ms = 200;
        a.state.focused = false;
        let mut b = member(2, true, 70.0, 100.0, 9);
        b.last_action_ms = 100;
        b.state.focused = true;
        let u = aggregate(&[&a, &b]);
        // 同层（都暂停）时 focused 优先于 last_action
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn all_paused_keeps_progress_visible() {
        let a = member(1, true, 30.0, 100.0, 5);
        let u = aggregate(&[&a]);
        assert!(!u.has_playing);
        assert!(u.progress_visible);
        assert!((u.progress - 0.3).abs() < 1e-9);
    }

    #[test]
    fn idle_hides_progress() {
        let mut a = member(1, true, 30.0, 100.0, 5);
        a.state.idle = Some(true);
        a.state.pos = None;
        a.state.duration = None;
        let u = aggregate(&[&a]);
        assert!(!u.progress_visible);
        assert_eq!(u.progress, 0.0);
        assert_eq!(u.primary_pid, 0);
    }

    // ---- 事件驱动持有者 ----

    #[test]
    fn intent_locks_primary_even_if_paused() {
        // 用户对暂停的 A 发起夺权（例如 resume→pause 或拖拽），A 必须是 primary
        let mut agg = Aggregator::new();
        let a = member(1, true, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("d", &g);
        assert_eq!(u.primary_pid, 1);
        assert!((u.progress - 0.3).abs() < 1e-9);
    }

    #[test]
    fn new_intent_takes_over() {
        let mut agg = Aggregator::new();
        let a = member(1, true, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);

        agg.on_intent("d", 2); // B 发出新夺权
        let u = agg.apply("d", &g);
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn holder_persists_through_pause_and_seek_end() {
        // A 夺权 → 暂停 A → primary 仍为 A（暂停是非夺权事件）
        let mut agg = Aggregator::new();
        let a = member(1, false, 30.0, 100.0, 5);
        let b = member(2, true, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let u1 = agg.apply("d", &g);
        assert_eq!(u1.primary_pid, 1);

        let mut a2 = a.clone();
        a2.state.paused = Some(true);
        let g2: Vec<&Member> = vec![&a2, &b];
        let u2 = agg.apply("d", &g2);
        assert_eq!(u2.primary_pid, 1, "暂停不得让位");
        assert!(u2.progress_visible);
    }

    #[test]
    fn paused_primary_holds_while_other_instance_plays() {
        // 用户暂停 A 去看 B（不再操作）：
        // 在事件驱动模型里 primary 仍是 A，直到对 B 发出夺权事件。
        // 这是刻意的粘性语义——避免暂停事件本身被误读为"关注 A"。
        // 用户若想显示 B，对 B 做 resume/seek/fullscreen 即可。
        let mut agg = Aggregator::new();
        let a = member(1, false, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);

        // A 暂停（非夺权）
        let mut a2 = a.clone();
        a2.state.paused = Some(true);
        let g2: Vec<&Member> = vec![&a2, &b];
        let u = agg.apply("d", &g2);
        assert_eq!(u.primary_pid, 1);

        // B 发出 resume 夺权 → primary 切到 B
        agg.on_intent("d", 2);
        let u2 = agg.apply("d", &g2);
        assert_eq!(u2.primary_pid, 2);
    }

    #[test]
    fn holder_released_when_member_leaves() {
        let mut agg = Aggregator::new();
        let a = member(1, true, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);

        // A 退出
        let g2: Vec<&Member> = vec![&b];
        let u = agg.apply("d", &g2);
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn holder_released_when_idle() {
        let mut agg = Aggregator::new();
        let a = member(1, true, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        agg.on_intent("d", 1);
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);

        let mut a2 = a.clone();
        a2.state.idle = Some(true);
        a2.state.pos = None;
        a2.state.duration = None;
        let g2: Vec<&Member> = vec![&a2, &b];
        let u = agg.apply("d", &g2);
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn no_intent_uses_fallback_selection() {
        let mut agg = Aggregator::new();
        let a = member(1, true, 30.0, 100.0, 5);
        let b = member(2, false, 70.0, 100.0, 9);
        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("d", &g);
        assert_eq!(u.primary_pid, 2, "无意图时兜底应选播放中的 B");
    }

    // ---- SEEK 间隙兜底（与仲裁无关） ----

    #[test]
    fn fallback_uses_last_good_during_seek_gap() {
        let mut agg = Aggregator::new();
        let mut u = lu(0.42, true, true);
        u.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", u);

        let mut u2 = lu(0.0, false, true);
        u2.primary_pid = 1;
        let out = agg.apply_fallback("x.desktop", u2);
        assert!(out.progress_visible);
        assert!((out.progress - 0.42).abs() < 1e-9);
    }

    #[test]
    fn fallback_expires_after_staleness() {
        let mut agg = Aggregator::new();
        agg.staleness = Duration::ZERO;
        let mut u = lu(0.42, true, true);
        u.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", u);

        let mut u2 = lu(0.0, false, true);
        u2.primary_pid = 1;
        let out = agg.apply_fallback("x.desktop", u2);
        assert!(!out.progress_visible);
    }

    #[test]
    fn fallback_applied_for_paused_seeking_primary() {
        // 兜底不依赖 has_playing：暂停的 primary ratio 不可用同样兜底
        let mut agg = Aggregator::new();
        let mut u = lu(0.42, true, false);
        u.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", u);

        let mut u2 = lu(0.0, false, false);
        u2.primary_pid = 1;
        let out = agg.apply_fallback("x.desktop", u2);
        assert!(out.progress_visible);
        assert!((out.progress - 0.42).abs() < 1e-9);
    }

    #[test]
    fn fallback_not_applied_when_primary_zero() {
        let mut agg = Aggregator::new();
        let mut u = lu(0.42, true, true);
        u.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", u);

        let mut u2 = lu(0.0, false, false);
        u2.primary_pid = 0;
        let out = agg.apply_fallback("x.desktop", u2);
        assert!(!out.progress_visible);
        assert_eq!(out.progress, 0.0);
    }

    #[test]
    fn fallback_does_not_leak_across_primaries() {
        let mut agg = Aggregator::new();
        let mut ua = lu(0.42, true, true);
        ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);

        let mut ub = lu(0.0, false, true);
        ub.primary_pid = 2;
        let out = agg.apply_fallback("x.desktop", ub);
        assert!(!out.progress_visible);
        assert_eq!(out.progress, 0.0);
    }

    #[test]
    fn seek_gap_keeps_primary_own_value() {
        let mut agg = Aggregator::new();
        let mut ua1 = lu(0.30, true, true); ua1.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua1);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        let mut ua2 = lu(0.0, false, true); ua2.primary_pid = 1;
        let out = agg.apply_fallback("x.desktop", ua2);
        assert!(out.progress_visible);
        assert!((out.progress - 0.30).abs() < 1e-9);
    }

    #[test]
    fn paused_seeking_primary_keeps_own_fallback_value() {
        // 持有者暂停且 ratio 不可用：兜底到自己的旧值
        let mut agg = Aggregator::new();
        let mut ua = lu(0.30, true, false); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);

        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.pos = None;
        a.state.seeking = Some(true);
        a.last_action_ms = 200;
        let mut b = member(2, true, 70.0, 100.0, 9);
        b.last_action_ms = 50;

        agg.on_intent("x.desktop", 1);

        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("x.desktop", &g);
        assert_eq!(u.primary_pid, 1);
        assert!(u.progress_visible);
        assert!((u.progress - 0.30).abs() < 1e-9);
    }

    #[test]
    fn seeking_paused_primary_falls_back_to_own_value() {
        // A 通过 Seeking(true) 夺权，A 暂停且 pos 暂缺 → 兜底到 A 自己的值
        let mut agg = Aggregator::new();
        let mut ua = lu(0.30, true, true); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        agg.on_intent("x.desktop", 1);

        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.paused = Some(true);
        a.state.seeking = Some(true);
        a.state.pos = None;
        a.last_action_ms = 200;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 50;

        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("x.desktop", &g);
        assert_eq!(u.primary_pid, 1);
        assert!(u.progress_visible);
        assert!((u.progress - 0.30).abs() < 1e-9);
    }
}