//! 播放器状态与成员模型（可序列化，用于 IPC 与快照）。

use serde::{Deserialize, Serialize};

/// 单个 mpv 实例的播放状态。所有字段均为 Option：未知/不可用时为 None。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayerState {
    pub paused: Option<bool>,
    pub pos: Option<f64>,
    pub duration: Option<f64>,
    pub idle: Option<bool>,
    /// SEEK 期间为 Some(true)（mpv `seeking` 属性）。仅用于变更检测，
    /// 不参与 primary 选取（primary 由事件驱动仲裁决定）。
    #[serde(default)]
    pub seeking: Option<bool>,
    /// 窗口是否有输入焦点（mpv `focused` 属性）。**仅用于兜底排序**，
    /// 不触发 primary 切换（焦点事件太嘈杂）。
    #[serde(default)]
    pub focused: bool,
    /// 是否处于全屏（mpv `fullscreen` 属性）。进入全屏是夺权事件，
    /// 退出全屏仅刷新 last_action，不夺权。
    #[serde(default)]
    pub fullscreen: bool,
}

impl PlayerState {
    /// 是否"正在播放"：非空闲、非暂停。
    /// 注意：pos 的有效性交给 ratio() 单独判定，此处不要求 pos 存在。
    /// `paused == None` 视作未暂停（mpv 偶发 pause 事件 data 缺失）。
    pub fn playing(&self) -> bool {
        self.idle != Some(true) && self.paused != Some(true)
    }
}

/// UDS 成员表中的一员（含本实例自身）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub pid: u32,
    /// 插件加载时刻（epoch ms），作为"资历"（最早启动者优先）的判序键。
    pub start_ms: u64,
    /// 该实例声明的 desktop 文件名（script-opts 配置）。
    pub desktop: String,
    pub state: PlayerState,
    /// 最近一次"开始播放"的时刻；暂停时为 None。
    pub playing_since_ms: Option<u64>,
    /// leader 维护的存活时间戳（epoch ms）。
    pub last_seen_ms: u64,
    /// 用户最近一次操作时刻（SEEK / resume / 切歌 / 全屏切换 / 暂停）。
    /// 兜底排序的 tie-breaker，不再作为 primary 选取的首要判据。
    #[serde(default)]
    pub last_action_ms: u64,
}