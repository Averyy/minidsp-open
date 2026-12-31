#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=tools/lib-board-auth.sh
source "$ROOT_DIR/tools/lib-board-auth.sh"

BOARD_URL=""
PASSWORD_FILE=""
RESTART_ANYWAY=0
RUN_DIR=""
SEEN_ON_USB_SEC=20
BACK_SEC=180

cleanup() {
  [[ -z "$RUN_DIR" ]] || rm -rf "$RUN_DIR"
}
trap cleanup EXIT

usage() {
  cat <<'EOF'
Get a MiniDSP that takes no commands going again, through the board it is
plugged into. Nothing has to be unplugged.

  tools/recover-minidsp.sh --board http://BOARD:5380
  tools/recover-minidsp.sh --board http://BOARD:5380 --password-file FILE
  tools/recover-minidsp.sh --board http://BOARD:5380 --restart

--restart also restarts a MiniDSP that answers, for example one that is silent.
A board that is busy (something plays, or a long operation runs) is left alone:
run this again when it is done.
MINIDSP_PASSWORD works in place of --password-file.
How it works: docs/ref-device-state-recovery.md
EOF
  exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --board) BOARD_URL="${2%/}"; shift 2 ;;
    --password-file) PASSWORD_FILE="$2"; shift 2 ;;
    --restart) RESTART_ANYWAY=1; shift ;;
    -h|--help) usage 0 ;;
    *) echo "unknown argument: $1" >&2; usage 1 >&2 ;;
  esac
done

[[ -n "$BOARD_URL" ]] || { echo "--board is required" >&2; usage 1 >&2; }

RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/minidsp-recover.XXXXXX")"
board_auth_setup "$PASSWORD_FILE" "$RUN_DIR"

ask() {
  local method="$1" path="$2" limit="$3"
  : >"$RUN_DIR/body"
  board_curl -s -X "$method" -o "$RUN_DIR/body" -w '%{http_code}' --max-time "$limit" \
    "$BOARD_URL$path" || true
}

fail() {
  echo "$1" >&2
  exit 1
}

report_answer() {
  echo "The MiniDSP answers: $(cat "$RUN_DIR/body")"
}

restart_answering() {
  echo "The MiniDSP answers. Restarting it, which takes about 20 seconds."
  local code
  code="$(ask POST /devices/0/reboot 120)"
  [[ "$code" == 200 ]] || fail "The restart failed ($code): $(cat "$RUN_DIR/body")"
  [[ "$(ask GET /devices/0 10)" == 200 ]] || fail "It restarted but doesn't answer; run this again"
  report_answer
  exit 0
}

request_restart() {
  local deadline=$((SECONDS + SEEN_ON_USB_SEC)) known_until=$((SECONDS + BACK_SEC)) code
  while :; do
    code="$(ask POST /debug/usb/restart-minidsp 10)"
    case "$code" in
      202) return 0 ;;
      409)
        if [[ "$(ask GET /devices/0 10)" == 200 ]]; then
          ((RESTART_ANYWAY)) && restart_answering
          echo "The MiniDSP answers again, so nothing was restarted."
          report_answer
          exit 0
        fi
        ((SECONDS < known_until)) ||
          fail "The board didn't restart it ($code): $(cat "$RUN_DIR/body")"
        sleep 2
        continue
        ;;
      404) fail "The board's firmware can't do this yet; update it with tools/ota-push.sh" ;;
      503) ;;
      *) fail "The board refused the restart ($code): $(cat "$RUN_DIR/body")" ;;
    esac
    ((SECONDS < deadline)) ||
      fail "The board sees no MiniDSP on USB. Check that it has power, and its USB cable."
    sleep 1
  done
}

case "$(ask GET /devices/0 20)" in
  200)
    ((RESTART_ANYWAY)) && restart_answering
    report_answer
    exit 0
    ;;
  409) fail "The board is busy, so nothing was restarted. Wait until it is done: $(cat "$RUN_DIR/body")" ;;
  401) fail "The board needs its password: pass --password-file FILE or set MINIDSP_PASSWORD" ;;
  000) fail "The board itself doesn't answer at $BOARD_URL. It restarts itself when it hangs, so wait five minutes, then unplug its power." ;;
esac

echo "The MiniDSP takes no commands. Restarting it over USB, which takes about 20 seconds."
started=$SECONDS
request_restart
while ((SECONDS - started < BACK_SEC)); do
  if [[ "$(ask GET /devices/0 10)" == 200 ]]; then
    echo "It came back after $((SECONDS - started)) s."
    report_answer
    exit 0
  fi
  sleep 2
done

ask GET /debug/log 15 >/dev/null
grep -i usb "$RUN_DIR/body" | tail -25 >&2 || true
fail "It didn't come back within $BACK_SEC s. Unplug the MiniDSP's power for ten seconds."
