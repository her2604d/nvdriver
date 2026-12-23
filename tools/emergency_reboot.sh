#!/bin/sh
# Emergency restart for when the original nvidia driver has oopsed or its opens hang.
#
# A normal `reboot` goes through systemd, which froze on 2026-11-19 while stopping a session that
# held processes stuck in the crashed driver; the machine then needed a hard power cycle. This
# script uses the kernel's sysrq path instead: sync, remount read-only, restart. It does not run
# systemd's shutdown or the driver's shutdown hooks.
#
#   sudo sh tools/emergency_reboot.sh --capture   save task stacks to reports/, do not restart
#   sudo sh tools/emergency_reboot.sh --confirm   capture, then restart the machine immediately
#
# Run it from a root shell that is already open. It is for a person to run; agents must not.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
MODE=${1:-}
if [ "$(id -u)" != 0 ]; then echo "run with sudo" >&2; exit 2; fi
case "$MODE" in
  --capture|--confirm) ;;
  *) echo "usage: sudo sh tools/emergency_reboot.sh --capture | --confirm" >&2; exit 2 ;;
esac

OUT="$ROOT/reports/emergency-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$OUT" 2>/dev/null || OUT=/var/tmp
{
  echo "tainted: $(cat /proc/sys/kernel/tainted)"
  echo "uptime: $(cat /proc/uptime)"
  echo "--- tasks in uninterruptible sleep"
  # /proc only: ps can block on a stuck process's memory map.
  for s in /proc/[0-9]*/stat; do
    read -r line < "$s" 2>/dev/null || continue
    case "$line" in *") D "*) echo "$line" | cut -c1-80 ;; esac
  done
  echo "--- PID 1 kernel stack"
  cat /proc/1/stack 2>&1
} > "$OUT/state.txt" 2>&1
# Ask the kernel to log every task's stack and all blocked tasks, then keep the log.
# Temporarily enable all sysrq functions if kernel.sysrq restricts w/t (e.g. default 176 or 0).
ORIG_SYSRQ=""
if ! ORIG_SYSRQ=$(cat /proc/sys/kernel/sysrq 2>/dev/null); then
  ORIG_SYSRQ=""
fi
SYSRQ_MODIFIED=0
restore_sysrq() {
  if [ "$SYSRQ_MODIFIED" = 1 ] && [ -n "$ORIG_SYSRQ" ]; then
    echo "$ORIG_SYSRQ" > /proc/sys/kernel/sysrq 2>/dev/null || true
    SYSRQ_MODIFIED=0
  fi
}
countdown_pid=
cleanup() {
  if [ -n "$countdown_pid" ]; then
    kill "$countdown_pid" 2>/dev/null || true
    wait "$countdown_pid" 2>/dev/null || true
  fi
  restore_sysrq
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

if [ -n "$ORIG_SYSRQ" ]; then
  SYSRQ_MODIFIED=1
  echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
fi
echo w > /proc/sysrq-trigger 2>/dev/null || true
echo t > /proc/sysrq-trigger 2>/dev/null || true
dmesg > "$OUT/dmesg.txt" 2>&1
restore_sysrq
echo "evidence written to $OUT"

if [ "$MODE" = "--capture" ]; then
  exit 0
fi

# wait is interruptible even if the terminal signal misses the sleep process.
sleep 5 &
countdown_pid=$!
echo "restarting through sysrq in 5 seconds (Ctrl-C to abort)"
wait "$countdown_pid" || exit 1
countdown_pid=
if [ -n "$ORIG_SYSRQ" ]; then
  SYSRQ_MODIFIED=1
  echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
fi
echo s > /proc/sysrq-trigger   # sync
sleep 5
echo u > /proc/sysrq-trigger   # remount read-only
sleep 5
echo b > /proc/sysrq-trigger   # restart now
# Not reached if the restart worked. Last resort: ask the BMC for a hard reset.
sleep 10
ipmitool chassis power reset
