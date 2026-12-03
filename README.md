# mpv-launcher-entry

MPV C 插件（Rust 实现）：把播放进度上报给桌面 launcher（Unity LauncherEntry 协议，
兼容 GNOME Dash-to-Dock、Plank 等监听 `com.canonical.Unity.LauncherEntry.Update`
信号的 dock）。支持多 mpv 实例状态共享与自动 leader 选举。

## 特性

- **LauncherEntry 上报**：向 Session Bus 广播 `com.canonical.Unity.LauncherEntry.Update`
  信号，属性含 `progress` / `progress-visible`（不携带 count/count-visible）。
- **上报节流**：两次信号至少间隔 500ms；纯进度变化需 ≥1% 才上报
  （1% 门槛只约束纯进度微变；primary 实例切换不受任何节流限制、立即下发，
  其余离散变化最多延迟一个节流窗口）。
- **多实例协同**：各 mpv 实例通过 UDS（`$XDG_RUNTIME_DIR/mpv-le/`）共享状态，
  只有 LEADER 聚合并发信号；`XDG_RUNTIME_DIR` 不可用时回退 `/tmp/mpv-le-<uid>/`
  （0700，按 UID 隔离）。
- **LEADER 制度**（判序键 `(启动时间, pid)` 升序 —— 谁先来谁主持）：
  - **禅让**：leader 干净退出（mpv quit）时，先写交接快照、unlink socket、
    再把完整成员表单发给资历最老的存活继任者；继任立即接管，进度上报零中断。
  - **再选举**：leader 崩溃（如 `kill -9`）后，follower 在心跳超时（≤4s）内
    通过 flock 串行化的候选流程重新选举，租约 + 唯一 socket 双重防脑裂。
- **聚合规则**：
  - 有实例在播放 → 进度取 primary，判据为 `(last_action_ms, seeking,
    playing_since_ms, pid)` 降序 —— "用户最后操作过的正在播放实例"
    （SEEK 开始/完成、暂停→播放、播放→暂停、切歌都会刷新 last_action_ms；
    seeking 仅作同刻平局键）；
  - 全部暂停 → primary = 非 idle 候选中 `last_action_ms` 最大者（即最后
    操作过的实例），只要有合法 progress（pos + duration）`progress-visible`
    保持 true；
  - 全部空闲 → 隐藏进度；
  - **粘性 primary**：最后操作过的实例在 1.5s 内强制为 primary，且不会跨
    类别强制（有播放时粘性不落到已暂停实例上）；
  - **seek 活跃窗口（主动适配 SEEK）**：`seeking` 每次活动都会续期一个短窗口
    （默认 600ms）。拖拽/连点时 `seeking` 会在 true/false 间快速翻转，窗口用来
    桥接这些空隙——即使此刻 `seeking==false`，正在被操作的实例仍保持 primary
    可当选，不会在空隙里掉主、进度回落到其他实例；窗口过期后自动恢复常规规则。
  - **SEEK 间隙兜底（安全网）**：本地会保留 `time-pos`/`duration`，正常 SEEK
    不会丢失进度；仅当比例确实短暂不可用时，才用该实例上次有效值顶住（≤3s）。
- **按 desktop 分组**：成员可各自声明不同的 desktop 文件名，分组独立上报。

## 安装

```bash
mkdir -p ~/.config/mpv/scripts
cp launcher_entry.so ~/.config/mpv/scripts/
```

重启 mpv 即生效。验证信号（需要 Session Bus）：

```bash
dbus-monitor "type='signal',interface='com.canonical.Unity.LauncherEntry',member='Update'"
```

## 配置（script-opts）

在 `script-opts` 目录创建 `launcher_entry.conf`（本目录附带样例）：

```ini
# ~/.config/mpv/script-opts/launcher_entry.conf
desktop=mpv.desktop
```

| 键 | 默认值 | 说明 |
|----|--------|------|
| `desktop` | `mpv.desktop` | 上报目标的 desktop 文件名（launcher 需已固定该应用图标） |

也可用命令行覆盖（优先级更高，与 mpv 惯例一致）：

```bash
mpv --script-opts=launcher_entry-desktop=celluloid.desktop video.mkv
```

## 运行时布局

```
$XDG_RUNTIME_DIR/mpv-le/          # 回退：/tmp/mpv-le-<uid>/（0700）
├── hub.sock        # LEADER 持有的唯一 socket（hub–spoke 拓扑）
└── registry.lock   # flock 串行化：租约 / 候选 / 禅让快照
```

## 从源码构建

```bash
make dist    # 等价于 cargo build --release 后复制到 dist/launcher_entry.so
cp dist/launcher_entry.so ~/.config/mpv/scripts/launcher_entry.so
# 或一步到位：
make install # 目标已存在时会询问是否覆盖（非交互环境下会拒绝覆盖并报错）
```

其他日常指令：`make build`（debug 构建）、`make test`（单元测试）、
`make itest`（多实例集成测试）、`make mock`（启动 le-mock）、`make clean`。

依赖：仅 Rust 稳定工具链（zbus 为纯 Rust 实现，无需 libdbus）。

**mpv 常量探测**：`build.rs` 在构建期按以下顺序探测 `mpv/client.h` 并解析
`MPV_EVENT_*` / `MPV_FORMAT_*` 枚举值（防止手抄漂移）：
1. 环境变量 `MPV_CLIENT_H`（显式指定 client.h 路径）；
2. `pkg-config --variable=includedir mpv`；
3. `pkg-config --cflags mpv` 的 -I 目录；
4. `/usr/include`、`/usr/local/include`。
未找到头文件时回退到与上游核对过的固定值（`MPV_EVENT_PROPERTY_CHANGE = 22`
等）——已安装 mpv 的机器构建时会自动采用真实头文件值。

mpv client.h 绑定为手写子集，构建期无需安装 mpv 也可编译。

## 无 mpv 环境联调

`le-mock` 模拟 mpv 实例（进度每秒 +1，stdin：`q` 模拟退出、`p` 切换暂停、
`s` 模拟 SEEK）：

```bash
bash tests/itest.sh all   # 覆盖禅让（handoff）与 kill -9 再选举（kill9）两种场景
```

## 安全边界（UNSAFE / SAFE 隔离）

- `src/ffi/`：唯一允许 `unsafe` 的模块（手写 client.h 绑定、事件泵、
  `mpv_open_cplugin` 入口）；`mpv_handle*` 永不离开该模块。
- `src/core/`：模块级 `#[forbid(unsafe_code)]` 强制 100% safe Rust
  （状态机、IPC、选举、聚合、DBus）。
- 两个世界只通过 `std::sync::mpsc` 传递 owned 数据。
- 插件线程全部 `catch_unwind`，panic 不会击穿到 mpv。
- `mpv_open_cplugin` 遵循 mpv 官方生命周期契约：阻塞至收到 `MPV_EVENT_SHUTDOWN`
  并完成收尾后才返回（返回即被 mpv 销毁 handle）。

## 故障排查

- 设置 `LE_DEBUG=1` 环境变量查看插件调试日志（stderr）。
- 桌面上看不到进度：确认 launcher 支持 LauncherEntry 协议且对应应用图标已固定；
  确认 `desktop=` 与实际 desktop 文件名一致。
- 多实例只有一个上报：这是设计行为（仅 LEADER 发信号）。
- 日志出现 `bind_hub failed ... path must be shorter than SUN_LEN`：Unix domain
  socket 路径超过 108 字节（`mpv-le/hub.sock` 前的基目录须 ≤99 字符）。通常是
  `XDG_RUNTIME_DIR` 本身路径过深所致；用更浅的运行时目录即可。
