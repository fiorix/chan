#!/usr/bin/env bash
# Boot the release binary's foreground devserver and prove its health route.
set -euo pipefail

BIN="${1:?usage: smoke-built-devserver.sh <chan-or-chan-desktop-binary>}"
[ -f "$BIN" ] || {
    echo "error: built binary not found: $BIN" >&2
    exit 1
}

choose_port() {
    local python
    if [ -n "${CHAN_SMOKE_PORT:-}" ]; then
        printf '%s\n' "$CHAN_SMOKE_PORT"
        return
    fi
    for python in python3 python; do
        if command -v "$python" >/dev/null 2>&1; then
            "$python" -c \
                'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
            return
        fi
    done
    echo "error: set CHAN_SMOKE_PORT or install Python to select a free port" >&2
    exit 1
}

PORT="$(choose_port)"
[[ "$PORT" =~ ^[0-9]+$ ]] && [ "$PORT" -gt 0 ] && [ "$PORT" -le 65535 ] || {
    echo "error: invalid smoke port: $PORT" >&2
    exit 1
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/chan-built-devserver.XXXXXX")"
LOG="$TMP_ROOT/devserver.log"
PID=
KILL_TARGET=

# ShellCheck does not trace function calls through trap handlers.
# shellcheck disable=SC2329
cleanup() {
    local status=$? attempt
    trap - EXIT
    trap '' INT TERM
    if [ -n "$KILL_TARGET" ]; then
        kill -TERM -- "$KILL_TARGET" 2>/dev/null || true
        for ((attempt = 0; attempt < 50; attempt++)); do
            kill -0 -- "$KILL_TARGET" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 -- "$KILL_TARGET" 2>/dev/null; then
            kill -KILL -- "$KILL_TARGET" 2>/dev/null || true
        fi
        wait "$PID" 2>/dev/null || true
    fi
    rm -rf -- "$TMP_ROOT"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$TMP_ROOT/chan-home" "$TMP_ROOT/runtime"
chmod 700 "$TMP_ROOT/runtime"
# The gate may run from inside a chan terminal, whose environment carries the
# live devserver's tunnel, control socket and session; the built devserver
# must boot as a stranger to it, or it dials that tunnel and never answers
# on its local port. Drop the CHAN namespace and the bare marker, then set
# the smoke's own values.
SCRUB=()
while IFS= read -r name; do
    SCRUB+=(-u "$name")
done < <(env | sed -n 's/^\(CHAN\(_[A-Za-z0-9_]*\)\{0,1\}\)=.*/\1/p')
case "$BIN" in
    *.AppImage)
        # AppRun rewrites argv[0], but the type-2 runtime preserves an
        # `exec -a` name through ARGV0. Match the installed AppImage shim.
        env "${SCRUB[@]}" \
            ARGV0=chan \
            APPIMAGE_EXTRACT_AND_RUN=1 \
            TMPDIR="$TMP_ROOT" \
            CHAN_HOME="$TMP_ROOT/chan-home" \
            CHAN_UPDATE_CHECK=0 \
            XDG_RUNTIME_DIR="$TMP_ROOT/runtime" \
            setsid bash -c 'exec -a chan "$@"' _ "$BIN" \
            devserver run --service=none --bind=127.0.0.1 --port="$PORT" \
            >"$LOG" 2>&1 &
        ;;
    *.exe)
        # Windows has no `exec -a`: chan-desktop.exe reads the name from
        # ARGV0, as the installed shims set it.
        env "${SCRUB[@]}" \
            ARGV0=chan \
            CHAN_HOME="$TMP_ROOT/chan-home" \
            CHAN_UPDATE_CHECK=0 \
            XDG_RUNTIME_DIR="$TMP_ROOT/runtime" \
            "$BIN" devserver run --service=none --bind=127.0.0.1 --port="$PORT" \
            >"$LOG" 2>&1 &
        ;;
    *)
        # A plain binary is named by argv[0], as the installed symlinks
        # name chan-desktop.
        env "${SCRUB[@]}" \
            CHAN_HOME="$TMP_ROOT/chan-home" \
            CHAN_UPDATE_CHECK=0 \
            XDG_RUNTIME_DIR="$TMP_ROOT/runtime" \
            bash -c 'exec -a chan "$@"' _ "$BIN" \
            devserver run --service=none --bind=127.0.0.1 --port="$PORT" \
            >"$LOG" 2>&1 &
        ;;
esac
PID=$!
KILL_TARGET=$PID
case "$BIN" in
    # The runtime forks AppRun. Its session owns both processes even if the
    # runtime exits first; plain binaries also run on hosts without setsid.
    *.AppImage) KILL_TARGET=-$PID ;;
esac

BODY=
for ((attempt = 0; attempt < 90; attempt++)); do
    if ! kill -0 "$PID" 2>/dev/null; then
        break
    fi
    BODY="$(curl -fsS "http://127.0.0.1:$PORT/api/health" 2>/dev/null || true)"
    if [[ "$BODY" == *'"status":"ok"'* ]]; then
        echo "built devserver smoke: PASS ($BIN on 127.0.0.1:$PORT)"
        exit 0
    fi
    sleep 1
done

echo "error: built devserver did not answer /api/health" >&2
cat "$LOG" >&2
exit 1
