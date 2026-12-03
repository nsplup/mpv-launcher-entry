//! 多实例状态聚合 → LauncherEntry 属性。
//!
//! 规则：
//! - 按 desktop 文件名分组，每组独立上报一条信号；
//! - 组内**有实例在播放**：primary = "播放类"（真正播放的实例 ∪ SEEK 中
//!   的非 idle 实例）中 `last_action_ms` 最大者；`seeking` 仅作同刻平局键。
//!   SEEK 中实例必须参与：SEEK 期间 mpv 会短暂置 paused=true，若只认
//!   playing() 会把用户正在操作的实例排除，primary 落到别人身上，
//!   apply_fallback 随即以别人的 pid 读到别人的旧值。
//! - 组内**全部暂停/空闲**：primary = 非 idle 候选中 `last_action_ms` 最大者；
//!   SEEK 中的实例即使 pos 暂不可用也不排除；
//! - SEEK 间隙 ratio 短暂不可用：由 [`Aggregator`] 用**该 primary 自己**
//!   上次有效值兜底（按 (desktop, primary_pid) 分桶，≤3s）。
//! - 粘性 primary 只在自然 primary 的 `last_action` **严格前进**时切换，
//!   避免 IPC 延迟窗口内 natural primary 因 pid 决胜抖动污染 sticky。
//!
//! 多实例稳定性（关键）：
//! - [`Aggregator`] 维护**粘性 primary**：用户最近操作过的实例在 1.5s 内
//!   强制为 primary，消除跨进程 IPC 延迟窗口内 primary 抖到别人身上的问题；
//!   粘性 primary 只在**当前类别**（播放 / 候选）内生效：有播放实例时不会
//!   被强行拉到暂停实例上；
//!   **粘性来源与最终 primary 选取同源**——都走 [`aggregate_with_primary`]
//!   的排序规则（含 `seeking` 平局键），避免两处逻辑漂移导致 SEEK 期间
//!   primary 误判、兜底读到其他实例的旧值。
//! - [`LauncherUpdate::primary_pid`] 为内部字段（不进 DBus），供 core 侧
//!   EmitGate 在 primary 切换时绕过节流立即下发。
//!
//! 注意：Unity LauncherEntry 协议中只上报 `progress` / `progress-visible`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::player::Member;

