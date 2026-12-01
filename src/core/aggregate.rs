//! 多实例状态聚合 → LauncherEntry 属性。
//!
//! 规则：
//! - 按 desktop 文件名分组，每组独立上报一条信号；
//! - 组内**有实例在播放**：进度取 primary —— 判据 `(last_action_ms,
//!   playing_since_ms, pid)` 降序（"用户最近操作过的那个"：SEEK 完成、
//!   暂停→播放、切歌都会刷新 last_action_ms）；
//! - 组内**全部暂停/空闲**：取"用户最近操作过"且仍有合法 pos 的候选；
//!   只要有合法 progress（pos + duration），progress-visible 保持 true；
//! - 无合法 progress（如空闲）时 progress-visible = false；
//! - SEEK 间隙 ratio 短暂不可用：由 [`Aggregator`] 用上次有效值兜底（≤3s），
//!   避免进度条闪没。
//!
//! 注意：Unity LauncherEntry 协议中只上报 `progress` / `progress-visible`
//! 两个属性（count/count-visible 不再上报）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::player::Member;

/// 仅含上报所需属性；`has_playing` 是内部标记（组内是否有播放中实例），
/// 供 Aggregator 判断 SEEK 间隙兜底，不下发。
#[derive(Debug, Clone, PartialEq)]
pub struct LauncherUpdate {
    pub progress: f64,
    pub progress_visible: bool,
    pub has_playing: bool,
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

/// 聚合一组（同 desktop）成员。纯函数，签名稳定。
pub fn aggregate(group: &[&Member]) -> LauncherUpdate {
    let playing: Vec<&Member> = group.iter().filter(|m| m.state.playing()).copied().collect();

    if !playing.is_empty() {
        // 主判据：最近用户操作；次判据：最近开播；tie-breaker：pid 保证确定性
        let primary = playing
            .iter()
            .copied()
            .max_by_key(|m| (m.last_action_ms, m.playing_since_ms.unwrap_or(0), m.pid))
            .unwrap();
        let prog = ratio(primary);
        return LauncherUpdate {
            progress: prog.unwrap_or(0.0),
            progress_visible: prog.is_some(),
            has_playing: true,
        };
    }

    // 全暂停/空闲：按"用户最近操作"选候选
    let candidate = group
        .iter()
        .filter(|m| m.state.pos.is_some() && m.state.idle != Some(true))
        .copied()
        .max_by_key(|m| (m.last_action_ms, m.last_seen_ms, m.pid));
    let prog = candidate.as_ref().and_then(|m| ratio(m));
    LauncherUpdate {
        progress: prog.unwrap_or(0.0),
        progress_visible: prog.is_some(),
        has_playing: false,
    }
}

/// 按成员各自的 desktop 分组聚合，返回每组一条更新。
pub fn aggregate_all(members: &[Member]) -> Vec<(String, LauncherUpdate)> {
    let mut desktops: Vec<String> = members.iter().map(|m| m.desktop.clone()).collect();
    desktops.sort();
    desktops.dedup();
    let mut out = Vec::with_capacity(desktops.len());
    for d in &desktops {
        let group: Vec<&Member> = members.iter().filter(|m| &m.desktop == d).collect();
        out.push((d.clone(), aggregate(&group)));
    }
    out
}

/// SEEK 间隙兜底：有播放中实例但 ratio 短暂采不到时，用上次有效值顶住。
///
/// 职责边界：只做兜底，不选 primary、不做去重。随 `LeaderState` 新建而重置，
/// leader 易主 / handoff 接管自动归零，不会把旧成员的进度套到新成员上。
pub struct Aggregator {
    /// desktop → 最近一次真实采样的 (progress, 时间戳)
    last_good: HashMap<String, (f64, Instant)>,
    staleness: Duration,
}

impl Aggregator {
    pub fn new() -> Self {
        Aggregator { last_good: HashMap::new(), staleness: Duration::from_secs(3) }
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
                    self.last_good.remove(desktop); // 过期自然清理
                }
                None => {}
            }
        }
        if real_valid {
            self.last_good.insert(desktop.to_string(), (u.progress, Instant::now()));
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

    #[test]
    fn playing_primary_is_most_recently_started() {
        let mut a = member(1, false, 10.0, 100.0, 5);
        a.last_action_ms = 5;
        let mut b = member(2, false, 50.0, 100.0, 9);
        b.last_action_ms = 9;
        let u = aggregate(&[&a, &b]);
        assert!(u.has_playing);
        assert!(u.progress_visible);
        assert!((u.progress - 0.5).abs() < 1e-9); // b（最近操作）胜出
    }

    #[test]
    fn seek_completion_wins_primary() {
        let mut a = member(1, false, 10.0, 100.0, 5);
        a.last_action_ms = 100;
        let mut b = member(2, false, 80.0, 100.0, 9);
        b.last_action_ms = 50;
        let u = aggregate(&[&a, &b]);
        // a 刚 SEEK 完，即使开播更早也应为 primary
        assert!((u.progress - 0.1).abs() < 1e-9);
    }

    #[test]
    fn all_paused_keeps_progress_visible() {
        let a = member(1, true, 30.0, 100.0, 5);
        let u = aggregate(&[&a]);
        assert!(!u.has_playing);
        assert!(u.progress_visible); // 需求确认：合法 progress 依旧可见
        assert!((u.progress - 0.3).abs() < 1e-9);
    }

    #[test]
    fn all_paused_candidate_uses_last_action() {
        let mut a = member(1, true, 30.0, 100.0, 5);
        a.last_action_ms = 100;
        let mut b = member(2, true, 70.0, 100.0, 9);
        b.last_action_ms = 50;
        let u = aggregate(&[&a, &b]);
        // a 最近操作过，即使 b 心跳更近
        assert!((u.progress - 0.3).abs() < 1e-9);
        assert!(u.progress_visible);
        assert!(!u.has_playing);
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
    fn zero_duration_is_not_valid_progress() {
        let a = member(1, true, 10.0, 0.0, 5);
        let u = aggregate(&[&a]);
        assert!(!u.progress_visible);
    }

    #[test]
    fn fallback_uses_last_good_during_seek_gap() {
        let mut agg = Aggregator::new();
        let good = LauncherUpdate { progress: 0.42, progress_visible: true, has_playing: true };
        let _ = agg.apply_fallback("x.desktop", good);
        let gap = LauncherUpdate { progress: 0.0, progress_visible: false, has_playing: true };
        let out = agg.apply_fallback("x.desktop", gap);
        assert!(out.progress_visible);
        assert!((out.progress - 0.42).abs() < 1e-9);
    }

    #[test]
    fn fallback_expires_after_staleness() {
        let mut agg = Aggregator::new();
        agg.staleness = Duration::ZERO;
        let good = LauncherUpdate { progress: 0.42, progress_visible: true, has_playing: true };
        let _ = agg.apply_fallback("x.desktop", good);
        let gap = LauncherUpdate { progress: 0.0, progress_visible: false, has_playing: true };
        let out = agg.apply_fallback("x.desktop", gap);
        assert!(!out.progress_visible); // 过期后不再兜底
    }

    #[test]
    fn fallback_not_applied_when_no_playing() {
        let mut agg = Aggregator::new();
        let good = LauncherUpdate { progress: 0.42, progress_visible: true, has_playing: true };
        let _ = agg.apply_fallback("x.desktop", good);
        // 全部空闲（无 playing、无 pos）→ 不兜底
        let gap = LauncherUpdate { progress: 0.0, progress_visible: false, has_playing: false };
        let out = agg.apply_fallback("x.desktop", gap);
        assert!(!out.progress_visible);
    }
}
