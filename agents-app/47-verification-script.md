# 47 — Verification script: launch `MiniApp.app` under `tl-run`, screenshot, and window check

## Purpose

A single shell script that:

1. Launches `MiniApp.app` under `tl-run` in the background.
2. Waits (with timeouts) for the app to stay alive and create a window.
3. Checks the window via `osascript` / System Events.
4. Captures the screen to `/tmp/shot.png` with `screencapture`.
5. Kills the `tl-run` process (TERM first, then KILL after a grace period).
6. Prints a PASS/FAIL report and exits 0 only if the window appeared and the
   screenshot was captured.

## Assumptions

- Run from the `TranslationLayer/` directory (or set `TL_RUN` / `APP_PATH`).
- `APP_PATH` may point at the `.app` bundle (`.../MiniApp.app` — the executable
  is derived as `MiniApp.app/Contents/MacOS/MiniApp`), at the executable inside
  the bundle, or at a bare executable file.
- The host process as seen by System Events is one of `tl-run`, `tl`,
  `MiniApp` (the script tries each name in turn).
- macOS graphical session, with **Accessibility** permission granted to the
  terminal/osascript (for System Events) and **Screen Recording** permission
  (for `screencapture`). Without these, `osascript` and `screencapture` fail
  silently-ish and the script reports a timeout — check those permissions first.
- `screencapture -x` captures the full screen (no shutter sound). For a
  window-only capture, insert the window id from System Events and use
  `screencapture -x -l<id>` instead — the rest of the flow is unchanged.

## Script

Save as e.g. `TranslationLayer/agents-app/verify-miniapp.sh`, `chmod +x`, run
from the `TranslationLayer/` directory.

