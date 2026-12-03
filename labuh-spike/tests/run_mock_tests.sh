#!/usr/bin/env bash
#
# Runs the M1 spike against mock_usbmuxd.py so the paths that do not need a
# physical iPhone are actually executed, not merely compiled.
#
# It asserts on what the spike prints. A real device is never involved.
#
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
BIN="${HERE}/../target/release/labuh-spike"
MOCK="${HERE}/mock_usbmuxd.py"

if [[ ! -x "${BIN}" ]]; then
    echo "Build it first: cargo build --release" >&2
    exit 1
fi

pass=0
fail=0

# run_case <scenario> <expected substring> <description>
run_case() {
    local scenario="$1" expect="$2" description="$3"

    local port output mock_pid
    coproc MOCK_PROC { python3 -I "${MOCK}" --scenario "${scenario}"; }
    mock_pid=$!
    read -r port <&"${MOCK_PROC[0]}"

    output="$(USBMUXD_SOCKET_ADDRESS="127.0.0.1:${port}" timeout 20 "${BIN}" 2>&1)"

    kill "${mock_pid}" 2>/dev/null
    wait "${mock_pid}" 2>/dev/null

    if grep -qF -- "${expect}" <<<"${output}"; then
        printf '  PASS  %s\n' "${description}"
        pass=$(( pass + 1 ))
    else
        printf '  FAIL  %s\n' "${description}"
        printf '        expected to find: %s\n' "${expect}"
        printf '        actual output:\n'
        sed 's/^/          /' <<<"${output}"
        fail=$(( fail + 1 ))
    fi
}

echo "M1 spike — mock usbmuxd tests (no iPhone involved)"

run_case empty \
    "no iPhone found on USB" \
    "no devices attached gives actionable guidance"

run_case network-only \
    "no iPhone found on USB" \
    "a network-only device is not mistaken for a USB device"

run_case two-usb \
    "2 iOS devices are attached" \
    "two USB devices refuse to guess and ask for LABUH_UDID"

run_case usb-no-pair \
    "idevicepair -u 00008110-001234567890ABCD pair" \
    "a missing pair record names the exact command to run"

echo
printf '%d passed, %d failed\n' "${pass}" "${fail}"
(( fail == 0 ))
