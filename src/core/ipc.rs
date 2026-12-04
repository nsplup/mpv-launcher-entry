//! UDS IPC 协议：长度前缀 + serde_json 帧。
//!
//! 拓扑：Hub–Spoke。LEADER 持有唯一的 hub.sock；所有 follower 连接它，
//! 上报自身状态并接收成员表心跳。禅让时 leader 通过继任者的专属连接单发 Handoff。

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::player::{Member, PlayerState};

pub const MAX_FRAME: usize = 1 << 20; // 1 MiB 上限，防御异常数据

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Wire {
    /// follower → leader：入会自我介绍。
    Hello { pid: u32, start_ms: u64, desktop: String },
    /// follower → leader：本地播放状态变化。
    State {
        state: PlayerState,
        playing_since_ms: Option<u64>,
        /// 用户最近操作时刻。以下操作都会刷新：SEEK 开始与结束、暂停、恢复播放、
        /// 切歌（FileLoaded）、全屏切换、Duration 变化（与 `player::Member` 注释一致）。
        last_action_ms: u64,
        /// 自上次 State 以来是否发生过夺权事件
        /// （FileLoaded / Paused(false) / Seeking(true) / Fullscreen(true)）。
        /// 为 true 时 leader 将 primary 锁定到该 pid。
        #[serde(default)]
        intent: bool,
    },
    /// leader → 全员：成员表心跳（禅让/再选举的依据）。
    Members { members: Vec<Member> },
    Ping { ts_ms: u64 },
    Pong { ts_ms: u64 },
    /// leader → 继任者：禅让（含完整成员表快照）。leader 已先 unlink hub.sock。
    Handoff { members: Vec<Member> },
    HandoffAck,
    /// 主动退会。
    Goodbye { pid: u32 },
}

/// 带写超时，防止对端停止读取时 `write_all` 永久阻塞 leader 线程。
pub const WRITE_TIMEOUT: Duration = Duration::from_millis(200);

/// 带 per-connection 接收缓冲的流连接，支持非阻塞式轮询。
pub struct FramedConn {
    stream: UnixStream,
    buf: Vec<u8>,
    /// 连接建立时刻，供 leader 侧对待握手连接做超时剔除。
    since: Instant,
}

impl FramedConn {
    pub fn new(stream: UnixStream) -> Self {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        // 对端长期不读取时 write 会灌满 UDS 缓冲区并阻塞；没有写超时会让
        // leader 的 broadcast 卡死，进而拖垮所有实例的上报。
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        FramedConn { stream, buf: Vec::new(), since: Instant::now() }
    }

    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// 连接建立至今的时长。
    pub fn age(&self) -> Duration {
        self.since.elapsed()
    }

    pub fn send(&mut self, msg: &Wire) -> std::io::Result<()> {
        let body = serde_json::to_vec(msg)?;
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.stream.write_all(&frame)?;
        Ok(())
    }

    /// 尽力读取一条完整消息。
    /// - `Ok(Some(msg))`：收到一条；
    /// - `Ok(None)`：暂时没有新数据；
    /// - `Err`：连接已断（EOF）或不可恢复错误。
    pub fn poll(&mut self) -> std::io::Result<Option<Wire>> {
        loop {
            if self.buf.len() >= 4 {
                let n = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
                    as usize;
                if n > MAX_FRAME {
                    return Err(std::io::Error::new(ErrorKind::InvalidData, "frame too large"));
                }
                if self.buf.len() >= 4 + n {
                    let body: Vec<u8> = self.buf.drain(..4 + n).collect();
                    let msg: Wire = serde_json::from_slice(&body[4..])?;
                    return Ok(Some(msg));
                }
            }
            let mut tmp = [0u8; 4096];
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(k) => self.buf.extend_from_slice(&tmp[..k]),
                Err(ref e)
                    if e.kind() == ErrorKind::WouldBlock
                        || e.kind() == ErrorKind::TimedOut
                        || e.kind() == ErrorKind::Interrupted =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut tx = FramedConn::new(a);
        let mut rx = FramedConn::new(b);
        tx.send(&Wire::Ping { ts_ms: 42 }).unwrap();
        let msg = rx.poll().unwrap().unwrap();
        assert!(matches!(msg, Wire::Ping { ts_ms: 42 }));
    }

    #[test]
    fn eof_detected() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut rx = FramedConn::new(b);
        drop(a);
        // 对端关闭后应报错（EOF）
        std::thread::sleep(Duration::from_millis(30));
        assert!(rx.poll().is_err());
    }
}