```bash
#!/usr/bin/env bash
# verify-miniapp.sh — launch MiniApp.app under tl-run, verify window + screenshot.
#
# Env overrides:
#   TL_RUN                tl-run binary            (default: ./tl-run)
#   APP_PATH              .app bundle or executable (default: ./MiniApp.app)
#   SHOT                  screenshot path           (default: /tmp/shot.png)
#   LOG                   tl-run stdout/stderr log  (default: /tmp/tl-miniapp.log)
#   LAUNCH_TIMEOUT_SECS   max wait for window       (default: 20)
#   WINDOW_POLL_SECS      poll interval             (default: 1)
#   SETTLE_SECS           extra settle after window (default: 2)
#   SCREENSHOT_TIMEOUT_SECS  max wait for screencapture (default: 10)
#   SHUTDOWN_TIMEOUT_SECS grace after TERM before KILL (default: 5)
#
# Exit codes: 0 PASS | 2 usage/prereq | 3 process died/timed out | 4 no window | 5 screenshot failed

set -u
set -o pipefail

TL_RUN="${TL_RUN:-./tl-run}"
APP_PATH="${APP_PATH:-./MiniApp.app}"
SHOT="${SHOT:-/tmp/shot.png}"
LOG="${LOG:-/tmp/tl-miniapp.log}"

LAUNCH_TIMEOUT_SECS="${LAUNCH_TIMEOUT_SECS:-20}"
WINDOW_POLL_SECS="${WINDOW_POLL_SECS:-1}"
SETTLE_SECS="${SETTLE_SECS:-2}"
SCREENSHOT_TIMEOUT_SECS="${SCREENSHOT_TIMEOUT_SECS:-10}"
SHUTDOWN_TIMEOUT_SECS="${SHUTDOWN_TIMEOUT_SECS:-5}"

# Candidate process names as System Events may report them (host binary or guest).
PROCESS_NAMES="tl-run tl MiniApp"

PID=""
START_EPOCH="$(date +%s)"

log()  { printf '%s\n' "$*"; }
err()  { printf 'ERROR: %s\n' "$*" >&2; }

# ---------------------------------------------------------------- cleanup ---
stop_process() {
    # TERM, wait up to SHUTDOWN_TIMEOUT_SECS, then KILL. Never fails the script.
    [ -n "${PID:-}" ] || return 0
    kill -0 "$PID" 2>/dev/null || { wait "$PID" 2>/dev/null; return 0; }

    kill -TERM "$PID" 2>/dev/null || true
    local deadline=$(( $(date +%s) + SHUTDOWN_TIMEOUT_SECS ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        kill -0 "$PID" 2>/dev/null || break
        sleep 1
    done
    if kill -0 "$PID" 2>/dev/null; then
        log "process $PID ignored TERM; sending KILL"
        kill -KILL "$PID" 2>/dev/null || true
    fi
    wait "$PID" 2>/dev/null || true
}

cleanup() {
    local rc=$?
    stop_process
    exit "$rc"
}
trap cleanup EXIT INT TERM

# --------------------------------------------------------------- prechecks ---
command -v osascript   >/dev/null 2>&1 || { err "osascript not found"; exit 2; }
command -v screencapture >/dev/null 2>&1 || { err "screencapture not found"; exit 2; }

if [ ! -x "$TL_RUN" ] && ! command -v "$TL_RUN" >/dev/null 2>&1; then
    err "tl-run not executable: $TL_RUN (run from TranslationLayer/ or set TL_RUN)"
    exit 2
fi

# Resolve the guest executable: bundle -> Contents/MacOS/MiniApp, else as-is.
if [ -d "$APP_PATH" ]; then
    APP_BIN="$APP_PATH/Contents/MacOS/MiniApp"
else
    APP_BIN="$APP_PATH"
fi
[ -x "$APP_BIN" ] || { err "guest executable not found/executable: $APP_BIN"; exit 2; }

rm -f "$SHOT"
: >"$LOG" 2>/dev/null || { err "cannot write log: $LOG"; exit 2; }

# ------------------------------------------------------------ window check ---
# Echoes the window count for process $1, or 0 if unavailable/not permitted.
window_count() {
    local name="$1" out
    # Names are our own constants above; reject anything unexpected before
    # interpolating into AppleScript.
    case "$name" in *[!A-Za-z0-9_-]*) return 0 ;; esac
    out="$(osascript \
        -e 'tell application "System Events"' \
        -e "tell process \"$name\"" \
        -e 'return count of windows' \
        -e 'end tell' \
        -e 'end tell' 2>>"$LOG")" || return 0
    case "$out" in *[!0-9]*) echo 0 ;; *) echo "$out" ;; esac
}

# Echoes "title|x,y|wxh" for window 1 of process $1, or empty string.
window_info() {
    local name="$1"
    case "$name" in *[!A-Za-z0-9_-]*) return 0 ;; esac
    osascript \
        -e 'tell application "System Events"' \
        -e "tell process \"$name\"" \
        -e 'if (count of windows) = 0 then return ""' \
        -e 'set w to window 1' \
        -e 'set p to position of w' \
        -e 'set s to size of w' \
        -e 'return (name of w) & "|" & (item 1 of p) & "," & (item 2 of p) & "|" & (item 1 of s) & "x" & (item 2 of s)' \
        -e 'end tell' \
        -e 'end tell' 2>>"$LOG" || true
}

# ------------------------------------------------------------------- launch --
log "launching: $TL_RUN $APP_BIN (pid pending, log: $LOG)"
"$TL_RUN" "$APP_BIN" >"$LOG" 2>&1 &
PID=$!
log "pid: $PID"

# Wait for a window, up to LAUNCH_TIMEOUT_SECS; bail early if the process dies.
FOUND_NAME=""
deadline=$(( START_EPOCH + LAUNCH_TIMEOUT_SECS ))
while [ "$(date +%s)" -lt "$deadline" ]; do
    if ! kill -0 "$PID" 2>/dev/null; then
        err "process $PID exited before showing a window"
        err "--- tail of $LOG ---"; tail -n 20 "$LOG" >&2 2>/dev/null || true
        exit 3
    fi
    for name in $PROCESS_NAMES; do
        if [ "$(window_count "$name")" -ge 1 ] 2>/dev/null; then
            FOUND_NAME="$name"
            break 2
        fi
    done
    sleep "$WINDOW_POLL_SECS"
done

if [ -z "$FOUND_NAME" ]; then
    err "no window appeared within ${LAUNCH_TIMEOUT_SECS}s (tried processes: $PROCESS_NAMES)"
    err "hint: grant Accessibility permission to Terminal/osascript if osascript errors above"
    err "--- tail of $LOG ---"; tail -n 20 "$LOG" >&2 2>/dev/null || true
    exit 4
fi
log "window detected in process '$FOUND_NAME' after $(( $(date +%s) - START_EPOCH ))s"

# Let the first frame settle before capturing.
[ "$SETTLE_SECS" -gt 0 ] && sleep "$SETTLE_SECS"
INFO="$(window_info "$FOUND_NAME")"
log "window: ${INFO:-<no info>}  (title|x,y|wxh)"

# -------------------------------------------------------------- screenshot ---
log "capturing screenshot to $SHOT (timeout ${SCREENSHOT_TIMEOUT_SECS}s) ..."
screencapture -x "$SHOT" &
CAP_PID=$!
cap_deadline=$(( $(date +%s) + SCREENSHOT_TIMEOUT_SECS ))
while kill -0 "$CAP_PID" 2>/dev/null; do
    if [ "$(date +%s)" -ge "$cap_deadline" ]; then
        err "screencapture timed out after ${SCREENSHOT_TIMEOUT_SECS}s"
        kill -KILL "$CAP_PID" 2>/dev/null || true
        wait "$CAP_PID" 2>/dev/null || true
        exit 5
    fi
    sleep 1
done
wait "$CAP_PID" 2>/dev/null
CAP_RC=$?

if [ "$CAP_RC" -ne 0 ] || [ ! -s "$SHOT" ]; then
    err "screenshot failed (screencapture exit=$CAP_RC, $SHOT missing/empty)"
    err "hint: grant Screen Recording permission to Terminal/screencapture"
    exit 5
fi
SHOT_BYTES="$(stat -f %z "$SHOT" 2>/dev/null || wc -c <"$SHOT" | tr -d ' ')"
log "screenshot OK: $SHOT ($SHOT_BYTES bytes)"

# ------------------------------------------------------------------ report ---
stop_process
stop_pid="$PID"; PID=""

log ""
log "=== MiniApp verification report ==="
printf 'tl-run:    %s\n' "$TL_RUN"
printf 'guest:     %s\n' "$APP_BIN"
printf 'pid:       %s (stopped)\n' "$stop_pid"
printf 'process:   %s\n' "$FOUND_NAME"
printf 'window:    %s (title|x,y|wxh)\n' "${INFO:-unknown}"
printf 'screenshot:%s (%s bytes)\n' "$SHOT" "$SHOT_BYTES"
printf 'log:       %s\n' "$LOG"
printf 'elapsed:   %ss\n' "$(( $(date +%s) - START_EPOCH ))"
log "RESULT: PASS"

exit 0
```

