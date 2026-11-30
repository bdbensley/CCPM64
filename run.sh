#!/bin/bash
# Boot CCPM64 in QEMU, interactively.
# Serial console on stdio (type at the C:\> prompt). BYE shuts down.
# Ctrl-A X quits the QEMU monitor if you get stuck.
set -e
cd "$(dirname "$0")"
./build.sh
exec ./target/debug/runner
