#!/usr/bin/env python3
"""Drive CCPM64's install image in QEMU over the serial console and
assert the expected behaviour. Used by test-install.sh.

Modes (--mode):
  single-drive  only the install image (disk/install.img) as IDE
                index 0. The kernel must find the FAT16 filesystem at
                the fixed install offset (INSTALL_FAT_LBA = 262144) on
                drive 0 and use it persistently: the session writes
                files, and a second boot of the same image must still
                list them.
  usb           the install image as a QEMU USB storage device, no IDE
                drives. The kernel must find the FAT16 filesystem on
                the USB device via the USB driver and use it
                persistently (same write + reboot check as
                single-drive).

In both modes the image is copied to a scratch file first, so the
pristine disk/install.img is never mutated.

Each session sends VER, DIR, MD DEMO, FILEDEMO, DIR DEMO,
TYPE DEMO/NOTES.TXT, COPY README.TXT PERSIST.TXT, DIR, BYE and
asserts the expected strings appear and the kernel did not panic.
The reboot session sends DIR, DIR DEMO, TYPE DEMO/NOTES.TXT, BYE
and asserts PERSIST.TXT and NOTES.TXT survived.

IMPORTANT — UNTESTED PENDING KERNEL CHANGE: both modes depend on the
kernel probing change in crates/kernel/src/disk.rs (probe ATA drives
at INSTALL_FAT_LBA via OffsetDisk, and probe USB devices at the
install offset / sector 0), which does not exist yet. The expected
disk-source strings below (MODE_DISK_MSG) are the INTENDED kernel
boot messages for that change; if the parent's implementation uses
different wording, update MODE_DISK_MSG to match — the persistence
assertions are the load-bearing part. Do not weaken the test to make
it pass without the kernel change.

Exits 0 on success, 1 on failure.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INSTALL_IMG = os.path.join(ROOT, "disk", "install.img")
OVMF_CODE = "/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS = "/usr/share/OVMF/OVMF_VARS_4M.fd"

PROMPT = "C:\\>"

BASE_EXPECTED = [
    ("banner", "CCPM64 0.1.0"),
    ("version", "CCPM64 0.1.0 -- Concurrent DOS, native 64-bit"),
    ("dir readme", "README.TXT"),
    ("dir tick", "TICK.BIN"),
    ("dir filedemo", "FILEDEMO.BIN"),
    ("dir shows new subdir", "DEMO           <DIR>"),
    ("filedemo created subdir", "FILEDEMO: creating /DEMO"),
    ("filedemo wrote file", "FILEDEMO: writing /DEMO/NOTES.TXT"),
    ("filedemo read back", "FILEDEMO: reading it back"),
    ("filedemo done", "FILEDEMO: done"),
    ("filedemo content", "Hello from FILEDEMO!"),
    ("filedemo subdir note", "This file lives in a subdirectory."),
    ("dir demo lists notes", "NOTES.TXT"),
    ("copied file listed", "PERSIST.TXT"),
]

FORBIDDEN = [
    "KERNEL PANIC",
    "panicked",
]

# Intended kernel boot messages for the install probing change (see
# module docstring). Update to match the kernel if its wording differs.
MODE_DISK_MSG = {
    "single-drive": "Disk: ATA FAT16 filesystem found on install image, ATA drive 0 (drive C:)",
    "usb": "Disk: USB FAT16 filesystem found (drive C:)",
}

WRITE_COMMANDS = [
    "VER", "DIR", "MD DEMO", "FILEDEMO", "DIR DEMO",
    "TYPE DEMO/NOTES.TXT", "COPY README.TXT PERSIST.TXT", "DIR", "BYE",
]

REBOOT_COMMANDS = ["DIR", "DIR DEMO", "TYPE DEMO/NOTES.TXT", "BYE"]

REBOOT_EXPECTED = [
    ("copied file survived reboot", "PERSIST.TXT"),
    ("subdir file survived reboot", "NOTES.TXT"),
    ("subdir file content survived", "Hello from FILEDEMO!"),
]


def run_session(label, qemu_args, commands, expected, prompt_timeout=60):
    """Boot QEMU once, run `commands` at the shell, expect BYE to exit.
    Returns (output_text, failures)."""
    vars_copy = f"/tmp/ccpm64-install-test-ovmf-vars-{label}.fd"
    shutil.copyfile(OVMF_VARS, vars_copy)

    cmd = [
        "qemu-system-x86_64",
        "-m", "128",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF_CODE}",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
    ] + qemu_args + [
        "-serial", "stdio",
        "-display", "none",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
    ]
    print(f"[{label}] starting QEMU:", " ".join(cmd))
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        cwd=ROOT,
    )

    output = []
    output_lock = threading.Lock()

    def reader():
        try:
            while True:
                chunk = proc.stdout.read(1)
                if not chunk:
                    break
                with output_lock:
                    output.append(chunk)
        except Exception:
            pass

    threading.Thread(target=reader, daemon=True).start()

    def text():
        with output_lock:
            return b"".join(output).decode("utf-8", "replace")

    def wait_for(needle, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in text():
                return True
            if proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    def send(line):
        print(f"[{label}] >>> {line}")
        try:
            proc.stdin.write((line + "\r").encode())
            proc.stdin.flush()
        except BrokenPipeError:
            pass
        time.sleep(0.5)

    failures = []

    if not wait_for(PROMPT, prompt_timeout):
        print(f"[{label}] FAIL: timed out waiting for the C:\\> prompt")
        print(f"---- [{label}] serial output so far ----")
        print(text())
        proc.kill()
        return text(), ["no C:\\> prompt"]

    print(f"[{label}] OK: C:\\> prompt (boot OK)")
    for line in commands:
        send(line)
        time.sleep(1.0)

    try:
        rc = proc.wait(timeout=15)
        print(f"[{label}] QEMU exited with code {rc}")
        if rc != 1:
            print(f"[{label}] FAIL: expected QEMU exit code 1 (clean shutdown via BYE)")
            failures.append("bad QEMU exit code")
    except subprocess.TimeoutExpired:
        print(f"[{label}] FAIL: QEMU did not exit after BYE")
        proc.kill()
        failures.append("qemu did not exit after BYE")

    out = text()
    print(f"---- [{label}] full serial output ----")
    print(out)
    print(f"---- end of [{label}] serial output ----")

    for name, needle in expected:
        if needle in out:
            print(f"[{label}] OK: {name} ({needle!r} found)")
        else:
            print(f"[{label}] FAIL: {name} ({needle!r} missing)")
            failures.append(name)

    for bad in FORBIDDEN:
        if bad in out:
            print(f"[{label}] FAIL: forbidden string present: {bad!r}")
            failures.append(f"forbidden: {bad}")

    # One C:\> prompt per command that returns to the shell (BYE exits).
    prompts = len(re.findall(r"C:\\>", out))
    if prompts >= len(commands):
        print(f"[{label}] OK: saw {prompts} C:\\> prompts (shell returned after each command)")
    else:
        print(f"[{label}] FAIL: only {prompts} C:\\> prompts (expected >= {len(commands)})")
        failures.append("too few C:\\> prompts")

    return out, failures


def main():
    ap = argparse.ArgumentParser(description="Drive CCPM64 install image in QEMU over serial")
    ap.add_argument("--mode", choices=["single-drive", "usb"], required=True)
    ap.add_argument("--image", default=INSTALL_IMG,
                    help="install image to test (default: disk/install.img)")
    args = ap.parse_args()

    for path in (args.image, OVMF_CODE, OVMF_VARS):
        if not os.path.exists(path):
            print(f"FAIL: missing {path} (run build.sh first)")
            return 1

    disk_msg = MODE_DISK_MSG[args.mode]
    failures = []

    # Work on a scratch copy: the session writes to the disk, and the
    # pristine install image must stay untouched.
    work = f"/tmp/ccpm64-{args.mode}-test.img"
    shutil.copyfile(args.image, work)
    print(f"{args.mode}: testing on scratch copy {work}")

    if args.mode == "single-drive":
        qemu_args = [
            "-drive", f"file={work},format=raw,if=ide,index=0",
        ]
    else:  # usb
        qemu_args = [
            "-usb",
            "-drive", f"id=usbstick,file={work},format=raw,if=none",
            "-device", "usb-storage,drive=usbstick",
        ]

    _, f = run_session(
        args.mode, qemu_args,
        WRITE_COMMANDS,
        BASE_EXPECTED + [("disk source", disk_msg)],
    )
    failures += f

    # Second boot of the SAME image: the written files must survive
    # (proves the filesystem at the install offset / on the USB device
    # is persistent, not the RAM disk).
    if not failures:
        _, f2 = run_session(
            f"{args.mode}-reboot", qemu_args,
            REBOOT_COMMANDS,
            [("disk source", disk_msg)] + REBOOT_EXPECTED,
        )
        failures += f2

    if failures:
        print(f"RESULT: {args.mode} FAIL ({len(failures)} failure(s))")
        return 1
    print(f"RESULT: {args.mode} PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
