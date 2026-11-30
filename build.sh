#!/bin/bash
# Build everything for CCPM64.
# Order matters: the tick/filedemo binaries must exist before the FAT
# disk image is built (mkfat seeds them into it), the disk image must
# exist before the kernel builds (the kernel embeds it for the RAM-disk
# fallback), and the kernel must exist before the runner builds the
# UEFI image.
set -e
cd "$(dirname "$0")"
source ~/.cargo/env
mkdir -p disk

OBJCOPY="$HOME/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-objcopy"

echo "== tick + filedemo programs (flat binaries) =="
# relocation-model=static: programs are flat binaries with no dynamic
# linker, so they must not use GOT/PIE indirection (a PIE binary would
# load function addresses from an all-zero GOT and jump to 0).
RUSTFLAGS="-C link-arg=-Tcrates/tick/link.ld -C relocation-model=static" cargo +nightly build --target x86_64-unknown-none -p tick
"$OBJCOPY" -O binary target/x86_64-unknown-none/debug/tick disk/tick.bin
echo "   disk/tick.bin ($(stat -c%s disk/tick.bin) bytes)"
RUSTFLAGS="-C link-arg=-Tcrates/filedemo/link.ld -C relocation-model=static" cargo +nightly build --target x86_64-unknown-none -p filedemo
"$OBJCOPY" -O binary target/x86_64-unknown-none/debug/filedemo disk/filedemo.bin
echo "   disk/filedemo.bin ($(stat -c%s disk/filedemo.bin) bytes)"

echo "== FAT16 disk image =="
cargo run -q -p mkfat -- disk/fat.img disk/tick.bin:/TICK.BIN disk/filedemo.bin:/FILEDEMO.BIN

echo "== kernel + UEFI boot image =="
cargo +nightly build -p runner
./target/debug/runner --image-only

echo "== install image =="
cargo run -q -p mkinstall -- disk/boot.img disk/fat.img disk/install.img

echo "Build complete: disk/boot.img, disk/fat.img, disk/install.img"
