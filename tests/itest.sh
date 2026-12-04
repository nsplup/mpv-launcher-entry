#!/bin/bash
# 集成测试入口：dbus-run-session + 双 le-mock 实例
#
# 用法：tests/itest.sh [all|handoff|kill9]
# 依赖：cargo build --release 产出的 target/release/le-mock、dbus-run-session、dbus-monitor
# 退出码：任一场景断言失败即非 0（可直接用于 CI）。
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

fail() { echo "error: $*" >&2; exit 1; }

[ -x "$BIN" ] || fail "$BIN 不存在，请先执行 cargo build --release（或 make release）"
command -v dbus-run-session >/dev/null 2>&1 || fail "缺少 dbus-run-session（请安装 dbus 包）"
command -v dbus-monitor >/dev/null 2>&1 || fail "缺少 dbus-monitor（请安装 dbus 包）"

rm -rf "$TMP"; mkdir -p "$XDG"
export LE_TMP="$TMP" LE_BIN="$BIN" LE_XDG="$XDG" LE_DEBUG=1
chmod +x "$D/itest_inner.sh"

run_inner() {
    dbus-run-session -- bash "$D/itest_inner.sh" "$1"
}

rc=0
case "${1:-all}" in
  handoff) run_inner handoff || rc=1 ;;
  kill9)   run_inner kill9   || rc=1 ;;
  all)     run_inner handoff || rc=1
           run_inner kill9   || rc=1 ;;
  *)       echo "用法: $0 [all|handoff|kill9]" >&2; exit 2 ;;
esac
echo "exit=$rc"
exit $rc