/// 上报所需属性 + 内部 primary 标记。
///
/// `primary_pid` 不进入 DBus 属性字典，仅供 EmitGate 判断 primary 是否切换。
#[derive(Debug, Clone, PartialEq)]
pub struct LauncherUpdate {
    pub progress: f64,
    pub progress_visible: bool,
    /// 内部标记：组内是否有播放中实例。不下发；参与 `PartialEq` 让 playing
    /// 状态翻转时 EmitGate 能感知变化。注意：`apply_fallback` 不再依赖它
    /// （暂停中 SEEK 的 primary 同样兜底）。
    pub has_playing: bool,
    /// 内部标记：本轮选出的 primary 成员 pid；primary 切换时 EmitGate 绕过节流。
    pub primary_pid: u32,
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

/// 纯函数聚合（无粘性）。`forced` 为粘性 primary 时优先使用。
fn aggregate_with_primary(group: &[&Member], forced: Option<u32>) -> LauncherUpdate {
    let has_playing = group.iter().any(|m| m.state.playing());

    if let Some(pid) = forced {
        if let Some(m) = group
            .iter()
            .copied()
            .find(|m| m.pid == pid && m.state.idle != Some(true))
        {
            // SEEK 中的实例视为"播放类"：SEEK 期间 mpv 会把 paused 短暂
            // 置 true，若只认 playing() 会把用户正在操作的实例排除，
            // primary 抖到别人身上，apply_fallback 随即以别人的 pid
            // 读到别人的旧值。
            let eligible = if has_playing {
                m.state.playing() || m.state.seeking == Some(true)
            } else {
                m.state.pos.is_some() || m.state.seeking == Some(true)
            };
            if eligible {
                let prog = ratio(m);
                return LauncherUpdate {
                    progress: prog.unwrap_or(0.0),
                    progress_visible: prog.is_some(),
                    has_playing,
                    primary_pid: m.pid,
                };
            }
        }
    }

    // 播放类 = 真正在播放的 ∪ SEEK 中的非 idle 实例。
    // SEEK 中实例虽然 paused 可能为 true（mpv 短暂置位），但用户正在
    // 操作它，必须参与 primary 选取；否则用户 SEEK 时 primary 会落到
    // 另一个实例上，兜底值也跟着变成别人的。
    let playing_class: Vec<&Member> = group
        .iter()
        .filter(|m| {
            m.state.playing() || (m.state.seeking == Some(true) && m.state.idle != Some(true))
        })
        .copied()
        .collect();
    if !playing_class.is_empty() {
        let primary = playing_class
            .iter()
            .copied()
            .max_by_key(|m| {
                (
                    m.last_action_ms,
                    m.state.seeking == Some(true),
                    m.playing_since_ms.unwrap_or(0),
                    m.pid,
                )
            })
            .unwrap();
        let prog = ratio(primary);
        return LauncherUpdate {
            progress: prog.unwrap_or(0.0),
            progress_visible: prog.is_some(),
            // 关键修正：has_playing 反映"是否有真播放的实例"，供 EmitGate
            // 的 PartialEq 感知 playing 翻转；不能硬编码 true（SEEK 豁免
            // 进 playing_class 的实例不是真播放）。
            has_playing,
            primary_pid: primary.pid,
        };
    }

    // 全暂停/空闲（既无真播放也无 SEEK 中实例）
    let candidate = group
        .iter()
        .filter(|m| {
            m.state.idle != Some(true)
                && (m.state.pos.is_some() || m.state.seeking == Some(true))
        })
        .copied()
        .max_by_key(|m| {
            (
                m.last_action_ms,
                m.state.seeking == Some(true),
                m.last_seen_ms,
                m.pid,
            )
        });
    match candidate {
        Some(m) => {
            let prog = ratio(m);
            LauncherUpdate {
                progress: prog.unwrap_or(0.0),
                progress_visible: prog.is_some(),
                has_playing: false,
                primary_pid: m.pid,
            }
        }
        None => LauncherUpdate {
            progress: 0.0,
            progress_visible: false,
            has_playing: false,
            primary_pid: 0,
        },
    }
}

/// 聚合一组（同 desktop）成员。纯函数，签名稳定（无粘性，供测试/参考）。
pub fn aggregate(group: &[&Member]) -> LauncherUpdate {
    aggregate_with_primary(group, None)
}

/// 按 desktop 分组（保持确定性顺序）。
pub fn group_by_desktop(members: &[Member]) -> Vec<(String, Vec<&Member>)> {
    let mut desktops: Vec<String> = members.iter().map(|m| m.desktop.clone()).collect();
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
pub fn aggregate_all(members: &[Member]) -> Vec<(String, LauncherUpdate)> {
    group_by_desktop(members)
        .into_iter()
        .map(|(d, g)| (d, aggregate(&g)))
        .collect()
}

/// 有状态聚合器：粘性 primary + SEEK 间隙兜底。
///
/// 随 `LeaderState` 新建而重置，leader 易主 / handoff 接管自动归零。
pub struct Aggregator {
    /// (desktop, primary_pid) → 该 primary 最近一次合法采样的 (progress, 时间戳)。
    /// 注意：必须按 primary 分桶。若只按 desktop 分桶（原实现），SEEK 实例 A
    /// 的 ratio 短暂失效时会用 B 的旧进度兜底，launcher 表现为进度"跳回另一个实例"。
    last_good: HashMap<(String, u32), (f64, Instant)>,
    staleness: Duration,
    sticky: HashMap<String, (u32, Instant, u64)>,
    sticky_dur: Duration,
}

impl Aggregator {
    pub fn new() -> Self {
        Aggregator {
            last_good: HashMap::new(),
            staleness: Duration::from_secs(3),
            sticky: HashMap::new(),
            sticky_dur: Duration::from_millis(1500),
        }
    }

    /// 结合粘性 primary + SEEK 间隙兜底，对一组成员产出最终 LauncherUpdate。
    pub fn apply(&mut self, desktop: &str, group: &[&Member]) -> LauncherUpdate {
        let natural = aggregate_with_primary(group, None);

        // sticky 更新：仅当自然 primary 的 last_action 严格前进时才更新。
        //
        // 关键修复：不再以 `pid != o.pid` 作为更新条件。否则在 A 的 State
        // 因 IPC 延迟尚未到达、leader 眼中 A.last_action 与 B 相同（或 B
        // 略大）的窗口内，natural primary 因 pid 决胜暂时变成 B，sticky
        // 被错误写成 B；A 的 State 到达后即使 A 重新成为 natural primary，
        // sticky 也已被污染。更糟的是若 B 的 last_action 恰好 ≥ A 的新值，
        // A 永远抢不回 sticky，apply_fallback 持续以 (d, B) 读到 B 的
        // last_good —— 表现为"A 在 SEEK，launcher 却显示 B 的进度"。
        if natural.primary_pid != 0 {
            if let Some(o) = group.iter().copied().find(|m| m.pid == natural.primary_pid) {
                if o.last_action_ms > 0 {
                    let update = match self.sticky.get(desktop) {
                        None => true,
                        // 只比较 last_action：真正的新操作者必然带来更大的
                        // last_action；同刻或更小的 last_action 视为抖动，保留
                        // 现有 sticky primary，避免 IPC 延迟窗口的 primary 抖动。
                        Some((_, _, la)) => o.last_action_ms > *la,
                    };
                    if update {
                        self.sticky.insert(
                            desktop.to_string(),
                            (o.pid, Instant::now(), o.last_action_ms),
                        );
                    }
                }
            }
        }

        let forced = self.sticky.get(desktop).and_then(|(pid, ts, _)| {
            // 检查该粘性实例当前是否正在 SEEK
            let is_seeking = group.iter().any(|m| m.pid == *pid && m.state.seeking == Some(true));
            
            // 正在 SEEK 的实例豁免 1.5s 超时限制，确保 SEEK 全程稳定不掉主
            if is_seeking || ts.elapsed() < self.sticky_dur { 
                Some(*pid) 
            } else { 
                None 
            }
        });

        let u = aggregate_with_primary(group, forced);
        self.apply_fallback(desktop, u)
    }

    /// 本轮 ratio 不可用（典型：该实例 SEEK 中 pos 暂缺）→ 用它自己的上次
    /// 有效值兜底。仅真实采样成功才刷新时间戳；兜底不刷新，否则 staleness
    /// 永不生效。
    ///
    /// 兜底条件只看"有明确 primary 且 ratio 不可用"，不依赖 has_playing：
    /// 暂停中处于 SEEK 的实例同样是合法 primary（候选/播放类分支允许），
    /// 其 ratio 暂时不可用也应兜底到它自己的旧值。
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
            },
            playing_since_ms: Some(since),
            last_seen_ms: now(),
            last_action_ms: now(),
        }
    }

    fn lu(p: f64, vis: bool, playing: bool) -> LauncherUpdate {
        LauncherUpdate { progress: p, progress_visible: vis, has_playing: playing, primary_pid: 0 }
    }

    /// 回归：SEEK 期间 mpv 短暂 paused=true，正在 SEEK 的实例仍必须是 primary，
    /// 不得让位给另一个正在播放的实例。原 bug：playing 分支只认 playing()，
    /// A 被排除 → natural=B → forced=B → fallback 读 B 的旧值。
    #[test]
    fn seeking_paused_instance_wins_playing_primary() {
        // A：正在 SEEK，mpv 短暂置 paused=true，last_action 最新
        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.paused = Some(true);
        a.state.seeking = Some(true);
        a.last_action_ms = 200;
        // B：正常播放，last_action 较旧
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 50;

        let u = aggregate(&[&a, &b]);
        assert!(u.has_playing);              // B 仍在播放
        assert_eq!(u.primary_pid, 1, "正在 SEEK 的 A 必须是 primary");
        assert!((u.progress - 0.4).abs() < 1e-9);
    }

    /// 回归：上述场景下 ratio 不可用（pos 也短暂缺失）时，兜底必须读 A 的
    /// 旧值，而不是 B 的。
    #[test]
    fn seeking_paused_primary_falls_back_to_own_value() {
        let mut agg = Aggregator::new();
        // A 上一轮有效值 0.30，B 上一轮有效值 0.70
        let mut ua = lu(0.30, true, true); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.paused = Some(true);
        a.state.seeking = Some(true);
        a.state.pos = None;                  // SEEK 中 pos 暂缺
        a.last_action_ms = 200;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 50;

        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("x.desktop", &g);
        assert_eq!(u.primary_pid, 1);
        assert!(u.progress_visible);
        assert!((u.progress - 0.30).abs() < 1e-9, "progress={}", u.progress);
    }

    /// forced 分支也要接受 SEEK 中的非 idle 实例（sticky 命中 A 时不能被排除）。
    #[test]
    fn forced_seeking_paused_is_eligible() {
        let mut agg = Aggregator::new();
        // 先让 A 成为 sticky
        let mut a1 = member(1, false, 50.0, 100.0, 5);
        a1.last_action_ms = 200;
        let mut b1 = member(2, false, 30.0, 100.0, 9);
        b1.last_action_ms = 100;
        let g1: Vec<&Member> = vec![&a1, &b1];
        let _ = agg.apply("d", &g1);

        // A 开始 SEEK，paused 短暂 true
        let mut a2 = a1.clone();
        a2.state.paused = Some(true);
        a2.state.seeking = Some(true);
        let g2: Vec<&Member> = vec![&a2, &b1];
        let u = agg.apply("d", &g2);
        assert_eq!(u.primary_pid, 1, "sticky 命中 A，SEEK 中也必须仍是 A");
    }

    #[test]
    fn seek_completion_wins_primary() {
        let mut a = member(1, false, 10.0, 100.0, 5);
        a.last_action_ms = 100;
        let mut b = member(2, false, 80.0, 100.0, 9);
        b.last_action_ms = 50;
        let u = aggregate(&[&a, &b]);
        assert!((u.progress - 0.1).abs() < 1e-9);
        assert_eq!(u.primary_pid, 1);
    }

    #[test]
    fn last_operated_playing_instance_wins() {
        // a 仍在 SEEK，但用户随后操作了 b —— 以最后操作的播放实例 b 为准
        let mut a = member(1, false, 40.0, 100.0, 5);
        a.state.seeking = Some(true);
        a.last_action_ms = 10;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 100;
        let u = aggregate(&[&a, &b]);
        assert!((u.progress - 0.7).abs() < 1e-9, "progress={}", u.progress);
        assert_eq!(u.primary_pid, 2);
    }

    #[test]
    fn playing_beats_recently_operated_paused() {
        // A 在播放，B 暂停但 last_action 更新 —— 有播放时以播放实例为准
        let mut a = member(1, false, 50.0, 100.0, 5);
        a.last_action_ms = 10;
        let mut b = member(2, true, 30.0, 100.0, 9);
        b.last_action_ms = 100;
        let u = aggregate(&[&a, &b]);
        assert!(u.has_playing);
        assert_eq!(u.primary_pid, 1);
        assert!((u.progress - 0.5).abs() < 1e-9);
    }

    #[test]
    fn sticky_does_not_pull_primary_onto_paused_instance() {
        // 经 Aggregator：op 只在播放类别里选，粘性也不会拉到暂停的 B
        let mut agg = Aggregator::new();
        let mut a = member(1, false, 50.0, 100.0, 5);
        a.last_action_ms = 10;
        let mut b = member(2, true, 30.0, 100.0, 9);
        b.last_action_ms = 100;
        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("d", &g);
        assert_eq!(u.primary_pid, 1);
        assert!((u.progress - 0.5).abs() < 1e-9);
    }

    #[test]
    fn last_paused_instance_wins_when_all_paused() {
        // A、B 均暂停；B 最后暂停（last_action 最大）→ primary = B
        let mut a = member(1, true, 20.0, 100.0, 5);
        a.last_action_ms = 100;
        let mut b = member(2, true, 60.0, 100.0, 9);
        b.last_action_ms = 200;
        let u = aggregate(&[&a, &b]);
        assert!(!u.has_playing);
        assert_eq!(u.primary_pid, 2);
        assert!((u.progress - 0.6).abs() < 1e-9);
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
    fn paused_seeking_instance_not_dropped_from_candidate() {
        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.pos = None;
        a.state.seeking = Some(true);
        a.last_action_ms = 100;
        let mut b = member(2, true, 70.0, 100.0, 9);
        b.last_action_ms = 50;
        let u = aggregate(&[&a, &b]);
        assert!(!u.has_playing);
        // a（SEEK 中、pos 暂不可用）必须是候选胜出者
        assert_eq!(u.primary_pid, 1);
        // a 的 ratio 不可用：纯聚合下 visible=false、progress=0.0
        assert!(!u.progress_visible);
        assert_eq!(u.progress, 0.0);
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
    }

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
        u2.primary_pid = 0;   // 无 primary
        let out = agg.apply_fallback("x.desktop", u2);
        assert!(!out.progress_visible);
        assert_eq!(out.progress, 0.0);
    }

    #[test]
    fn fallback_does_not_leak_across_primaries() {
        // A(pid=1) 采样成功 0.42 → 之后 B(pid=2) 成为 primary 且 ratio 不可用。
        // 不得回退到 A 的旧值（这正是 SEEK A 时进度"跳回 B"的镜像）。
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
        // A 先采样 0.30；B 后来被采成 0.70；A 再次成为 primary 且 ratio 不可用
        // → 必须回退到 A 的 0.30，而不是 B 的 0.70。
        let mut agg = Aggregator::new();
        let mut ua1 = lu(0.30, true, true); ua1.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua1);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        let mut ua2 = lu(0.0, false, true); ua2.primary_pid = 1;
        let out = agg.apply_fallback("x.desktop", ua2);
        assert!(out.progress_visible);
        assert!((out.progress - 0.30).abs() < 1e-9, "progress={}", out.progress);
    }

    /// 回归：IPC 延迟窗口内，A 的新状态还没到 leader，快照里 A 暂时
    /// 看起来不如 B —— 粘性 primary 必须让 primary 仍为 A，不回落到 B。
    #[test]
    fn sticky_primary_holds_through_state_lag() {
        let mut agg = Aggregator::new();
        let mut a = member(1, false, 50.0, 100.0, 5);
        a.last_action_ms = 200;
        let mut b = member(2, false, 30.0, 100.0, 9);
        b.last_action_ms = 100;
        let g: Vec<&Member> = vec![&a, &b];
        let u1 = agg.apply("d", &g);
        assert_eq!(u1.primary_pid, 1);
        assert!((u1.progress - 0.5).abs() < 1e-9);

        // 模拟延迟：这一轮快照里 A 仍是旧状态（last_action 没涨），
        // B 的 last_seen 更新（非用户操作，last_action 不变）
        let mut a2 = a.clone();
        a2.last_action_ms = 200;
        a2.state.seeking = Some(true);
        a2.state.seeking = Some(false);
        let mut b2 = b.clone();
        b2.last_seen_ms = now();
        let g2: Vec<&Member> = vec![&a2, &b2];
        let u2 = agg.apply("d", &g2);
        // 粘性：仍显示 A
        assert_eq!(u2.primary_pid, 1, "progress={}", u2.progress);
        assert!((u2.progress - 0.5).abs() < 1e-9);
    }

    /// 用户切换到 B 上操作时，粘性应随之切到 B。
    #[test]
    fn sticky_switches_to_new_operator() {
        let mut agg = Aggregator::new();
        let mut a = member(1, false, 50.0, 100.0, 5);
        a.last_action_ms = 200;
        let mut b = member(2, false, 30.0, 100.0, 9);
        b.last_action_ms = 100;
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);

        let mut b3 = b.clone();
        b3.last_action_ms = 400;
        let g3: Vec<&Member> = vec![&a, &b3];
        let u = agg.apply("d", &g3);
        assert_eq!(u.primary_pid, 2);
        assert!((u.progress - 0.3).abs() < 1e-9);
    }

    /// 回归：A 的 State 因 IPC 延迟未到，leader 眼中 A.last_action 与 B
    /// 相同；此时 natural primary 可能因 pid 决胜暂时变成 B。sticky 不得
    /// 被污染，primary 必须保持 A，fallback 只读 A 的 last_good。
    #[test]
    fn sticky_not_polluted_by_ipc_lag_pid_tiebreak() {
        let mut agg = Aggregator::new();

        // 预置 last_good：A(pid=1)=0.30，B(pid=2)=0.70
        let mut ua = lu(0.30, true, true); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        // 第一轮：A 播放且 last_action 大 → sticky = A
        let mut a = member(1, false, 30.0, 100.0, 5);
        a.last_action_ms = 300;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 100;
        let g: Vec<&Member> = vec![&a, &b];
        let u1 = agg.apply("x.desktop", &g);
        assert_eq!(u1.primary_pid, 1);

        // 第二轮：模拟 A 的 State 延迟（leader 眼中 A.last_action=300 未变，
        // 但 B 的 last_action 被刷到 300 —— 例如 B 的 duration 抖动），
        // A 同时开始 SEEK（pos 暂缺）。此时 natural 因 pid 决胜（pid=2>1）
        // 落到 B，但 sticky 不得被污染。
        let mut a2 = a.clone();
        a2.last_action_ms = 300;        // 延迟：A 的新 last_action 没到
        a2.state.seeking = Some(true);
        a2.state.pos = None;
        let mut b2 = b.clone();
        b2.last_action_ms = 300;        // B 恰好同刻
        let g2: Vec<&Member> = vec![&a2, &b2];
        let u2 = agg.apply("x.desktop", &g2);
        assert_eq!(u2.primary_pid, 1, "sticky 不得被延迟窗口污染");
        assert!(u2.progress_visible);
        assert!((u2.progress - 0.30).abs() < 1e-9, "progress={}", u2.progress);

        // 第三轮：A 的 State 终于到达，last_action=400
        let mut a3 = a.clone();
        a3.last_action_ms = 400;
        a3.state.seeking = Some(true);
        a3.state.pos = None;
        let g3: Vec<&Member> = vec![&a3, &b2];
        let u3 = agg.apply("x.desktop", &g3);
        assert_eq!(u3.primary_pid, 1);
        assert!((u3.progress - 0.30).abs() < 1e-9);
    }

    /// 用户真正切到 B 时，sticky 必须立即跟随（last_action 严格前进）。
    #[test]
    fn sticky_follows_real_operator_switch() {
        let mut agg = Aggregator::new();
        let mut a = member(1, false, 50.0, 100.0, 5);
        a.last_action_ms = 200;
        let mut b = member(2, false, 30.0, 100.0, 9);
        b.last_action_ms = 100;
        let g: Vec<&Member> = vec![&a, &b];
        let _ = agg.apply("d", &g);  // sticky = A

        let mut b3 = b.clone();
        b3.last_action_ms = 500;     // B 被操作，严格超过 A 的 200
        let g3: Vec<&Member> = vec![&a, &b3];
        let u = agg.apply("d", &g3);
        assert_eq!(u.primary_pid, 2);
    }

    /// 回归：SEEK 期间自然 primary 与最终 primary 必须一致，兜底只读本实例
    /// 的旧值。原 bug：`op` 漏 seeking 平局键 → sticky 指向 pid 更大的 B →
    /// forced = B → fallback 读 B 的 last_good。
    #[test]
    fn seek_gap_does_not_use_other_instances_value() {
        let mut agg = Aggregator::new();
        // 预置：A(pid=1) 上次有效值 0.30，B(pid=2) 上次有效值 0.70
        let mut ua = lu(0.30, true, true); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);
        let mut ub = lu(0.70, true, true); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        // A 在 SEEK（pos 暂缺），A、B 的 last_action_ms 同刻；A 的 pid 更小
        let mut a = member(1, false, 40.0, 100.0, 5);
        a.state.pos = None;
        a.state.seeking = Some(true);
        a.last_action_ms = 100;
        let mut b = member(2, false, 70.0, 100.0, 9);
        b.last_action_ms = 100;

        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("x.desktop", &g);
        assert_eq!(u.primary_pid, 1, "primary 应为正在 SEEK 的 A");
        assert!(u.progress_visible);
        assert!((u.progress - 0.30).abs() < 1e-9, "progress={}", u.progress);
    }

    /// 回归：全暂停时处于 SEEK 的实例也是合法 primary，ratio 不可用时应
    /// 兜底到它自己的旧值（原实现 `has_playing` 守卫会跳过兜底）。
    #[test]
    fn paused_seeking_primary_keeps_own_fallback_value() {
        let mut agg = Aggregator::new();
        let mut ua = lu(0.30, true, false); ua.primary_pid = 1;
        let _ = agg.apply_fallback("x.desktop", ua);
        let mut ub = lu(0.70, true, false); ub.primary_pid = 2;
        let _ = agg.apply_fallback("x.desktop", ub);

        let mut a = member(1, true, 40.0, 100.0, 5);
        a.state.pos = None;
        a.state.seeking = Some(true);
        a.last_action_ms = 200;
        let mut b = member(2, true, 70.0, 100.0, 9);
        b.last_action_ms = 50;

        let g: Vec<&Member> = vec![&a, &b];
        let u = agg.apply("x.desktop", &g);
        assert_eq!(u.primary_pid, 1);
        assert!(u.progress_visible);
        assert!((u.progress - 0.30).abs() < 1e-9, "progress={}", u.progress);
    }
}