#!/usr/bin/env bash
set -euo pipefail

# A/B power test for napd
# A: daemon OFF, B: daemon ON

DUR="${1:-600}"
RAPL="/sys/class/powercap/intel-rapl:0/energy_uj"
MAX_PATH="/sys/class/powercap/intel-rapl:0/max_energy_range_uj"
A_LOG="${HOME}/nap-A-cstate.log"
B_LOG="${HOME}/nap-B-cstate.log"
BAT_DIR=""
BAT_ENERGY_PATH=""
BAT_STATUS_PATH=""

if ! command -v turbostat >/dev/null 2>&1; then
  echo "turbostat not found"
  exit 1
fi

if [[ ! -r "$MAX_PATH" ]]; then
  echo "Cannot read $MAX_PATH"
  exit 1
fi

MAX="$(cat "$MAX_PATH")"

echo "Duration: ${DUR}s"
echo "A log: $A_LOG"
echo "B log: $B_LOG"

for b in /sys/class/power_supply/BAT*; do
  if [[ -d "$b" ]]; then
    BAT_DIR="$b"
    break
  fi
done

if [[ -n "$BAT_DIR" && -r "$BAT_DIR/energy_now" && -r "$BAT_DIR/status" ]]; then
  BAT_ENERGY_PATH="$BAT_DIR/energy_now"
  BAT_STATUS_PATH="$BAT_DIR/status"
  echo "Battery source: $BAT_DIR"
else
  echo "Battery source: not available (energy_now/status missing)"
fi

# Prevent non-root duplicate instance from polluting results
systemctl --user disable --now napd.service >/dev/null 2>&1 || true

parse_cstates() {
  local label="$1"
  local log="$2"

  awk -v label="$label" '
  {
    line = $0
    gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)

    # Format 1: "12.34 56.78"
    if (line ~ /^[0-9]+\.[0-9]+[[:space:]]+[0-9]+\.[0-9]+$/) {
      c6 += $1; c10 += $2; n++; next
    }

    # Format 2: concatenated "3.5394.31" -> c6=3.53 c10=94.31
    # turbostat summary prints two decimals per field.
    if (line ~ /^[0-9]+\.[0-9][0-9][0-9]+\.[0-9][0-9]$/) {
      c6s = ""
      c10s = ""
      p = index(line, ".")
      if (p > 0 && length(line) > p + 2) {
        c6s = substr(line, 1, p + 2)
        c10s = substr(line, p + 3)
      }
      if (c6s ~ /^[0-9]+\.[0-9][0-9]$/ && c10s ~ /^[0-9]+\.[0-9][0-9]$/) {
        c6 += c6s
        c10 += c10s
        n++
        next
      }
    }
  }
  END {
    if (n == 0) {
      printf "%s: C-state samples not parsed\n", label
      exit 0
    }
    printf "%s: avg C6=%.2f%% C10=%.2f%% (n=%d)\n", label, c6 / n, c10 / n, n
  }' "$log"
}

calc_pkgwatt() {
  local label="$1"
  local e1="$2"
  local e2="$3"

  awk -v label="$label" -v e1="$e1" -v e2="$e2" -v max="$MAX" -v dur="$DUR" '
  BEGIN {
    d = e2 - e1
    if (d < 0) d += max
    printf "%s: avg PkgWatt=%.2fW\n", label, d / 1e6 / dur
  }'
}

calc_system_battery_watts() {
  local label="$1"
  local st1="$2"
  local st2="$3"
  local e1="$4"
  local e2="$5"

  awk -v label="$label" -v st1="$st1" -v st2="$st2" -v e1="$e1" -v e2="$e2" -v dur="$DUR" '
  BEGIN {
    # energy_now is reported in micro-watt-hours (uWh).
    # Average watts over interval: delta_uWh * 3600 / (dur * 1e6)
    if (st1 == "Discharging" && st2 == "Discharging") {
      d = e1 - e2
      if (d < 0) d = -d
      printf "%s: avg SystemW(from battery)=%.2fW\n", label, d * 3600 / (dur * 1000000)
      exit 0
    }
    if (st1 == "Charging" && st2 == "Charging") {
      d = e2 - e1
      if (d < 0) d = -d
      printf "%s: avg BatteryChargeW=%.2fW (charging)\n", label, d * 3600 / (dur * 1000000)
      exit 0
    }
    printf "%s: battery status changed (%s -> %s), battery watts skipped\n", label, st1, st2
  }'
}

echo
echo "===== A: baseline (daemon OFF) ====="
sudo systemctl stop napd.service
A_E1="$(sudo cat "$RAPL")"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  A_BAT_E1="$(cat "$BAT_ENERGY_PATH")"
  A_BAT_ST1="$(cat "$BAT_STATUS_PATH")"
fi
ITERS=$((DUR / 5))
if (( ITERS < 1 )); then
  ITERS=1
fi
sudo turbostat --quiet --Summary --show C6%,C10% --interval 5 --num_iterations "$ITERS" | tee "$A_LOG" >/dev/null
A_E2="$(sudo cat "$RAPL")"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  A_BAT_E2="$(cat "$BAT_ENERGY_PATH")"
  A_BAT_ST2="$(cat "$BAT_STATUS_PATH")"
fi
calc_pkgwatt "A" "$A_E1" "$A_E2"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  calc_system_battery_watts "A" "$A_BAT_ST1" "$A_BAT_ST2" "$A_BAT_E1" "$A_BAT_E2"
fi
parse_cstates "A" "$A_LOG"

echo
echo "===== B: treatment (daemon ON) ====="
sudo systemctl start napd.service
B_E1="$(sudo cat "$RAPL")"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  B_BAT_E1="$(cat "$BAT_ENERGY_PATH")"
  B_BAT_ST1="$(cat "$BAT_STATUS_PATH")"
fi
sudo turbostat --quiet --Summary --show C6%,C10% --interval 5 --num_iterations "$ITERS" | tee "$B_LOG" >/dev/null
B_E2="$(sudo cat "$RAPL")"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  B_BAT_E2="$(cat "$BAT_ENERGY_PATH")"
  B_BAT_ST2="$(cat "$BAT_STATUS_PATH")"
fi
calc_pkgwatt "B" "$B_E1" "$B_E2"
if [[ -n "$BAT_ENERGY_PATH" ]]; then
  calc_system_battery_watts "B" "$B_BAT_ST1" "$B_BAT_ST2" "$B_BAT_E1" "$B_BAT_E2"
fi
parse_cstates "B" "$B_LOG"

echo
echo "Logs saved:"
echo "  $A_LOG"
echo "  $B_LOG"
