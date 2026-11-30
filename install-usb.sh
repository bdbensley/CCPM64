#!/bin/bash
# Write the CCPM64 install image (disk/install.img) to a USB stick.
#
# Usage: ./install-usb.sh /dev/sdX [--yes]
#   /dev/sdX   the USB stick (whole disk, e.g. /dev/sdb -- NOT a
#              partition like /dev/sdb1). No default: you must name it.
#   --yes      skip the interactive confirmation (still refuses
#              system disks; use with care).
#
# install-disk.sh is the same script with --disk: it writes the image
# to an internal SATA drive instead (same safety checks).
#
# WARNING: this overwrites the entire target device. The script
# refuses to run on the device holding the root filesystem and on
# any device with system mountpoints, and it makes you type the
# device name back before writing. Double-check `lsblk` output
# before confirming.
set -euo pipefail
cd "$(dirname "$0")"

IMG="disk/install.img"
DISK_MODE=0   # 1 when invoked as install-disk.sh / with --disk
YES=0
DEV=""

for arg in "$@"; do
    case "$arg" in
        --yes) YES=1 ;;
        --disk) DISK_MODE=1 ;;
        *) if [ -n "$DEV" ]; then echo "error: unexpected argument: $arg" >&2; exit 2; fi
           DEV="$arg" ;;
    esac
done

KIND="USB stick"
[ "$DISK_MODE" -eq 1 ] && KIND="internal SATA drive"

if [ -z "$DEV" ]; then
    echo "usage: $0 /dev/sdX [--yes]" >&2
    echo "  No default device. Run 'lsblk' to find your $KIND, then name it explicitly." >&2
    exit 2
fi
if [ "$(id -u)" -ne 0 ]; then
    echo "error: run as root (writing a block device needs it): sudo $0 $DEV" >&2
    exit 1
fi
if [ ! -f "$IMG" ]; then
    echo "error: $IMG not found — run ./build.sh first" >&2
    exit 1
fi
case "$DEV" in
    /dev/*) ;;
    *) echo "error: device must be a /dev/... path, got: $DEV" >&2; exit 1 ;;
esac
if [ ! -b "$DEV" ]; then
    echo "error: $DEV is not a block device" >&2
    exit 1
fi
# Whole disk only (type "disk", or "loop" for testing with losetup) --
# never a partition.
TYPE=$(lsblk -no TYPE "$DEV" 2>/dev/null || echo "?")
case "$TYPE" in
    disk|loop) ;;
    *) echo "error: $DEV is a $TYPE device, not a whole disk (did you mean a partition?)" >&2
       exit 1 ;;
esac

BASE=$(basename "$DEV")
SIZE=$(lsblk -no SIZE "$DEV")

echo "Target $KIND: $DEV ($SIZE)"
lsblk "$DEV"

# --- Refuse system disks -----------------------------------------------
# The device holding the root filesystem.
ROOT_SRC=$(findmnt -no SOURCE / 2>/dev/null || echo "")
ROOT_DISK=$(lsblk -no PKNAME "$ROOT_SRC" 2>/dev/null || true)
[ -z "$ROOT_DISK" ] && ROOT_DISK=$(basename "$ROOT_SRC" 2>/dev/null || true)
if [ "$ROOT_DISK" = "$BASE" ] || [ "$ROOT_SRC" = "$DEV" ]; then
    echo "error: $DEV holds the root filesystem ($ROOT_SRC) — refusing to overwrite it" >&2
    exit 1
fi

# Mounted partitions on the target: system mountpoints are a hard no;
# other mounts (e.g. an auto-mounted USB) are unmounted below.
UNMOUNT=""
while read -r name mp; do
    [ -z "$mp" ] && continue
    if [ "$mp" = "[SWAP]" ]; then
        echo "error: $DEV is in use as swap (/dev/$name) — refusing" >&2
        exit 1
    fi
    case "$mp" in
        /|/usr|/usr/*|/var|/var/*|/etc|/etc/*|/home|/home/*|/root|/root/*|/opt|/opt/*|/srv|/srv/*|/boot|/boot/*)
            echo "error: $DEV has a system mountpoint ($mp on /dev/$name) — refusing" >&2
            exit 1
            ;;
    esac
    UNMOUNT="$UNMOUNT $mp"
done <<EOF
$(lsblk -ln -o NAME,MOUNTPOINT "$DEV")
EOF

# --- Confirmation -------------------------------------------------------
if [ "$YES" -ne 1 ]; then
    echo ""
    echo "ALL DATA on $DEV ($SIZE) will be DESTROYED and replaced with the CCPM64 install image."
    echo "To confirm, type the device name ($BASE) exactly, or Ctrl-C to abort:"
    read -r -p "> " ANSWER || { echo "aborted"; exit 1; }
    if [ "$ANSWER" != "$BASE" ]; then
        echo "aborted (typed '$ANSWER', expected '$BASE')" >&2
        exit 1
    fi
fi

# --- Unmount, write, sync -----------------------------------------------
for mp in $UNMOUNT; do
    echo "unmounting $mp ..."
    umount "$mp"
done

echo "writing $IMG to $DEV ..."
dd if="$IMG" of="$DEV" bs=4M status=progress conv=fsync
sync

echo ""
echo "Done. $DEV now holds the CCPM64 install image."
if [ "$DISK_MODE" -eq 1 ]; then
    echo "Boot from this drive (UEFI, Secure Boot off)."
    echo "The OS will use the FAT16 filesystem on this drive (persistent)."
else
    echo "Boot from this USB stick (UEFI, Secure Boot off)."
    echo "The OS uses the FAT16 filesystem on the stick via the USB driver (persistent)."
fi
