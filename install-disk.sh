#!/bin/bash
# Write the CCPM64 install image (disk/install.img) to an internal
# SATA drive. Same script as install-usb.sh, with --disk: same safety
# checks (refuses system disks, requires confirmation), same dd.
#
# Usage: ./install-disk.sh /dev/sdX [--yes]
set -euo pipefail
exec "$(dirname "$0")/install-usb.sh" --disk "$@"
