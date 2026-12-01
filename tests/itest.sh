#!/bin/bash
# 集成测试入口：dbus-run-session + 双 le-mock 实例
set -u
D="$(cd "$(dirname "$0")" && pwd)"
WS="$(cd "$D/../../.." && pwd)"      # 会话工作区根
TMP="$WS/tmp/le-itest"
BIN="$D/target/release/le-mock"
XDG="$TMP/xdgr"

rm -rf "$TMP"; mkdir -p "$XDG"
export LE_TMP="$TMP" LE_BIN="$BIN" LE_XDG="$XDG" LE_DEBUG=1
chmod +x "$D/itest_inner.sh"

case "${1:-all}" in
  handoff) dbus-run-session -- bash "$D/itest_inner.sh" handoff ;;
  kill9)   dbus-run-session -- bash "$D/itest_inner.sh" kill9 ;;
  all)     dbus-run-session -- bash "$D/itest_inner.sh" handoff
           dbus-run-session -- bash "$D/itest_inner.sh" kill9 ;;
esac
echo "exit=$?"
