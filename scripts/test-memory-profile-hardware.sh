#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE="${1:-}"
DWELL_MS="${2:-5000}"
CONFIG_SOURCE="${CONFIG_SOURCE:-/etc/cyan-skillfish-governor-smu/config.toml}"
LOAD_SCRIPT="${LOAD_SCRIPT:-$ROOT_DIR/scripts/load_gen.py}"
OBSERVE_SECONDS="${OBSERVE_SECONDS:-10}"
LOAD_TIMEOUT_SECONDS="${LOAD_TIMEOUT_SECONDS:-240}"
LOAD_ROUNDS="${LOAD_ROUNDS:-3}"
IDLE_SECONDS="${IDLE_SECONDS:-10}"

if [[ "$MODE" != "control" && "$MODE" != "profile" ]]; then
    echo "Usage: $0 control | profile [dwell-ms]" >&2
    exit 2
fi
if [[ "$MODE" == "profile" && ! "$DWELL_MS" =~ ^[0-9]+$ ]]; then
    echo "dwell-ms must be a non-negative integer" >&2
    exit 2
fi
if [[ ! "$LOAD_ROUNDS" =~ ^[1-9][0-9]*$ || ! "$IDLE_SECONDS" =~ ^[0-9]+$ ]]; then
    echo "LOAD_ROUNDS must be positive and IDLE_SECONDS must be non-negative" >&2
    exit 2
fi
if [[ "$MODE" == "control" ]]; then
    ENABLED=false
else
    if [[ "${ALLOW_UNSAFE_MEMORY_PROFILE_TEST:-}" != "1" ]]; then
        echo "Refusing profile test: queue-3 writes use kernel-exclusive PCI config offset 0xB8." >&2
        echo "Only override after a kernel-supported profile interface is in use." >&2
        exit 1
    fi
    ENABLED=true
fi

if [[ "$(id -u)" != "0" ]]; then
    echo "Run this hardware test as root (for example, with sudo -A)." >&2
    exit 1
fi
if [[ "$(systemctl is-active cyan-skillfish-governor-smu.service || true)" != "inactive" ]]; then
    echo "Stop cyan-skillfish-governor-smu.service before testing." >&2
    exit 1
fi
if ps -eo pid=,comm= | awk '$2 ~ /^cyan-skillfish-/ { found = 1; print > "/dev/stderr" } END { exit !found }'; then
    echo "Another governor process is running; refusing hardware test." >&2
    exit 1
fi

BINARY="$ROOT_DIR/target/release/cyan-skillfish-governor-smu"
if [[ ! -x "$BINARY" || ! -r "$CONFIG_SOURCE" || ! -r "$LOAD_SCRIPT" ]]; then
    echo "Missing release binary, source config, or GPU workload script." >&2
    exit 1
fi

mkdir -p "$ROOT_DIR/target/pr28-hardware-tests"
STAMP="$(date +%Y%m%d-%H%M%S)"
LOG_DIR="$ROOT_DIR/target/pr28-hardware-tests"
GOVERNOR_LOG="$LOG_DIR/governor-$MODE-$STAMP.log"
LOAD_LOG="$LOG_DIR/gpu-load-$MODE-$STAMP.log"
TEST_CONFIG="$(mktemp "$ROOT_DIR/scripts/.pr28-memory-profile.XXXXXX")"
GOVERNOR_PID=""
LOAD_PID=""

cleanup() {
    if [[ -n "$LOAD_PID" ]] && kill -0 "$LOAD_PID" 2>/dev/null; then
        kill -TERM "$LOAD_PID" 2>/dev/null || true
        wait "$LOAD_PID" 2>/dev/null || true
    fi
    if [[ -n "$GOVERNOR_PID" ]] && kill -0 "$GOVERNOR_PID" 2>/dev/null; then
        kill -TERM "$GOVERNOR_PID" 2>/dev/null || true
        wait "$GOVERNOR_PID" 2>/dev/null || true
    fi
    rm -f "$TEST_CONFIG"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

awk -v enabled="$ENABLED" -v dwell="$DWELL_MS" '
    function finish_profile() {
        if (in_profile && !enabled_seen) print "enabled = " enabled
        if (in_profile && !dwell_seen) print "dwell-ms = " dwell
    }
    /^\[memory-fabric-profile\][[:space:]]*$/ {
        finish_profile()
        in_profile = 1
        profile_seen = 1
        enabled_seen = 0
        dwell_seen = 0
        print
        next
    }
    /^[[:space:]]*\[/ {
        finish_profile()
        in_profile = 0
        print
        next
    }
    in_profile && /^[[:space:]]*enabled[[:space:]]*=/ {
        print "enabled = " enabled
        enabled_seen = 1
        next
    }
    in_profile && /^[[:space:]]*dwell-ms[[:space:]]*=/ {
        print "dwell-ms = " dwell
        dwell_seen = 1
        next
    }
    { print }
    END {
        finish_profile()
        if (!profile_seen) {
            print ""
            print "[memory-fabric-profile]"
            print "enabled = " enabled
            print "dwell-ms = " dwell
        }
    }
' "$CONFIG_SOURCE" > "$TEST_CONFIG"

"$BINARY" "$TEST_CONFIG" >"$GOVERNOR_LOG" 2>&1 &
GOVERNOR_PID=$!
sleep 2
if ! kill -0 "$GOVERNOR_PID" 2>/dev/null; then
    echo "Governor exited before workload; see $GOVERNOR_LOG" >&2
    exit 1
fi

for ((round = 1; round <= LOAD_ROUNDS; round++)); do
    timeout --signal=TERM --kill-after=5s "${LOAD_TIMEOUT_SECONDS}s" \
        python3 "$LOAD_SCRIPT" >>"$LOAD_LOG" 2>&1 &
    LOAD_PID=$!
    set +e
    wait "$LOAD_PID"
    LOAD_STATUS=$?
    set -e
    LOAD_PID=""
    if [[ "$LOAD_STATUS" != "0" ]]; then
        echo "GPU workload round $round failed with status $LOAD_STATUS; see $LOAD_LOG" >&2
        exit "$LOAD_STATUS"
    fi
    if (( round < LOAD_ROUNDS )); then
        sleep "$IDLE_SECONDS"
    fi
done

sleep "$OBSERVE_SECONDS"
kill -TERM "$GOVERNOR_PID"
set +e
wait "$GOVERNOR_PID"
GOVERNOR_STATUS=$?
set -e
GOVERNOR_PID=""
if [[ "$GOVERNOR_STATUS" != "0" ]]; then
    echo "Governor exited with status $GOVERNOR_STATUS; see $GOVERNOR_LOG" >&2
    exit "$GOVERNOR_STATUS"
fi

PROFILE_CHANGES="$(grep -c 'Memory fabric performance profile changed to' "$GOVERNOR_LOG" || true)"
if [[ "$MODE" == "profile" && "$PROFILE_CHANGES" -lt 4 ]]; then
    echo "Expected several profile changes, observed $PROFILE_CHANGES; see $GOVERNOR_LOG" >&2
    exit 1
fi
echo "Hardware test passed: mode=$MODE dwell-ms=$DWELL_MS"
echo "Observed profile changes: $PROFILE_CHANGES"
echo "Governor log: $GOVERNOR_LOG"
echo "GPU workload log: $LOAD_LOG"