## How it works / timeouts

| Stage | Mechanism | Timeout | On timeout/failure |
|---|---|---|---|
| Launch | `"$TL_RUN" "$APP_BIN" >"$LOG" 2>&1 &`, PID captured | — | Missing binary/app: exit 2 before launch |
| Process death | `kill -0 $PID` checked every poll | — | Exit 3 immediately, dumps tail of log |
| Window wait | Poll `osascript` (System Events → `count of windows`) for each of `tl-run`, `tl`, `MiniApp` every `WINDOW_POLL_SECS` | `LAUNCH_TIMEOUT_SECS` (20 s) | Exit 4, dumps tail of log |
| Settle | `sleep $SETTLE_SECS` (2 s) after window appears, then re-query title/position/size | fixed | Best-effort info only |
| Screenshot | `screencapture -x /tmp/shot.png` run in background, PID polled; result must exist and be non-empty | `SCREENSHOT_TIMEOUT_SECS` (10 s) | Exit 5 (kills a hung `screencapture`) |
| Shutdown | `kill -TERM $PID`, poll, then `kill -KILL` | `SHUTDOWN_TIMEOUT_SECS` (5 s grace) | Always cleaned up via `trap ... EXIT INT TERM` |

Notes:

- No GNU `timeout(1)` is assumed (absent on stock macOS); all timeouts are
  `date +%s` deadline loops with `sleep 1` polling.
- PASS requires all of: process stayed alive, a window was counted via
  System Events, and `/tmp/shot.png` is non-empty. The printed report gives
  the window title/origin/size, screenshot byte count, log path, and elapsed
  time; `grep` the log (`/tmp/tl-miniapp.log`) for translator diagnostics on
  failure.
- Override any stage, e.g.:
  `TL_RUN=./tl-run APP_PATH=./MiniApp.app LAUNCH_TIMEOUT_SECS=30 ./verify-miniapp.sh`
- Exit codes: `0` PASS · `2` prereq/usage · `3` process died or launch timeout ·
  `4` no window · `5` screenshot failed/timed out.
