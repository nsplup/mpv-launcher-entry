//! 播放器状态与成员模型（可序列化，用于 IPC 与快照）。

use serde::{Deserialize, Serialize};

/// 单个 mpv 实例的播放状态。所有字段均为 Option：未知/不可用时为 None。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayerState {
    pub paused: Option<bool>,
    pub pos: Option<f64>,
    pub duration: Option<f64>,
    pub idle: Option<bool>,
}

impl PlayerState {
    /// 是否“正在播放”：非空闲、非暂停、且持有合法播放位置。
    pub fn playing(&self) -> bool {
        self.idle != Some(true) && self.paused == Some(false) && self.pos.is_some()
    }
}

/// UDS 成员表中的一员（含本实例自身）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub pid: u32,
    /// 插件加载时刻（epoch ms），作为“资历”（最早启动者优先）的判序键。
    pub start_ms: u64,
    /// 该实例声明的 desktop 文件名（script-opts 配置）。
    pub desktop: String,
    pub state: PlayerState,
    /// 最近一次“开始播放”的时刻；暂停时为 None。聚合时用于选“最近开始播放”的主实例。
    pub playing_since_ms: Option<u64>,
    /// leader 维护的存活时间戳（epoch ms）。
    pub last_seen_ms: u64,
}
