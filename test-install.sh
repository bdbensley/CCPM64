#!/bin/bash
# QEMU verification for the install path (disk/install.img).
# Builds everything, then proves, in QEMU:
#   (b) single-drive boot: only install.img as IDE index 0 — the
#       kernel finds the FAT16 filesystem at the fixed install offset
#       (INSTALL_FAT_LBA = 262144) on drive 0, uses it persistently
#       (write a file, reboot, it is still there), and DIR/TYPE/
#       FILEDEMO work.
#   (c) USB boot: install.img as a QEMU USB storage device, no IDE
#       drives — the kernel finds the FAT16 filesystem on the USB
#       device via the USB driver and uses it persistently (write a
#       file, reboot, it is still there), and DIR/TYPE/FILEDEMO work.
# The classic two-drive setup is covered by test.sh (a).
# Exits 0 on success, non-zero on failure.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/install_test.py --mode single-drive
python3 tests/install_test.py --mode usb
echo "RESULT: test-install.sh PASS (single-drive + usb)"
