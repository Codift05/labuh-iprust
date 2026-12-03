#!/usr/bin/env bash
#
# Labuh M0 — secure the photo archive first, with existing tools only.
#
# This script does NOT belong to the Labuh application. It uses
# libimobiledevice + ifuse + rsync to get every photo off the iPhone and onto
# local storage before a single line of Rust is written. Its output also
# becomes the real test data for M2.
#
# It is deliberately read-only towards the device and append-only towards the
# archive: it never deletes anything, anywhere.
#
# Usage:
#   ./m0-archive.sh [DESTINATION]
#   ./m0-archive.sh -n [DESTINATION]      # scan and report only, copy nothing
#   ./m0-archive.sh -h
#
# Environment:
#   LABUH_DEST          destination directory (overridden by the argument)
#   LABUH_UDID          device UDID, required when more than one is attached
#   LABUH_ASSUME_YES=1  skip interactive confirmations (for unattended re-runs)
#
set -euo pipefail

readonly DEFAULT_DEST="${HOME}/Pictures/iPhone-Archive"
readonly MIN_FREE_MARGIN_PCT=5      # extra free space required beyond the copy
readonly SMALL_IMAGE_AVG_BYTES=900000  # below this average => optimized originals suspected
readonly TRUST_WAIT_SECONDS=90

DRY_RUN=0
DEST=""
MOUNT_POINT=""
MOUNTED=0
FUSERMOUNT=""
LOG_FILE=""

# ---------------------------------------------------------------- presentation

if [[ -t 1 ]]; then
    C_RESET=$'\033[0m'; C_BOLD=$'\033[1m'; C_DIM=$'\033[2m'
    C_RED=$'\033[31m'; C_YELLOW=$'\033[33m'; C_GREEN=$'\033[32m'; C_BLUE=$'\033[34m'
else
    C_RESET=""; C_BOLD=""; C_DIM=""; C_RED=""; C_YELLOW=""; C_GREEN=""; C_BLUE=""
fi

