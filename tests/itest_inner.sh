#!/bin/bash
# 多实例集成测试（在 dbus-run-session 的独立 Session Bus 内执行）
# 模式：handoff（禅让） / kill9（leader 被 kill -9 后再选举）
#
# 断言依据 dbus-monitor 抓到的 LauncherEntry.Update 信号：
#   - 信号 path 形如 /com/canonical/unity/launcherentry/<leader pid>，
#     由此可判断"谁在发信号"，验证只有 leader 上报以及禅让/再选举后新 leader 接管；
#   - 进度属性 progress-visible 在"全部暂停"阶段必须保持 true，且全程不得出现 false。
set -u
MODE="${1:-handoff}"
TMP="$LE_TMP"; BIN="$LE_BIN"; export XDG_RUNTIME_DIR="$LE_XDG"
MON_LOG="$TMP/mon.log"

fail() { echo "ASSERT FAIL [$MODE]: $*" >&2; exit 1; }

# 某实例（pid）是否发过 Update 信号
assert_updates_from() {
    grep -q "path=/com/canonical/unity/launcherentry/$1;" "$MON_LOG" \
        || fail "期望 pid=$1 发出 Update 信号，但未找到"
}
assert_no_updates_from() {
    if grep -q "path=/com/canonical/unity/launcherentry/$1;" "$MON_LOG"; then
        fail "pid=$1 不应发出 Update 信号（只有 leader 才能上报）"
    fi
}
# progress-visible 属性出现次数 / 最近一次的取值（"boolean true" / "boolean false"）
count_visible() { grep -c '"progress-visible"' "$MON_LOG" 2>/dev/null || true; }
last_visible_value() {
    # dbus-monitor 把 variant 值输出在键的下一行
    grep -A1 '"progress-visible"' "$MON_LOG" | grep -o 'boolean [a-z]*' | tail -n1
}

echo "=== inner test start, mode=$MODE, XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR ==="
# 运行时目录是 $XDG_RUNTIME_DIR/mpv-le/（见 src/core/election.rs base_dir()）
rm -f "$XDG_RUNTIME_DIR/mpv-le/hub.sock" "$XDG_RUNTIME_DIR/mpv-le/registry.lock"
# all 模式下 inner 会被跑两轮（handoff/kill9），先清掉上一轮的 fifo
rm -f "$TMP/a.in" "$TMP/b.in"
mkfifo "$TMP/a.in" "$TMP/b.in"

A=""; B=""; MON=""
cleanup() {
    [ -n "$A" ] && kill "$A" 2>/dev/null
    [ -n "$B" ] && kill "$B" 2>/dev/null
    [ -n "$MON" ] && kill "$MON" 2>/dev/null
    wait 2>/dev/null
}
trap cleanup EXIT

stdbuf -oL dbus-monitor > "$MON_LOG" 2>&1 &
MON=$!

exec 9<>"$TMP/a.in"; exec 8<>"$TMP/b.in"

"$BIN" --desktop=media.desktop < "$TMP/a.in" > "$TMP/a.log" 2>&1 &
A=$!
sleep 2
"$BIN" --desktop=media.desktop < "$TMP/b.in" > "$TMP/b.log" 2>&1 &
B=$!
sleep 3

# --- 阶段 1：A 是 leader，B 是 follower；进度可见 ---
# 注意：leader 刚启动、duration/time-pos 尚未知时会先上报一次 visible=false，
# 随后立即变为 true，所以这里只断言"最近一次为 true"。
assert_updates_from "$A"
assert_no_updates_from "$B"
[ "$(last_visible_value)" = "boolean true" ] || fail "初始播放阶段 progress-visible 应为 true"
N1="$(count_visible)"

echo "--- 暂停 A、B（全部暂停 → progress-visible 应保持 true）---"
echo p >&9; echo p >&8
sleep 3
# 全部暂停时进度不变，leader 不一定产生新信号；关键是不能把进度隐藏掉
[ "$(last_visible_value)" = "boolean true" ] || fail "全部暂停后 progress-visible 不应变为 false"
echo "    (暂停期间新增 Update 数: $(( $(count_visible) - N1 )))"

if [ "$MODE" = "handoff" ]; then
    echo "--- A 优雅退出（禅让给 B）---"
    echo q >&9
    sleep 4
    assert_updates_from "$B"
    grep -q "handing off to pid=$B\|received HANDOFF" "$TMP/a.log" "$TMP/b.log" \
        || fail "日志中未见禅让（handing off / received HANDOFF）"
    echo "--- B 退出 ---"
    echo q >&8
    sleep 2
    # 最后一个实例退出后应补发一次隐藏信号，避免 launcher 残留进度
    [ "$(last_visible_value)" = "boolean false" ] \
        || fail "所有实例退出后最后一次 progress-visible 应为 false（隐藏进度）"
else
    echo "--- kill -9 A（再选举）---"
    kill -9 $A 2>/dev/null
    A=""
    exec 9>&- 2>/dev/null
    sleep 7
    assert_updates_from "$B"
    echo "--- B 退出 ---"
    echo q >&8
    sleep 2
fi

kill $MON 2>/dev/null; MON=""
wait 2>/dev/null
echo "=== inner test end (all assertions passed) ==="
