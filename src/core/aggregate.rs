//! 多实例状态聚合 → LauncherEntry 属性。
//!
//! 规则（已与需求方确认）：
//! - 按 desktop 文件名分组，每组独立上报一条信号；
//! - 组内**有实例在播放**：进度取「最近开始播放」的实例（用户刚点的那个），
//!   count = 正在播放的实例数，count-visible = true；
//! - 组内**全部暂停/空闲**：只要有合法 progress 值（pos + duration），progress-visible
//!   依旧保持 true（进度条保留），count-visible = false；
//! - 无合法 progress（如空闲）时 progress-visible = false。

use super::player::Member;

#[derive(Debug, Clone, PartialEq)]
pub struct LauncherUpdate {
    pub progress: f64,
    pub progress_visible: bool,
    pub count: i64,
    pub count_visible: bool,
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

/// 聚合一组（同 desktop）成员。传入的切片即同组成员。
pub fn aggregate(group: &[&Member]) -> LauncherUpdate {
    let playing: Vec<&Member> = group.iter().filter(|m| m.state.playing()).copied().collect();

    if !playing.is_empty() {
        // 最近开始播放者优先
        let primary = playing
            .iter()
            .copied()
            .max_by_key(|m| m.playing_since_ms.unwrap_or(0))
            .unwrap();
        let prog = ratio(primary);
        let count = playing.len() as i64;
        return LauncherUpdate {
            progress: prog.unwrap_or(0.0),
            progress_visible: prog.is_some(),
            count,
            count_visible: true,
        };
    }

    // 全部暂停/空闲：保留最近活跃成员的进度（若有）
    let candidate = group
        .iter()
        .filter(|m| m.state.pos.is_some() && m.state.idle != Some(true))
        .copied()
        .max_by_key(|m| m.last_seen_ms);
    let prog = candidate.as_ref().and_then(|m| ratio(m));
    LauncherUpdate {
        progress: prog.unwrap_or(0.0),
        progress_visible: prog.is_some(),
        count: 0,
        count_visible: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::player::PlayerState;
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
            },
            playing_since_ms: Some(since),
            last_seen_ms: now(),
        }
    }

    #[test]
    fn playing_primary_is_most_recently_started() {
        let a = member(1, false, 10.0, 100.0, 5);
        let mut b = member(2, false, 50.0, 100.0, 9);
        b.playing_since_ms = Some(9);
        let u = aggregate(&[&a, &b]);
        assert_eq!(u.count, 2);
        assert!(u.count_visible);
        assert!(u.progress_visible);
        assert!((u.progress - 0.5).abs() < 1e-9); // b（更晚开播）胜出
    }

    #[test]
    fn all_paused_keeps_progress_visible() {
        let a = member(1, true, 30.0, 100.0, 5);
        let u = aggregate(&[&a]);
        assert_eq!(u.count, 0);
        assert!(!u.count_visible);
        assert!(u.progress_visible); // 需求确认：合法 progress 依旧可见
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
        assert!(!u.count_visible);
    }

    #[test]
    fn zero_duration_is_not_valid_progress() {
        let a = member(1, true, 10.0, 0.0, 5);
        let u = aggregate(&[&a]);
        assert!(!u.progress_visible);
    }
}
