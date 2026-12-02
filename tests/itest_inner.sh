#!/bin/bash
# 多实例集成测试（在 dbus-run-session 的独立 Session Bus 内执行）
# 模式：handoff（禅让） / kill9（leader 被 kill -9 后再选举）
set -u
MODE="${1:-handoff}"
TMP="$LE_TMP"; BIN="$LE_BIN"; export XDG_RUNTIME_DIR="$LE_XDG"

echo "=== inner test start, mode=$MODE, XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR ==="
# 运行时目录是 $XDG_RUNTIME_DIR/mpv-le/（见 src/core/election.rs base_dir()）
rm -f "$XDG_RUNTIME_DIR/mpv-le/hub.sock" "$XDG_RUNTIME_DIR/mpv-le/registry.lock"
# all 模式下 inner 会被跑两轮（handoff/kill9），先清掉上一轮的 fifo
rm -f "$TMP/a.in" "$TMP/b.in"
mkfifo "$TMP/a.in" "$TMP/b.in"

stdbuf -oL dbus-monitor > "$TMP/mon.log" 2>&1 &
MON=$!

exec 9<>"$TMP/a.in"; exec 8<>"$TMP/b.in"

"$BIN" --desktop=media.desktop < "$TMP/a.in" > "$TMP/a.log" 2>&1 &
A=$!
sleep 2
"$BIN" --desktop=media.desktop < "$TMP/b.in" > "$TMP/b.log" 2>&1 &
B=$!
sleep 3

echo "--- 暂停 A、B（全部暂停 → progress-visible 应保持 true）---"
echo p >&9; echo p >&8
sleep 3

if [ "$MODE" = "handoff" ]; then
    echo "--- A 优雅退出（禅让给 B）---"
    echo q >&9
    sleep 4
    echo "--- B 退出 ---"
    echo q >&8
    sleep 2
else
    echo "--- kill -9 A（再选举）---"
    kill -9 $A 2>/dev/null
    exec 9>&- 2>/dev/null
    sleep 7
    echo "--- B 退出 ---"
    echo q >&8
    sleep 2
fi

kill $MON 2>/dev/null
wait 2>/dev/null
echo "=== inner test end ==="
