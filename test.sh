#!/bin/bash
# Automated QEMU test for CCPM64.
# Builds everything, boots QEMU headless, drives the OS over the
# serial console (VER, DIR, MD, FILEDEMO, RUN TICK, TASK, KILL, BYE),
# and asserts the expected output. Exits 0 on success, non-zero on
# failure.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/drive_test.py --mode default
python3 tests/drive_test.py --mode usb
echo "RESULT: test.sh PASS (default + usb)"
