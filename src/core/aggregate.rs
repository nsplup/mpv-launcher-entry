//! 多实例状态聚合 → LauncherEntry 属性。
//!
//! 规则：
//! - 按 desktop 文件名分组，每组独立上报一条信号；
//! - 组内**有实例在播放**：primary = 播放实例中 `last_action_ms` 最大者
//!   （即"最后操作过的正在播放实例"）；`seeking` 仅作同刻平局键；
//! - 组内**全部暂停/空闲**：primary = 非 idle 候选中 `last_action_ms` 最大者；
//!   SEEK 中的实例即使 pos 暂不可用也不排除；
//! - SEEK 间隙 ratio 短暂不可用：由 [`Aggregator`] 用上次有效值兜底（≤3s）。
//!
//! 多实例稳定性（关键）：
//! - [`Aggregator`] 维护**粘性 primary**：用户最近操作过的实例在 1.5s 内
//!   强制为 primary，消除跨进程 IPC 延迟窗口内 primary 抖到别人身上的问题；
//!   粘性 primary 只在**当前类别**（播放 / 候选）内生效：有播放实例时不会
//!   被强行拉到暂停实例上；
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
    /// 内部标记：组内是否有播放中实例，供 SEEK 间隙兜底判断，不下发。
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

    // 粘性 primary：仅当该成员仍属于"当前类别"时才生效，避免把 primary
    // 拉回已暂停的实例（有播放时以播放实例为准），也避免无播放时把候选
    // 强行指为暂停的他人。
    if let Some(pid) = forced {
        if let Some(m) = group
            .iter()
            .copied()
            .find(|m| m.pid == pid && m.state.idle != Some(true))
        {
            let eligible = if has_playing {
                m.state.playing()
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

    // 有播放实例：以"最后操作过的播放实例"为准（last_action 主导，
    // seeking 仅作同刻平局键）。
    let playing: Vec<&Member> = group.iter().filter(|m| m.state.playing()).copied().collect();
    if !playing.is_empty() {
        let primary = playing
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
            has_playing: true,
            primary_pid: primary.pid,
        };
    }

    // 全暂停/空闲：以"最后操作过的实例"为准；SEEK 中的实例即便 pos
    // 暂不可用也不排除。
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
    /// desktop → 最近一次真实采样的 (progress, 时间戳)
    last_good: HashMap<String, (f64, Instant)>,
    staleness: Duration,
    /// desktop → (粘性 primary pid, 记录时刻, 记录时的 last_action)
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
        let has_playing = group.iter().any(|m| m.state.playing());

        // 1) 在"当前类别"里找出用户最近操作过的成员：
        //    - 有播放实例时，只在播放实例里选（"最后操作的播放实例"）；
        //    - 全部暂停时，在非 idle 候选里选（"最后操作的实例"）。
        let op = if has_playing {
            group
                .iter()
                .copied()
                .filter(|m| m.state.playing() && m.last_action_ms > 0)
                .max_by_key(|m| (m.last_action_ms, m.pid))
        } else {
            group
                .iter()
                .copied()
                .filter(|m| m.last_action_ms > 0 && m.state.idle != Some(true))
                .max_by_key(|m| (m.last_action_ms, m.pid))
        };

        // 2) 更新粘性：出现新操作者（换了 pid 或 last_action 更大）则重新计时
        if let Some(o) = op {
            let update = match self.sticky.get(desktop) {
                None => true,
                Some((pid, _, la)) => *pid != o.pid || o.last_action_ms > *la,
            };
            if update {
                self.sticky
                    .insert(desktop.to_string(), (o.pid, Instant::now(), o.last_action_ms));
            }
        }

        // 3) 粘性有效期内强制该成员为 primary；aggregate_with_primary 会再次
        //    校验其是否仍属于当前类别（播放/候选），避免跨类别强制。
        let forced = self
            .sticky
            .get(desktop)
            .and_then(|(pid, ts, _)| if ts.elapsed() < self.sticky_dur { Some(*pid) } else { None });

        // 4) 聚合 + SEEK 间隙兜底
        let u = aggregate_with_primary(group, forced);
        self.apply_fallback(desktop, u)
    }

    /// 有播放中实例但 ratio 采不到（SEEK 间隙）→ 用上次有效值兜底。
    /// 仅真实采样成功才刷新时间戳；兜底不刷新，否则 staleness 永不生效。
    pub fn apply_fallback(&mut self, desktop: &str, mut u: LauncherUpdate) -> LauncherUpdate {
        let real_valid = u.progress_visible;

        if u.has_playing && !real_valid {
            match self.last_good.get(desktop) {
                Some((p, ts)) if ts.elapsed() < self.staleness => {
                    u.progress = *p;
                    u.progress_visible = true;
                }
                Some(_) => {
                    self.last_good.remove(desktop);
                }
                None => {}
            }
        }
        if real_valid {
            self.last_good
                .insert(desktop.to_string(), (u.progress, Instant::now()));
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

    #[test]
    fn playing_primary_is_most_recently_started() {
        let mut a = member(1, false, 10.0, 100.0, 5);
        a.last_action_ms = 5;
        let mut b = member(2, false, 50.0, 100.0, 9);
        b.last_action_ms = 9;
        let u = aggregate(&[&a, &b]);
        assert!(u.has_playing);
        assert!((u.progress - 0.5).abs() < 1e-9);
        assert_eq!(u.primary_pid, 2);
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
        let _ = agg.apply_fallback("x.desktop", lu(0.42, true, true));
        let out = agg.apply_fallback("x.desktop", lu(0.0, false, true));
        assert!(out.progress_visible);
        assert!((out.progress - 0.42).abs() < 1e-9);
    }

    #[test]
    fn fallback_expires_after_staleness() {
        let mut agg = Aggregator::new();
        agg.staleness = Duration::ZERO;
        let _ = agg.apply_fallback("x.desktop", lu(0.42, true, true));
        let out = agg.apply_fallback("x.desktop", lu(0.0, false, true));
        assert!(!out.progress_visible);
    }

    #[test]
    fn fallback_not_applied_when_no_playing() {
        let mut agg = Aggregator::new();
        let _ = agg.apply_fallback("x.desktop", lu(0.42, true, true));
        let out = agg.apply_fallback("x.desktop", lu(0.0, false, false));
        assert!(!out.progress_visible);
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
}