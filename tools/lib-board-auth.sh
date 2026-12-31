#!/usr/bin/env bash
BOARD_CURL_AUTH=()

board_auth_setup() {
  local password_file="$1"
  local auth_config="$2/board-auth.conf"
  [[ -n "$password_file" || -n "${MINIDSP_PASSWORD+x}" ]] || return 0
  (umask 077; : >"$auth_config")
  uv run python - "$password_file" "$auth_config" <<'PYAUTH'
import base64, os, pathlib, sys
try:
    if sys.argv[1]:
        password = pathlib.Path(sys.argv[1]).read_bytes().decode('utf-8')
        if password.endswith('\n'):
            password = password[:-1]
            if password.endswith('\r'): password = password[:-1]
    else:
        password = os.environ['MINIDSP_PASSWORD']
    if not 1 <= len(password.encode('utf-8')) <= 128:
        raise ValueError('invalid password length')
    header = base64.b64encode(('admin:' + password).encode()).decode()
    pathlib.Path(sys.argv[2]).write_text('header = "Authorization: Basic ' + header + '"\n')
except (OSError, UnicodeError, ValueError, KeyError):
    sys.exit('could not load password (expected 1-128 UTF-8 bytes)')
PYAUTH
  BOARD_CURL_AUTH=(--config "$auth_config")
}

# bash 3.2 (macOS) treats an empty "${BOARD_CURL_AUTH[@]}" as unbound under set -u.
board_curl() {
  if ((${#BOARD_CURL_AUTH[@]})); then curl "${BOARD_CURL_AUTH[@]}" "$@"; else curl "$@"; fi
}

wait_for_board() {
  local url="$1"
  local attempts="${2:-90}"
  local delay="${3:-1}"
  local i
  local code
  for ((i=1; i<=attempts; ++i)); do
    code="$(board_curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$url" || true)"
    case "$code" in
      2*) return 0 ;;
      401)
        echo "$url needs the board password: pass --password-file FILE or set MINIDSP_PASSWORD" >&2
        return 1
        ;;
    esac
    sleep "$delay"
  done
  echo "timed out waiting for $url" >&2
  return 1
}