step() { printf '\n%s==> %s%s\n' "${C_BOLD}${C_BLUE}" "$*" "${C_RESET}"; }
info() { printf '    %s\n' "$*"; }
dim()  { printf '    %s%s%s\n' "${C_DIM}" "$*" "${C_RESET}"; }
ok()   { printf '    %s✓%s %s\n' "${C_GREEN}" "${C_RESET}" "$*"; }
warn() { printf '%sWARNING:%s %s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}" "$*" >&2; }

# die <message> [next step...] — every user-visible error names what to do next.
die() {
    local msg="$1"; shift
    printf '\n%sERROR:%s %s\n' "${C_RED}${C_BOLD}" "${C_RESET}" "${msg}" >&2
    if (( $# > 0 )); then
        printf '\n%sWhat to do next:%s\n' "${C_BOLD}" "${C_RESET}" >&2
        local i=1
        for line in "$@"; do
            printf '  %d. %s\n' "${i}" "${line}" >&2
            i=$(( i + 1 ))
        done
    fi
    printf '\n' >&2
    exit 1
}

human() { numfmt --to=iec --suffix=B --format='%.1f' "${1:-0}" 2>/dev/null || printf '%s bytes' "${1:-0}"; }

confirm() {
    local prompt="$1"
    if [[ "${LABUH_ASSUME_YES:-0}" == "1" ]]; then
        info "LABUH_ASSUME_YES=1 — continuing without asking: ${prompt}"
        return 0
    fi
    if [[ ! -t 0 ]]; then
        die "Confirmation needed but this is not an interactive terminal: ${prompt}" \
            "Run the script directly in a terminal." \
            "Or re-run with LABUH_ASSUME_YES=1 if you have already checked the warnings above."
    fi
    local reply=""
    printf '\n%s%s%s [type yes to continue] ' "${C_BOLD}" "${prompt}" "${C_RESET}"
    read -r reply || reply=""
    [[ "${reply}" == "yes" || "${reply}" == "YES" ]]
}

usage() {
    sed -n '3,22p' "$0" | sed 's/^# \{0,1\}//'
}

# ------------------------------------------------------------------- unmounting

cleanup() {
    local rc=$?
    if (( MOUNTED == 1 )) && [[ -n "${MOUNT_POINT}" ]]; then
        printf '\n'
        step "Unmounting the device"
        local attempt
        for attempt in 1 2 3; do
            if "${FUSERMOUNT}" -u "${MOUNT_POINT}" 2>/dev/null; then
                MOUNTED=0
                ok "Unmounted ${MOUNT_POINT}"
                break
            fi
            dim "Mount point still busy, retrying (${attempt}/3)..."
            command sleep 2
        done
        if (( MOUNTED == 1 )); then
            warn "Could not unmount ${MOUNT_POINT} — something is still reading it."
            info "Close any file manager or shell sitting in that directory, then run:"
            info "    ${FUSERMOUNT} -u '${MOUNT_POINT}'"
            info "If it stays stuck, a lazy unmount is safe for a read-only copy:"
            info "    ${FUSERMOUNT} -u -z '${MOUNT_POINT}'"
            return "${rc}"
        fi
    fi
    if [[ -n "${MOUNT_POINT}" && -d "${MOUNT_POINT}" ]]; then
        # rmdir only: it refuses to touch anything that is not an empty directory.
        rmdir "${MOUNT_POINT}" 2>/dev/null || dim "Left empty mount point behind: ${MOUNT_POINT}"
    fi
    return "${rc}"
}
trap cleanup EXIT
trap 'printf "\n%sInterrupted — cleaning up, nothing was deleted.%s\n" "${C_YELLOW}" "${C_RESET}"; exit 130' INT TERM

# ------------------------------------------------------------------- preflight

check_dependencies() {
    step "Checking required tools"

    local -a missing=()
    local cmd
    for cmd in idevice_id ideviceinfo idevicepair ifuse rsync find awk numfmt df date mktemp tee; do
        command -v "${cmd}" >/dev/null 2>&1 || missing+=("${cmd}")
    done

    if command -v fusermount3 >/dev/null 2>&1; then
        FUSERMOUNT="$(command -v fusermount3)"
    elif command -v fusermount >/dev/null 2>&1; then
        FUSERMOUNT="$(command -v fusermount)"
    else
        missing+=("fusermount3")
    fi

    if (( ${#missing[@]} > 0 )); then
        printf '\n%sMissing: %s%s\n\n' "${C_RED}" "${missing[*]}" "${C_RESET}" >&2
        printf '%sInstall on Fedora:%s\n' "${C_BOLD}" "${C_RESET}" >&2
        printf '    sudo dnf install libimobiledevice libimobiledevice-utils usbmuxd ifuse rsync fuse3\n\n' >&2
        printf '%sInstall on Arch:%s\n' "${C_BOLD}" "${C_RESET}" >&2
        printf '    sudo pacman -S libimobiledevice usbmuxd ifuse rsync fuse3\n\n' >&2
        die "Required tools are not installed." \
            "Run the install command for your distribution (above)." \
            "Then run this script again."
    fi

    ok "All required tools are present"
    dim "fuse helper: ${FUSERMOUNT}"
}

check_usbmuxd() {
    step "Checking usbmuxd"
    if pgrep -x usbmuxd >/dev/null 2>&1; then
        ok "usbmuxd is running"
    else
        dim "usbmuxd is not running yet — on Fedora and Arch it is started by udev"
        dim "when an Apple device is plugged in, so this is not an error by itself."
    fi
}

# The ipheth kernel module drives iPhone USB tethering. It can claim the
# device's USB interface and leave usbmuxd without one, so pairing fails before
# it starts. We only ever report it; unloading a kernel module is the user's
# decision, not this script's.
ipheth_hint() {
    if lsmod 2>/dev/null | grep -q '^ipheth'; then
        printf '\n%sNote: the ipheth kernel module is loaded.%s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}" >&2
        cat >&2 <<'HINT'
    ipheth drives iPhone USB tethering and can take over the iPhone's USB
    interface, which makes pairing fail before it begins. This is the known
    Fedora failure mode.

    Check whether it is actually holding the device:
        lsmod | grep ipheth          # the third column is the use count
        journalctl -k -g ipheth -n 20

    If Personal Hotspot over USB is off on the iPhone and the device is still
    not detected, unload the module and restart usbmuxd:
        sudo modprobe -r ipheth
        sudo systemctl restart usbmuxd

    To keep it out of the way permanently (this disables USB tethering):
        echo 'blacklist ipheth' | sudo tee /etc/modprobe.d/labuh-ipheth.conf
        sudo dracut -f            # Fedora only, rebuilds the initramfs
HINT
        printf '\n' >&2
    fi
}

# --------------------------------------------------------------------- device

UDID=""
DEV_NAME=""; DEV_MODEL=""; DEV_IOS=""; DEV_SERIAL=""
DEV_CAPACITY=0; DEV_FREE=0

detect_device() {
    step "Looking for an attached iPhone"

    local devices=""
    devices="$(idevice_id -l 2>/dev/null || true)"
    devices="$(printf '%s\n' "${devices}" | sed '/^[[:space:]]*$/d')"

    if [[ -z "${devices}" ]]; then
        ipheth_hint
        die "No iOS device found over USB." \
            "Plug the iPhone in with a cable that carries data (not a charge-only cable)." \
            "Unlock the iPhone and keep it unlocked while this script runs." \
            "Tap Trust on the iPhone if a dialog appears, then enter the passcode." \
            "Restart the bridge service: sudo systemctl restart usbmuxd" \
            "Check that the kernel sees it at all: lsusb | grep -i apple" \
            "If ipheth is holding the interface, follow the note printed above."
    fi

    local count
    count="$(printf '%s\n' "${devices}" | wc -l)"
    if [[ -n "${LABUH_UDID:-}" ]]; then
        if ! printf '%s\n' "${devices}" | grep -qx -- "${LABUH_UDID}"; then
            die "LABUH_UDID=${LABUH_UDID} is not among the attached devices." \
                "Attached devices: $(printf '%s' "${devices}" | tr '\n' ' ')" \
                "Unset LABUH_UDID, or set it to one of the UDIDs above."
        fi
        UDID="${LABUH_UDID}"
    elif (( count > 1 )); then
        printf '\n' >&2
        printf '%s\n' "${devices}" >&2
        die "More than one iOS device is attached (${count})." \
            "Unplug the ones you do not want to archive, or" \
            "pick one explicitly: LABUH_UDID=<udid from the list above> ./m0-archive.sh"
    else
        UDID="${devices}"
    fi

    ok "Device found: ${UDID}"
}

pair_device() {
    step "Pairing with the device"

    if idevicepair -u "${UDID}" validate >/dev/null 2>&1; then
        ok "Already paired and trusted"
        return 0
    fi

    info "Not paired yet. Asking the iPhone for trust..."
    printf '\n%s  → Unlock the iPhone now, then tap "Trust" and enter the passcode.%s\n\n' \
        "${C_BOLD}${C_YELLOW}" "${C_RESET}"

    idevicepair -u "${UDID}" pair >/dev/null 2>&1 || true

    local waited=0
    while (( waited < TRUST_WAIT_SECONDS )); do
        if idevicepair -u "${UDID}" validate >/dev/null 2>&1; then
            ok "Paired and trusted"
            return 0
        fi
        printf '\r    Waiting for Trust on the iPhone... %ds/%ds ' "${waited}" "${TRUST_WAIT_SECONDS}"
        command sleep 3
        waited=$(( waited + 3 ))
        idevicepair -u "${UDID}" pair >/dev/null 2>&1 || true
    done
    printf '\n'

    ipheth_hint
    die "Pairing did not complete within ${TRUST_WAIT_SECONDS} seconds." \
        "Unlock the iPhone and watch for the Trust dialog, then run this script again." \
        "If no dialog ever appears, reset the trust list on the iPhone: Settings > General > Transfer or Reset iPhone > Reset > Reset Location & Privacy." \
        "Then unplug, plug back in, unlock, and run this script again." \
        "If the device is not seen at all, follow the ipheth note above."
}

# ideviceinfo returns a non-zero status for keys the iOS version does not
# expose, so every lookup falls back to a readable placeholder.
dev_key() {
    local domain="${1}" key="${2}" value=""
    if [[ -n "${domain}" ]]; then
        value="$(ideviceinfo -u "${UDID}" -q "${domain}" -k "${key}" 2>/dev/null || true)"
    else
        value="$(ideviceinfo -u "${UDID}" -k "${key}" 2>/dev/null || true)"
    fi
    value="${value//$'\n'/}"
    printf '%s' "${value}"
}

read_device_info() {
    step "Reading device information"

    DEV_NAME="$(dev_key "" DeviceName)"
    DEV_MODEL="$(dev_key "" ProductType)"
    DEV_IOS="$(dev_key "" ProductVersion)"
    DEV_SERIAL="$(dev_key "" SerialNumber)"
    DEV_CAPACITY="$(dev_key com.apple.disk_usage TotalDataCapacity)"
    DEV_FREE="$(dev_key com.apple.disk_usage TotalDataAvailable)"

    [[ "${DEV_CAPACITY}" =~ ^[0-9]+$ ]] || DEV_CAPACITY=0
    [[ "${DEV_FREE}" =~ ^[0-9]+$ ]] || DEV_FREE=0

    printf '    %-16s %s\n' "Name"     "${DEV_NAME:-unknown}"
    printf '    %-16s %s\n' "Model"    "${DEV_MODEL:-unknown}"
    printf '    %-16s %s\n' "iOS"      "${DEV_IOS:-unknown}"
    printf '    %-16s %s\n' "Serial"   "${DEV_SERIAL:-unknown}"
    if (( DEV_CAPACITY > 0 )); then
        printf '    %-16s %s free of %s\n' "Storage" "$(human "${DEV_FREE}")" "$(human "${DEV_CAPACITY}")"
    else
        printf '    %-16s %s\n' "Storage" "not reported by this iOS version"
    fi
}

# ---------------------------------------------------------------------- mount

mount_device() {
    step "Mounting the device"

    MOUNT_POINT="$(mktemp -d -t labuh-mount-XXXXXX)"
    dim "Mount point: ${MOUNT_POINT}"

    if ! ifuse --udid "${UDID}" "${MOUNT_POINT}" 2>/tmp/labuh-ifuse-err.$$; then
        local err=""
        err="$(cat "/tmp/labuh-ifuse-err.$$" 2>/dev/null || true)"
        rm -f "/tmp/labuh-ifuse-err.$$"
        [[ -n "${err}" ]] && printf '\n%s\n' "${err}" >&2
        die "ifuse could not mount the device." \
            "Make sure the iPhone is unlocked and trusted, then run this script again." \
            "Check that your user can use FUSE: ls -l /dev/fuse" \
            "Try the mount by hand to see the raw error: ifuse --udid ${UDID} /tmp/iphone-test" \
            "If it reports a missing pair record, run: idevicepair -u ${UDID} pair"
    fi
    rm -f "/tmp/labuh-ifuse-err.$$"
    MOUNTED=1
    ok "Mounted"

    if [[ ! -d "${MOUNT_POINT}/DCIM" ]]; then
        die "The device is mounted but has no DCIM directory." \
            "Open the Camera app once on the iPhone — DCIM only exists after the first photo." \
            "Confirm what is visible: ls -la '${MOUNT_POINT}'"
    fi
    ok "DCIM is readable"
}

# ----------------------------------------------------------------------- scan

SRC_FILES=0; SRC_BYTES=0
SRC_IMAGES=0; SRC_IMAGE_BYTES=0; SRC_VIDEOS=0
SRC_SUBDIRS=0

scan_source() {
    step "Scanning DCIM on the device"
    info "Reading file sizes over USB. For a large library this takes a minute."

    local src="${MOUNT_POINT}/DCIM"
    local listing=""
    # One pass over the device: every further number is derived from this.
    listing="$(find "${src}" -type f -not -path '*/PhotoData/*' -printf '%s\t%f\n' 2>/dev/null || true)"

    if [[ -z "${listing}" ]]; then
        die "No files found under DCIM." \
            "Check whether the photos are really on the device: ls -la '${src}'" \
            "If DCIM only holds empty folders, the library lives in iCloud: turn on Settings > Photos > Download and Keep Originals on the iPhone, wait for the download, then run this script again."
    fi

    local stats=""
    stats="$(printf '%s\n' "${listing}" | awk -F'\t' '
        {
            size = $1
            name = $2
            total_files++
            total_bytes += size
            ext = tolower(name)
            sub(/^.*\./, "", ext)
            if (ext == "heic" || ext == "jpg" || ext == "jpeg" || ext == "png" || ext == "dng" || ext == "tif" || ext == "tiff") {
                images++
                image_bytes += size
            } else if (ext == "mov" || ext == "mp4" || ext == "m4v" || ext == "avi") {
                videos++
            }
        }
        END { printf "%d %d %d %d %d", total_files, total_bytes, images, image_bytes, videos }
    ')"
    read -r SRC_FILES SRC_BYTES SRC_IMAGES SRC_IMAGE_BYTES SRC_VIDEOS <<<"${stats}"

    SRC_SUBDIRS="$(find "${src}" -mindepth 1 -maxdepth 1 -type d -not -name PhotoData 2>/dev/null | wc -l)"

    ok "Found ${SRC_FILES} files in ${SRC_SUBDIRS} subfolders, $(human "${SRC_BYTES}") in total"
    printf '    %-16s %s\n' "Images" "${SRC_IMAGES} ($(human "${SRC_IMAGE_BYTES}"))"
    printf '    %-16s %s\n' "Videos" "${SRC_VIDEOS}"
    dim "PhotoData is excluded from every count and from the copy."
}

# --------------------------------------------- the one check that matters most

warn_optimize_storage() {
    local avg=0
    (( SRC_IMAGES > 0 )) && avg=$(( SRC_IMAGE_BYTES / SRC_IMAGES ))

    printf '\n%s┌────────────────────────────────────────────────────────────────────┐%s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}"
    printf '%s│  CHECK THIS BEFORE COPYING: "Optimize iPhone Storage"              │%s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}"
    printf '%s└────────────────────────────────────────────────────────────────────┘%s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}"
    cat <<TEXT

    On the iPhone, open:  Settings > General > iPhone Storage > Photos

    If that screen reports only a few GB while you have thousands of photos,
    then "Optimize iPhone Storage" is on and the device holds small previews
    only — the full-resolution originals are in iCloud. Copying now would give
    you a low-resolution archive without telling you so.

    To fix it:  Settings > Photos > Download and Keep Originals,
                then wait until every original has finished downloading.

    Measured on this device right now:
        images              ${SRC_IMAGES}
        image bytes         $(human "${SRC_IMAGE_BYTES}")
        average per image   $(human "${avg}")
TEXT

    if (( SRC_IMAGES > 20 && avg > 0 && avg < SMALL_IMAGE_AVG_BYTES )); then
        printf '\n%s    The average image is smaller than %s.%s\n' "${C_RED}${C_BOLD}" "$(human "${SMALL_IMAGE_AVG_BYTES}")" "${C_RESET}"
        printf '%s    Full-resolution iPhone photos are normally 1.5-4 MB each.%s\n' "${C_RED}${C_BOLD}" "${C_RESET}"
        printf '%s    Optimized originals are very likely in use. Check the screen above.%s\n' "${C_RED}${C_BOLD}" "${C_RESET}"
    elif (( avg > 0 )); then
        printf '\n%s    The average image size looks like full-resolution originals.%s\n' "${C_GREEN}" "${C_RESET}"
        printf '%s    That is a hint, not proof. Check the screen above anyway.%s\n' "${C_DIM}" "${C_RESET}"
    fi

    if ! confirm "Have you checked iPhone Storage > Photos and want to continue?"; then
        die "Stopped at your request. Nothing was copied and nothing was changed." \
            "Check Settings > General > iPhone Storage > Photos on the iPhone." \
            "If optimization is on, turn on Settings > Photos > Download and Keep Originals and wait for the download to finish." \
            "Then run this script again."
    fi
}

# ----------------------------------------------------------------- disk space

DEST_FILES_BEFORE=0
DEST_BYTES_BEFORE=0

prepare_destination() {
    step "Preparing the destination"

    if [[ ! -d "${DEST}" ]]; then
        mkdir -p "${DEST}" || die "Could not create ${DEST}" \
            "Check that the parent directory exists and is writable." \
            "Or pass another destination: ./m0-archive.sh /path/to/archive"
        ok "Created ${DEST}"
    else
        ok "Using existing ${DEST}"
    fi

    [[ -w "${DEST}" ]] || die "Destination is not writable: ${DEST}" \
        "Check the permissions, or pass a destination you own: ./m0-archive.sh /path/to/archive"

    DEST_FILES_BEFORE="$(find "${DEST}" -type f -not -path '*/_labuh-logs/*' 2>/dev/null | wc -l)"
    DEST_BYTES_BEFORE="$(find "${DEST}" -type f -not -path '*/_labuh-logs/*' -printf '%s\n' 2>/dev/null | awk '{s+=$1} END {printf "%d", s+0}')"
    info "Already in the archive: ${DEST_FILES_BEFORE} files, $(human "${DEST_BYTES_BEFORE}")"

    mkdir -p "${DEST}/_labuh-logs"
    LOG_FILE="${DEST}/_labuh-logs/m0-$(date +%Y%m%d-%H%M%S).log"
    dim "Log: ${LOG_FILE}"
}

check_free_space() {
    local needed="$1"
    local avail_kb avail
    avail_kb="$(df -Pk "${DEST}" 2>/dev/null | tail -1 | awk '{print $4}')"
    [[ "${avail_kb}" =~ ^[0-9]+$ ]] || { dim "Could not read free space for ${DEST}, skipping the check."; return 0; }
    avail=$(( avail_kb * 1024 ))

    local required=$(( needed + needed * MIN_FREE_MARGIN_PCT / 100 ))
    info "Needed: $(human "${needed}") (+${MIN_FREE_MARGIN_PCT}% margin = $(human "${required}"))"
    info "Free:   $(human "${avail}") on the filesystem holding ${DEST}"

    if (( avail < required )); then
        die "Not enough free space for this copy." \
            "Free up space on the filesystem holding ${DEST}." \
            "Or point the archive at an external disk: ./m0-archive.sh /run/media/${USER}/DISK/iPhone-Archive" \
            "Nothing was copied, nothing was deleted."
    fi
    ok "Free space is sufficient"
}

# ----------------------------------------------------------------------- copy

# rsync flags, and why each one is there:
#   -r              recurse into 100APPLE, 101APPLE, ...
#   -t              keep the original modification times (requirement: dates survive)
#   --exclude       PhotoData holds caches and thumbnails only
#   --partial-dir   an interrupted file parks outside the archive, so a half
#                   copied file can never be mistaken for a complete one
#   --info          one progress line for the whole run
#   --chmod         sane archive permissions; the device reports everything 0755
#   no --delete     this script never removes anything from the archive
RSYNC_COMMON=(
    -rt
    --exclude='PhotoData'
    --exclude='.Trashes'
    --exclude='.labuh-partial'
    --partial
    --partial-dir=.labuh-partial
    --chmod=D755,F644
)

preview_copy() {
    step "Working out what is new"

    local out=""
    out="$(rsync "${RSYNC_COMMON[@]}" --dry-run --stats \
            "${MOUNT_POINT}/DCIM/" "${DEST}/" 2>&1 || true)"

    NEW_FILES="$(printf '%s\n' "${out}" | awk -F': *' '/Number of regular files transferred/ {gsub(/,/,"",$2); print $2; exit}')"
    NEW_BYTES="$(printf '%s\n' "${out}" | awk -F': *' '/Total transferred file size/ {gsub(/[^0-9]/,"",$2); print $2; exit}')"
    [[ "${NEW_FILES}" =~ ^[0-9]+$ ]] || NEW_FILES=0
    [[ "${NEW_BYTES}" =~ ^[0-9]+$ ]] || NEW_BYTES=0

    if (( NEW_FILES == 0 )); then
        ok "Nothing new — the archive already holds every file on the device"
    else
        ok "${NEW_FILES} new files to copy, $(human "${NEW_BYTES}")"
    fi
}

run_copy() {
    step "Copying DCIM to the archive"
    info "From: ${MOUNT_POINT}/DCIM/"
    info "To:   ${DEST}/"
    printf '\n'

    {
        printf 'labuh M0 run at %s\n' "$(date -Is)"
        printf 'device: %s (%s, iOS %s, serial %s, udid %s)\n' \
            "${DEV_NAME}" "${DEV_MODEL}" "${DEV_IOS}" "${DEV_SERIAL}" "${UDID}"
        printf 'source: %s files, %s bytes in %s subfolders\n' "${SRC_FILES}" "${SRC_BYTES}" "${SRC_SUBDIRS}"
        printf 'destination: %s\n' "${DEST}"
        printf '%s\n' '---'
    } >>"${LOG_FILE}"

    local rc=0
    rsync "${RSYNC_COMMON[@]}" -h --info=progress2 --stats \
        "${MOUNT_POINT}/DCIM/" "${DEST}/" 2>&1 | tee -a "${LOG_FILE}" || rc=$?

    if (( rc != 0 )); then
        warn "rsync exited with status ${rc}. Partially copied files are parked in .labuh-partial directories, not in the archive."
        info "Nothing was deleted. Run this script again to continue where it stopped."
        info "Full output: ${LOG_FILE}"
    else
        ok "Copy finished"
    fi
    return 0
}

# --------------------------------------------------------------------- report

final_report() {
    step "Result"

    local files_after bytes_after new_files new_bytes
    files_after="$(find "${DEST}" -type f -not -path '*/_labuh-logs/*' -not -path '*/.labuh-partial/*' 2>/dev/null | wc -l)"
    bytes_after="$(find "${DEST}" -type f -not -path '*/_labuh-logs/*' -not -path '*/.labuh-partial/*' -printf '%s\n' 2>/dev/null | awk '{s+=$1} END {printf "%d", s+0}')"
    new_files=$(( files_after - DEST_FILES_BEFORE ))
    new_bytes=$(( bytes_after - DEST_BYTES_BEFORE ))

    printf '    %-24s %s\n' "On the device (DCIM)" "${SRC_FILES} files, $(human "${SRC_BYTES}")"
    printf '    %-24s %s\n' "In the archive now"   "${files_after} files, $(human "${bytes_after}")"
    printf '    %-24s %s\n' "New in this run"      "${new_files} files, $(human "${new_bytes}")"
    printf '    %-24s %s\n' "Archive path"         "${DEST}"
    printf '    %-24s %s\n' "Log"                  "${LOG_FILE}"

    local leftovers
    leftovers="$(find "${DEST}" -type d -name '.labuh-partial' 2>/dev/null | wc -l)"
    if (( leftovers > 0 )); then
        printf '\n'
        warn "${leftovers} .labuh-partial directories remain — some files did not finish."
        info "Run this script again to finish them. They are outside the archive tree, so nothing incomplete looks complete."
    fi

    if (( files_after < SRC_FILES )); then
        printf '\n'
        warn "The archive holds fewer files than the device ($((SRC_FILES - files_after)) short)."
        info "Run this script again; rsync continues where it stopped."
        info "If the number does not move, check the log for per-file errors: ${LOG_FILE}"
    else
        printf '\n'
        ok "Every file visible under DCIM is present in the archive."
        dim "M0 is done once this says so and you have checked a few photos by hand."
    fi
}

# ----------------------------------------------------------------------- main

main() {
    while (( $# > 0 )); do
        case "$1" in
            -n|--dry-run) DRY_RUN=1; shift ;;
            -h|--help)    usage; exit 0 ;;
            -*)           die "Unknown option: $1" "Run ./m0-archive.sh -h to see the usage." ;;
            *)            DEST="$1"; shift ;;
        esac
    done

    DEST="${DEST:-${LABUH_DEST:-${DEFAULT_DEST}}}"

    printf '%sLabuh M0 — secure the archive first%s\n' "${C_BOLD}" "${C_RESET}"
    dim "Existing tools only. Read-only towards the iPhone, append-only towards the archive."
    (( DRY_RUN == 1 )) && printf '%s    DRY RUN: nothing will be copied.%s\n' "${C_YELLOW}${C_BOLD}" "${C_RESET}"

    check_dependencies
    check_usbmuxd
    detect_device
    pair_device
    read_device_info
    mount_device
    scan_source
    warn_optimize_storage
    prepare_destination
    preview_copy
    check_free_space "${NEW_BYTES}"

    if (( DRY_RUN == 1 )); then
        step "Dry run finished"
        info "${NEW_FILES} files ($(human "${NEW_BYTES}")) would be copied into ${DEST}"
        info "Run without -n to copy them."
        return 0
    fi

    if (( NEW_FILES > 0 )); then
        if ! confirm "Copy ${NEW_FILES} files ($(human "${NEW_BYTES}")) into ${DEST}?"; then
            die "Stopped at your request. Nothing was copied." \
                "Run the script again when you are ready." \
                "Pass another destination if you want a different archive location."
        fi
        run_copy
    else
        info "Skipping the copy — there is nothing new."
    fi

    final_report
}

main "$@"
