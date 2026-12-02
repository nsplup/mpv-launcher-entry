#!/bin/bash
# 集成测试入口：dbus-run-session + 双 le-mock 实例
set -u
D="$(cd "$(dirname "$0")" && pwd)"
WS="$(cd "$D/.." && pwd)"            # 项目根

# UDS bind 受 sun_path（108 字节）限制：mpv-le/hub.sock 的基目录路径必须足够短。
# 项目根路径过深时回退到系统临时目录（路径短且确定存在）。
TMP="$WS/tmp/le-itest"
if [ "${#TMP}" -gt 80 ]; then
    TMP="$(mktemp -d "${TMPDIR:-/tmp}/le-itest.XXXXXX")"
    # 仅在 Ctrl-C / 终止时清理；正常结束后保留日志便于排查
    trap 'rm -rf "$TMP"' INT TERM
fi

BIN="$WS/target/release/le-mock"
XDG="$TMP/xdgr"

if [ ! -x "$BIN" ]; then
    echo "error: $BIN 不存在，请先执行 cargo build --release（或 make release）" >&2
    exit 1
fi

rm -rf "$TMP"; mkdir -p "$XDG"
export LE_TMP="$TMP" LE_BIN="$BIN" LE_XDG="$XDG" LE_DEBUG=1
chmod +x "$D/itest_inner.sh"

case "${1:-all}" in
  handoff) dbus-run-session -- bash "$D/itest_inner.sh" handoff ;;
  kill9)   dbus-run-session -- bash "$D/itest_inner.sh" kill9 ;;
  all)     dbus-run-session -- bash "$D/itest_inner.sh" handoff
           dbus-run-session -- bash "$D/itest_inner.sh" kill9 ;;
  *)       echo "用法: $0 [all|handoff|kill9]" >&2; exit 1 ;;
esac
echo "exit=$?"
