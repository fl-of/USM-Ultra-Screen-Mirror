#!/usr/bin/env bash
#
# USM client launcher — receiver (ASUS Chromebook).
#
# Double-click from a file manager, or run from a terminal. It asks for the
# Lenovo's IPv4 address and runs usm-client. It never changes the Chromebook's
# refresh rate: the sender's capture rate is what matters.

set -Eeuo pipefail

SCRIPT_PATH="$(readlink -f -- "${BASH_SOURCE[0]}" 2>/dev/null || printf '%s' "${BASH_SOURCE[0]}")"
SCRIPT_DIR="$(cd -- "$(dirname -- "$SCRIPT_PATH")" && pwd)"
REPO_DIR="$SCRIPT_DIR"
CLIENT_BIN="$REPO_DIR/target/release/usm-client"

CLIENT_PID=""
PEER_IP=""

say() { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

# ---------------------------------------------------------------- validation

is_ipv4() {
    local ip="$1"
    local -a parts
    local part

    [[ "$ip" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || return 1

    IFS='.' read -r -a parts <<<"$ip"
    for part in "${parts[@]}"; do
        [[ "$part" =~ ^[0-9]{1,3}$ ]] || return 1
        ((10#$part <= 255)) || return 1
    done
    return 0
}

ask_ipv4() {
    local label="$1"

    while :; do
        printf '%s: ' "$label" >&2
        if ! IFS= read -r PEER_IP; then
            printf '\n' >&2
            die "no address entered"
        fi
        if is_ipv4 "$PEER_IP"; then
            return 0
        fi
        printf 'Invalid IPv4 address: %s\n' "$PEER_IP" >&2
    done
}

require_binary() {
    local bin="$1"
    local name="$2"

    [[ -x "$bin" ]] && return 0

    cat >&2 <<EOF
error: $name was not found at:
  $bin

Build the release binaries first:
  cd "$REPO_DIR"
  cargo build --release
EOF
    exit 1
}

# ----------------------------------------------------------- terminal launching

spawn_terminal() {
    local script="$1"
    local term base
    local -a terms=(kitty foot alacritty xfce4-terminal konsole gnome-terminal xterm)
    local -A seen=()

    if [[ -n "${TERMINAL:-}" ]]; then
        terms=("$TERMINAL" "${terms[@]}")
    fi

    for term in "${terms[@]}"; do
        [[ -n "${seen[$term]:-}" ]] && continue
        seen[$term]=1
        command -v "$term" >/dev/null 2>&1 || continue
        base="$(basename -- "$term")"

        case "$base" in
        kitty | foot)
            if USM_LAUNCHER_HOLD=1 "$term" -- "$script"; then
                return 0
            fi
            ;;
        alacritty | konsole | xterm)
            if USM_LAUNCHER_HOLD=1 "$term" -e "$script"; then
                return 0
            fi
            ;;
        xfce4-terminal)
            if USM_LAUNCHER_HOLD=1 "$term" \
                --command "bash $(printf '%q' "$script")"; then
                return 0
            fi
            ;;
        gnome-terminal)
            if USM_LAUNCHER_HOLD=1 "$term" -- "$script"; then
                return 0
            fi
            ;;
        *)
            if USM_LAUNCHER_HOLD=1 "$term" -e "$script"; then
                return 0
            fi
            ;;
        esac

        warn "failed to launch $term; trying another terminal"
    done

    return 1
}

enter_terminal_if_needed() {
    # Already in a terminal: never open another one.
    if [[ -t 0 ]]; then
        return 0
    fi

    # Guard against a terminal that does not allocate a tty.
    if [[ "${USM_LAUNCHER_IN_TERMINAL:-0}" == "1" ]]; then
        return 0
    fi

    if ! spawn_terminal "$SCRIPT_PATH"; then
        die "no terminal emulator found (tried kitty, foot, alacritty, xfce4-terminal, konsole, gnome-terminal, xterm)"
    fi

    # The terminal now owns the session; this outer instance is done.
    exit 0
}

# ----------------------------------------------------------------------- main

cleanup() {
    local status=$?

    trap - EXIT INT TERM HUP

    if [[ -n "$CLIENT_PID" ]] && kill -0 "$CLIENT_PID" 2>/dev/null; then
        kill -TERM "$CLIENT_PID" 2>/dev/null || true
        local i
        for i in {1..20}; do
            kill -0 "$CLIENT_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$CLIENT_PID" 2>/dev/null || true
        wait "$CLIENT_PID" 2>/dev/null || true
    fi
    CLIENT_PID=""

    if [[ "${USM_LAUNCHER_HOLD:-0}" == "1" && -t 0 ]]; then
        printf '\nUSM client exited (status %d). Press Enter to close...\n' "$status"
        IFS= read -r _ || true
    fi

    exit "$status"
}

main() {
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP

    enter_terminal_if_needed
    require_binary "$CLIENT_BIN" "usm-client"

    ask_ipv4 "Lenovo IPv4 address"

    say "Starting usm-client <- $PEER_IP"
    say "Press Ctrl+C to stop."

    # The Chromebook uses the software-conversion sink: the zero-copy path is
    # refused by waylandsink on this hardware (see docs/architecture.md).
    "$CLIENT_BIN" --host "$PEER_IP" --sink convert &
    CLIENT_PID=$!

    local status=0
    wait "$CLIENT_PID" || status=$?
    CLIENT_PID=""

    exit "$status"
}

# Allow tests to source the functions without running the launcher.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
