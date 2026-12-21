#!/usr/bin/env bash
#
# USM host launcher — sender (Lenovo, Hyprland).
#
# Double-click from a file manager, or run from a terminal. It asks for the
# Chromebook's IPv4 address, temporarily switches the laptop panel to 60 Hz if
# needed, runs usm-host, and restores the original monitor configuration when
# usm-host exits (including Ctrl+C).
#
# The Hyprland configuration file is never modified.

set -Eeuo pipefail

SCRIPT_PATH="$(readlink -f -- "${BASH_SOURCE[0]}" 2>/dev/null || printf '%s' "${BASH_SOURCE[0]}")"
SCRIPT_DIR="$(cd -- "$(dirname -- "$SCRIPT_PATH")" && pwd)"
REPO_DIR="$SCRIPT_DIR"
HOST_BIN="$REPO_DIR/target/release/usm-host"

USM_PID=""
MONITOR_CHANGED=0
ORIGINAL_RULE=""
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

require_command() {
    command -v "$1" >/dev/null 2>&1 || die "$1 is required but not installed"
}

# ------------------------------------------------------------ monitor probing

monitor_info() {
    local json info

    require_command hyprctl
    require_command jq

    if ! json="$(hyprctl monitors -j)"; then
        die "'hyprctl monitors -j' failed"
    fi

    info="$(
        jq -r '
            [.[] | select(.name == "eDP-1")]
            | if length == 0 then empty
              else .[0]
                | [.name,
                   (.width | tostring),
                   (.height | tostring),
                   (.refreshRate | tostring),
                   (.x | tostring),
                   (.y | tostring),
                   (.scale | tostring),
                   ((.disabled // false) | tostring),
                   (.availableModes | join("|"))]
                | @tsv
              end
        ' <<<"$json"
    )"

    [[ -n "$info" ]] || die "eDP-1 was not found in 'hyprctl monitors -j'"

    IFS=$'\t' read -r MON_NAME MON_WIDTH MON_HEIGHT MON_REFRESH \
        MON_X MON_Y MON_SCALE MON_DISABLED MON_MODES <<<"$info"
}

# Pick a 60 Hz mode, preferring the current resolution. Returns 1 if none.
choose_60hz_mode() {
    local modes="$1"
    local width="$2"
    local height="$3"
    local mode res rate rate_int
    local fallback=""
    local IFS='|'

    for mode in $modes; do
        [[ "$mode" =~ ^[0-9]+x[0-9]+@[0-9]+([.][0-9]+)?Hz$ ]] || continue
        res="${mode%%@*}"
        rate="${mode#*@}"
        rate="${rate%Hz}"
        rate_int="${rate%%.*}"
        ((rate_int >= 59 && rate_int <= 61)) || continue

        if [[ "$res" == "${width}x${height}" ]]; then
            printf '%s\n' "$mode"
            return 0
        fi
        [[ -n "$fallback" ]] || fallback="$mode"
    done

    [[ -n "$fallback" ]] || return 1
    printf '%s\n' "$fallback"
}

mode_to_rule() {
    local name="$1"
    local x="$2"
    local y="$3"
    local scale="$4"
    local mode="$5"
    local base res rate rate_int

    base="${mode%Hz}" # 1366x768@60.00
    res="${base%@*}"
    rate="${base##*@}"
    rate_int="${rate%%.*}"

    printf '%s,%s@%s,%sx%s,%s\n' "$name" "$res" "$rate_int" "$x" "$y" "$scale"
}

current_to_rule() {
    local name="$1"
    local width="$2"
    local height="$3"
    local refresh="$4"
    local x="$5"
    local y="$6"
    local scale="$7"

    printf '%s,%sx%s@%s,%sx%s,%s\n' \
        "$name" "$width" "$height" "$refresh" "$x" "$y" "$scale"
}

configure_monitor() {
    local mode rule

    monitor_info
    ORIGINAL_RULE="$(
        current_to_rule "$MON_NAME" "$MON_WIDTH" "$MON_HEIGHT" \
            "$MON_REFRESH" "$MON_X" "$MON_Y" "$MON_SCALE"
    )"

    if [[ "$MON_DISABLED" == "true" ]]; then
        warn "$MON_NAME is disabled; leaving the display configuration alone"
        return 0
    fi

    if ! awk -v r="$MON_REFRESH" 'BEGIN { exit !(r > 60) }'; then
        say "Display $MON_NAME is already at ${MON_REFRESH} Hz; leaving it alone."
        return 0
    fi

    if ! mode="$(choose_60hz_mode "$MON_MODES" "$MON_WIDTH" "$MON_HEIGHT")"; then
        warn "no 60 Hz mode found for $MON_NAME (${MON_WIDTH}x${MON_HEIGHT})"
        warn "leaving the display at ${MON_REFRESH} Hz"
        return 0
    fi

    rule="$(mode_to_rule "$MON_NAME" "$MON_X" "$MON_Y" "$MON_SCALE" "$mode")"
    if [[ "$rule" == "$ORIGINAL_RULE" ]]; then
        say "Display $MON_NAME is already at 60 Hz; leaving it alone."
        return 0
    fi

    say "Display $MON_NAME is at ${MON_REFRESH} Hz."
    say "Switching to 60 Hz: $rule"
    if ! hyprctl keyword monitor "$rule" >/dev/null; then
        die "failed to switch the display with: hyprctl keyword monitor \"$rule\""
    fi
    MONITOR_CHANGED=1
}

restore_monitor() {
    [[ "$MONITOR_CHANGED" -eq 1 ]] || return 0

    say "Restoring display: $ORIGINAL_RULE"
    if ! hyprctl keyword monitor "$ORIGINAL_RULE" >/dev/null; then
        warn "direct restore failed; reloading the Hyprland configuration"
        if ! hyprctl reload >/dev/null; then
            warn "could not restore the display automatically"
            warn "run: hyprctl keyword monitor \"$ORIGINAL_RULE\""
        fi
    fi
    MONITOR_CHANGED=0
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

    if [[ -n "$USM_PID" ]] && kill -0 "$USM_PID" 2>/dev/null; then
        kill -TERM "$USM_PID" 2>/dev/null || true
        local i
        for i in {1..20}; do
            kill -0 "$USM_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$USM_PID" 2>/dev/null || true
        wait "$USM_PID" 2>/dev/null || true
    fi
    USM_PID=""

    restore_monitor || true

    if [[ "${USM_LAUNCHER_HOLD:-0}" == "1" && -t 0 ]]; then
        printf '\nUSM host exited (status %d). Press Enter to close...\n' "$status"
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
    require_binary "$HOST_BIN" "usm-host"

    require_command hyprctl
    require_command jq

    ask_ipv4 "Chromebook IPv4 address"
    configure_monitor

    say "Starting usm-host -> $PEER_IP"
    say "Press Ctrl+C to stop."

    "$HOST_BIN" --peer "$PEER_IP" &
    USM_PID=$!

    local status=0
    wait "$USM_PID" || status=$?
    USM_PID=""

    exit "$status"
}

# Allow tests to source the functions without running the launcher.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
