#!/usr/bin/env bash
# laya-gpu-fallback — GPU→CPU supervisor for the Laya inference server.
#
# Laya (laya.cpp) has NO automatic CPU fallback: an unavailable GPU backend
# is a hard error ("An unavailable backend produces an error; there is no
# automatic CPU fallback" — docs/vulkan.md). This wrapper restores the
# guarantee the daemon relies on:
#
#   1. start Laya with the GPU backend the binary links (CUDA or Vulkan —
#      detected via ldd, so a cuda12 asset never tries Vulkan and vice versa)
#   2. wait for /health to report that GPU backend, bounded (default 90 s)
#   3. on failure → kill the attempt and restart in plain --cpu (foreground)
#   4. if the GPU path succeeded → stay as supervisor, so systemd's
#      Type=simple / Restart=always / stop semantics all apply to ONE pid
#
# The health check requires the backend in the /health JSON to actually be
# a GPU one ("CUDA0", "Vulkan1"…): a binary that silently degraded to CPU
# would report "CPU" and is treated as a GPU failure (the CPU path below
# gives the same result, but explicitly, with a log line).
#
# Args : <laya-binary> <model-dir> <port>
# Env  : LAYA_GPU_TIMEOUT        health timeout in seconds (default 90)
#        LAYA_BACKEND_OVERRIDE   force cpu|cuda|vulkan (testing/diagnostics)
#
# Installed to /usr/local/bin/laya-gpu-fallback (0755 root:root) by
# install.sh; the 'laya' systemd unit's ExecStart points at it. This file
# is the readable reference (like config/laya.service).

set -u

BIN="${1:?usage: laya-gpu-fallback <laya-binary> <model-dir> <port>}"
MODEL="${2:?model directory missing}"
PORT="${3:?port missing}"
TIMEOUT="${LAYA_GPU_TIMEOUT:-90}"
OVERRIDE="${LAYA_BACKEND_OVERRIDE:-}"

log() { echo "laya-gpu-fallback: $*" >&2; }

# health_ok — /health answers AND reports a GPU backend (not a silent CPU).
health_ok() {
    local h
    h="$(curl -sf -m 2 "http://127.0.0.1:${PORT}/health" 2>/dev/null)" || return 1
    grep -qE '"backend":"(CUDA[0-9]+|Vulkan[0-9]+)"' <<<"$h"
}

# child_alive PID — true while the process is running. A zombie (the child
# crashed but is not reaped yet) still answers `kill -0`, so the state is
# checked explicitly — otherwise a dead GPU attempt would burn the whole
# timeout before the fallback kicks in.
child_alive() {
    local st
    st="$(ps -o state= -p "$1" 2>/dev/null | tr -d '[:space:]')"
    [[ -n "$st" && "$st" != "Z" ]]
}

# wait_health PID — poll until healthy, the child dies, or TIMEOUT elapses.
wait_health() {
    local deadline
    deadline=$(( $(date +%s) + TIMEOUT ))
    while (( $(date +%s) < deadline )); do
        health_ok && return 0
        child_alive "$1" || return 1
        sleep 1
    done
    health_ok
}

# pick_backend — the GPU backend THIS binary links (ldd is authoritative:
# the cuda12 asset links libcuda, the vulkan asset links libvulkan).
pick_backend() {
    if [[ -n "$OVERRIDE" ]]; then
        echo "$OVERRIDE"
        return 0
    fi
    local libs
    libs="$(ldd "$BIN" 2>/dev/null || true)"
    if grep -q 'libcuda\.so' <<<"$libs"; then
        echo cuda
    elif grep -q 'libvulkan' <<<"$libs"; then
        echo vulkan
    else
        echo cpu
    fi
}

start_cpu() {
    # exec: the CPU server BECOMES this pid — systemd sees the real server
    # as the main process (stop, Restart=always, logs all apply directly).
    exec "$BIN" --model "$MODEL" --cpu --server --port "$PORT"
}

BACKEND="$(pick_backend)"

if ! command -v curl >/dev/null 2>&1; then
    # Without curl we cannot verify the GPU health check — fail SAFE to the
    # known-good CPU path instead of guessing.
    log "curl unavailable — cannot verify GPU health → starting CPU"
    start_cpu
fi

if [[ "$BACKEND" == "cpu" ]]; then
    log "no GPU backend linked to this binary → starting CPU"
    start_cpu
fi

log "trying GPU backend '$BACKEND' (health timeout ${TIMEOUT}s)…"
"$BIN" --model "$MODEL" "--${BACKEND}" --server --port "$PORT" &
CHILD=$!

if wait_health "$CHILD"; then
    log "GPU backend OK — supervising (pid ${CHILD})"
    # systemd stop → SIGTERM to this supervisor: forward it to the child
    # and wait for it to go (clean shutdown, no orphaned server on the port).
    # (With the default KillMode=control-group the child also receives the
    # signal; the kill here is belt-and-braces for KillMode=main.)
    trap 'kill "$CHILD" 2>/dev/null; wait "$CHILD" 2>/dev/null; exit 0' TERM INT
    wait "$CHILD"
    RC=$?
    if (( RC != 0 )); then
        log "GPU instance exited (rc=${RC}) — falling back to CPU"
    else
        log "GPU instance exited — falling back to CPU"
    fi
else
    log "GPU backend FAILED the health check → falling back to CPU"
    kill "$CHILD" 2>/dev/null
    wait "$CHILD" 2>/dev/null
fi

start_cpu
