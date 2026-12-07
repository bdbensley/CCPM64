#!/usr/bin/env python3
"""Drive CCPM64 in QEMU over the serial console and assert the
expected behaviour. Used by test.sh.

Modes (--mode):
  default  boots disk/boot.img as IDE index 0 and a scratch copy of
           disk/fat.img as IDE index 1 (the session writes to the
           disk: MD DEMO, FILEDEMO's NOTES.TXT — the pristine image
           must stay untouched).
  usb      the same two IDE drives, plus a scratch copy of
           disk/fat.img attached as a QEMU USB storage device
           (UHCI). The session proves the USB drive works as UA::
           DIR UA:, MD/COPY/TYPE on UA:, CD UA: switches the prompt
           to UA:\\>, and a second boot of the same USB image still
           lists the file written in the first session (persistence
           across reboot).

The default session:
  VER, DIR, MD DEMO, DIR, FILEDEMO, DIR DEMO, TYPE DEMO/NOTES.TXT,
  MEM, FILEDEMO x12 (reclamation stress), MEM, RUN TICK, TASK,
  KILL <id>, MEM, BYE
and asserts:
  * boot OK (banner + C:\\> prompt) and the ATA FAT16 disk message,
  * a directory created (DEMO shows as <DIR>),
  * a file written and read back inside that subdirectory
    (FILEDEMO's /DEMO/NOTES.TXT, listed by DIR DEMO and printed by
    TYPE),
  * reclamation: across 12 further FILEDEMO load/exit cycles the
    MEM counters show freed and reused frames rising while
    outstanding frames stay flat (program pages and task stacks
    are returned and reused, not leaked), with no dead task left
    unreaped,
  * two tasks demonstrably ran concurrently: TICK prints "TICK n"
    lines while the shell stays responsive at its prompt, and after
    KILL no further TICK lines appear,
  * the kernel did not panic, and BYE shuts QEMU down cleanly.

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
BOOT_IMG = os.path.join(ROOT, "disk", "boot.img")
FAT_IMG = os.path.join(ROOT, "disk", "fat.img")
WORK_IMG = "/tmp/ccpm64-test-fat.img"
USB_WORK_IMG = "/tmp/ccpm64-test-usb.img"
OVMF_CODE = "/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS = "/usr/share/OVMF/OVMF_VARS_4M.fd"

PROMPT = "C:\\>"
UA_PROMPT = "UA:\\>"

# (name, needle) — each must appear in the serial output.
EXPECTED = [
    ("banner", "CCPM64 0.1.0"),
    ("disk source", "Disk: ATA FAT16 filesystem found (drive C:)"),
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
    ("run tick started", "Started TICK as task "),
    ("task lists tick", "TICK"),
    ("kill stopped", "Task "),
    ("mem stats", "MEM frames"),
]

FORBIDDEN = [
    "KERNEL PANIC",
    "panicked",
]

TICK_RE = re.compile(r"TICK (\d+)")
MEM_RE = re.compile(
    r"MEM frames free-list=(\d+) allocated=(\d+) freed=(\d+) reused=(\d+) "
    r"outstanding=(\d+) tasks-reaped=(\d+) dead-unreaped=(\d+)"
)

USB_QEMU_ARGS = [
    "-usb",
    "-drive", f"id=usbstick,file={USB_WORK_IMG},format=raw,if=none",
    "-device", "usb-storage,drive=usbstick",
]

# USB write session: prove UA: works end to end.
USB_WRITE_COMMANDS = [
    "VER", "DIR", "DIR UA:", "MD UA:/USBDIR", "DIR UA:",
    "COPY README.TXT UA:/HELLO.TXT", "DIR UA:",
    "TYPE UA:/HELLO.TXT", "CD UA:", "DIR", "CD C:", "DIR", "BYE",
]

USB_WRITE_EXPECTED = [
    ("banner", "CCPM64 0.1.0"),
    ("disk source", "Disk: ATA FAT16 filesystem found (drive C:)"),
    ("usb drive found", "Drive UA: USB FAT16 filesystem found"),
    ("usb dir lists readme", "README.TXT"),
    ("usb subdir created", "USBDIR"),
    ("copied file listed on usb", "HELLO.TXT"),
    ("usb file content", "CCPM64 - Concurrent CP/M for 64-bit bare metal"),
    ("ua prompt", "UA:\\>"),
]

# USB reboot session: the file written to UA: must survive.
USB_REBOOT_COMMANDS = ["DIR UA:", "TYPE UA:/HELLO.TXT", "BYE"]

USB_REBOOT_EXPECTED = [
    ("usb drive found", "Drive UA: USB FAT16 filesystem found"),
    ("copied file survived reboot", "HELLO.TXT"),
    ("usb file content survived", "CCPM64 - Concurrent CP/M for 64-bit bare metal"),
]


def qemu_cmd(extra_args, vars_copy):
    return [
        "qemu-system-x86_64",
        "-m", "128",
        "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF_CODE}",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
        "-drive", f"file={BOOT_IMG},format=raw,if=ide,index=0",
        "-drive", f"file={WORK_IMG},format=raw,if=ide,index=1",
    ] + extra_args + [
        "-serial", "stdio",
        "-display", "none",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
    ]


class Session:
    """One QEMU boot: feeds commands over the serial console and
    records everything the kernel prints."""

    def __init__(self, label, extra_args):
        self.label = label
        vars_copy = f"/tmp/ccpm64-test-ovmf-vars-{label}.fd"
        shutil.copyfile(OVMF_VARS, vars_copy)
        cmd = qemu_cmd(extra_args, vars_copy)
        print(f"[{label}] starting QEMU:", " ".join(cmd))
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            cwd=ROOT,
        )
        self.output = []
        self.output_lock = threading.Lock()
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        try:
            while True:
                chunk = self.proc.stdout.read(1)
                if not chunk:
                    break
                with self.output_lock:
                    self.output.append(chunk)
        except Exception:
            pass

    def text(self):
        with self.output_lock:
            return b"".join(self.output).decode("utf-8", "replace")

    def wait_for(self, needle, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in self.text():
                return True
            if self.proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    def send(self, line):
        print(f"[{self.label}] >>> {line}")
        try:
            self.proc.stdin.write((line + "\r").encode())
            self.proc.stdin.flush()
        except BrokenPipeError:
            pass
        time.sleep(0.7)

    def finish_bye(self, failures):
        """Wait for BYE to exit QEMU cleanly (exit code 1)."""
        try:
            rc = self.proc.wait(timeout=15)
            print(f"[{self.label}] QEMU exited with code {rc}")
            if rc != 1:
                print(f"[{self.label}] FAIL: expected QEMU exit code 1 (clean shutdown via BYE)")
                failures.append("bad QEMU exit code")
        except subprocess.TimeoutExpired:
            print(f"[{self.label}] FAIL: QEMU did not exit after BYE")
            self.proc.kill()
            failures.append("qemu did not exit after BYE")

    def check(self, expected, failures):
        out = self.text()
        print(f"---- [{self.label}] full serial output ----")
        print(out)
        print(f"---- end of [{self.label}] serial output ----")
        for name, needle in expected:
            if needle in out:
                print(f"[{self.label}] OK: {name} ({needle!r} found)")
            else:
                print(f"[{self.label}] FAIL: {name} ({needle!r} missing)")
                failures.append(name)
        for bad in FORBIDDEN:
            if bad in out:
                print(f"[{self.label}] FAIL: forbidden string present: {bad!r}")
                failures.append(f"forbidden: {bad}")
        return out

    def check_prompts(self, min_c, min_ua, failures):
        out = self.text()
        n_c = len(re.findall(r"C:\\>", out))
        n_ua = len(re.findall(r"UA:\\>", out))
        if n_c >= min_c:
            print(f"[{self.label}] OK: saw {n_c} C:\\> prompts (expected >= {min_c})")
        else:
            print(f"[{self.label}] FAIL: only {n_c} C:\\> prompts (expected >= {min_c})")
            failures.append("too few C:\\> prompts")
        if n_ua >= min_ua:
            print(f"[{self.label}] OK: saw {n_ua} UA:\\> prompts (expected >= {min_ua})")
        else:
            print(f"[{self.label}] FAIL: only {n_ua} UA:\\> prompts (expected >= {min_ua})")
            failures.append("too few UA:\\> prompts")


def run_default(extra_args):
    """The original two-drive session (VER/DIR/MD/FILEDEMO/RUN
    TICK/TASK/KILL/BYE), unchanged."""
    failures = []
    sess = Session("default", extra_args)

    def tick_count():
        return len(TICK_RE.findall(sess.text()))

    def mem_stats():
        matches = MEM_RE.findall(sess.text())
        if not matches:
            return None
        keys = ("free_list", "allocated", "freed", "reused",
                "outstanding", "tasks_reaped", "dead_unreaped")
        return dict(zip(keys, (int(v) for v in matches[-1])))

    def wait_for_mem(count, timeout=15):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if len(MEM_RE.findall(sess.text())) >= count:
                return True
            if sess.proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    def wait_for_count(needle, count, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if sess.text().count(needle) >= count:
                return True
            if sess.proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    if not sess.wait_for(PROMPT, timeout=60):
        print("FAIL: timed out waiting for the C:\\> prompt")
        print("---- serial output so far ----")
        print(sess.text())
        sess.proc.kill()
        return 1
    print("OK: C:\\> prompt (boot OK)")

    # ---- Filesystem + demo program ----
    for line in ["VER", "DIR", "MD DEMO", "DIR", "FILEDEMO", "DIR DEMO",
                 "TYPE DEMO/NOTES.TXT"]:
        sess.send(line)
        time.sleep(0.5)

    # ---- Reclamation stress: repeated FILEDEMO load/exit cycles ----
    # Baseline after the first FILEDEMO (page tables for the slot
    # exist by now, so outstanding frames should stay flat).
    sess.send("MEM")
    if not wait_for_mem(1):
        print("FAIL: baseline MEM stats missing")
        failures.append("baseline MEM missing")
        base_mem = None
    else:
        base_mem = mem_stats()
        print(f"MEM baseline: {base_mem}")
    stress_cycles = 12
    done_before = sess.text().count("FILEDEMO: done")
    for i in range(stress_cycles):
        sess.send("FILEDEMO")
        # Generous timeout: the shared-CPU host can stall QEMU's
        # vCPU for many seconds; a cycle itself takes under a
        # second of guest time.
        if not wait_for_count("FILEDEMO: done", done_before + i + 1, timeout=60):
            print(f"FAIL: FILEDEMO stress cycle {i + 1} did not finish")
            failures.append("FILEDEMO stress cycle failed")
            break
    sess.send("MEM")
    if base_mem is not None:
        if not wait_for_mem(2):
            print("FAIL: post-stress MEM stats missing")
            failures.append("post-stress MEM missing")
        else:
            after_mem = mem_stats()
            print(f"MEM after stress: {after_mem}")
            if after_mem["outstanding"] == base_mem["outstanding"]:
                print("OK: outstanding frames flat across load/exit cycles")
            else:
                print(f"FAIL: outstanding frames grew {base_mem['outstanding']} -> "
                      f"{after_mem['outstanding']} (program frames leaking)")
                failures.append("outstanding frames grew")
            freed_delta = after_mem["freed"] - base_mem["freed"]
            reused_delta = after_mem["reused"] - base_mem["reused"]
            reaped_delta = after_mem["tasks_reaped"] - base_mem["tasks_reaped"]
            if freed_delta >= stress_cycles and reused_delta >= stress_cycles:
                print(f"OK: frames freed (+{freed_delta}) and reused (+{reused_delta})")
            else:
                print(f"FAIL: freed +{freed_delta}, reused +{reused_delta} "
                      f"(expected >= {stress_cycles} each)")
                failures.append("frames not freed/reused")
            if reaped_delta >= stress_cycles and after_mem["dead_unreaped"] == 0:
                print(f"OK: {reaped_delta} tasks reaped, none left unreaped")
            else:
                print(f"FAIL: tasks reaped +{reaped_delta}, "
                      f"dead-unreaped={after_mem['dead_unreaped']}")
                failures.append("tasks not reaped")

    # ---- Concurrency: RUN TICK in the background ----
    sess.send("RUN TICK")
    # The shell must come back to its prompt while TICK runs.
    if not wait_for_count("Started TICK as task", 1, timeout=60):
        print("FAIL: RUN TICK did not start")
        failures.append("RUN TICK did not start")
    # TICK prints once a second of guest time; wait for several
    # lines while the shell sits idle at the prompt (host stalls
    # can stretch guest seconds, so wait on the lines, not the
    # wall clock).
    deadline = time.time() + 60
    while time.time() < deadline and tick_count() < 3:
        time.sleep(0.2)
    n_ticks = tick_count()
    print(f"TICK lines seen while shell idle: {n_ticks}")
    if n_ticks >= 3:
        print(f"OK: {n_ticks} TICK lines (background task ran concurrently)")
    else:
        print(f"FAIL: only {n_ticks} TICK lines (expected >= 3)")
        failures.append("too few TICK lines")

    # TASK must list TICK; parse its id from the RUN output.
    sess.send("TASK")
    m = re.search(r"Started TICK as task (\d+)", sess.text())
    if m is None:
        print("FAIL: could not find the TICK task id in the output")
        failures.append("no TICK task id")
        tick_id = None
    else:
        tick_id = m.group(1)
        print(f"OK: TICK task id is {tick_id}")

    if tick_id is not None:
        sess.send(f"KILL {tick_id}")
        if not sess.wait_for(f"Task {tick_id} stopped", timeout=30):
            print(f"FAIL: KILL {tick_id} did not report the task stopped")
            failures.append("KILL did not stop TICK")
        # Count TICK lines only after the kill took effect, then wait:
        # no further TICK lines may appear.
        n_before = tick_count()
        time.sleep(2.5)
        n_after = tick_count()
        print(f"TICK lines before KILL wait: {n_before}, after: {n_after}")
        if n_after == n_before:
            print("OK: no TICK lines after KILL (task stopped)")
        else:
            print(f"FAIL: {n_after - n_before} more TICK line(s) after KILL")
            failures.append("TICK kept running after KILL")
        # KILL must also reclaim: TICK's stack and slot frames back.
        sess.send("MEM")
        if not wait_for_mem(3):
            print("FAIL: post-KILL MEM stats missing")
            failures.append("post-KILL MEM missing")
        else:
            kill_mem = mem_stats()
            print(f"MEM after KILL: {kill_mem}")
            if kill_mem["dead_unreaped"] == 0 and kill_mem["free_list"] >= 1:
                print("OK: killed task reaped, its frames back on the free list")
            else:
                print(f"FAIL: dead-unreaped={kill_mem['dead_unreaped']}, "
                      f"free-list={kill_mem['free_list']}")
                failures.append("killed task not reclaimed")

    # ---- Clean shutdown ----
    sess.send("BYE")
    sess.finish_bye(failures)
    sess.check(EXPECTED, failures)
    sess.check_prompts(25, 0, failures)

    if failures:
        print(f"RESULT: default FAIL ({len(failures)} failure(s))")
        return 1
    print("RESULT: default PASS")
    return 0


def run_simple(label, extra_args, commands, expected, min_c, min_ua):
    """A plain session: wait for the prompt, send each command, BYE,
    then check the expected strings and prompt counts."""
    failures = []
    sess = Session(label, extra_args)
    if not sess.wait_for(PROMPT, timeout=60):
        print(f"[{label}] FAIL: timed out waiting for the C:\\> prompt")
        print(f"---- [{label}] serial output so far ----")
        print(sess.text())
        sess.proc.kill()
        return 1, sess.text()
    print(f"[{label}] OK: C:\\> prompt (boot OK)")
    for line in commands:
        sess.send(line)
        time.sleep(0.5)
    sess.finish_bye(failures)
    sess.check(expected, failures)
    sess.check_prompts(min_c, min_ua, failures)
    return (1 if failures else 0), sess.text()


def run_usb():
    """USB mode: write a file to UA:, reboot the same USB image, and
    read it back."""
    # Scratch copies: the sessions write to both disks.
    shutil.copyfile(FAT_IMG, WORK_IMG)
    shutil.copyfile(FAT_IMG, USB_WORK_IMG)
    print(f"testing on scratch FAT image {WORK_IMG} + USB image {USB_WORK_IMG}")

    # 13 commands, 12 return to a prompt (BYE exits): 10 C:\>
    # prompts before the first CD UA:, then 2 UA:\> prompts, then
    # 2 more C:\> prompts after CD C:.
    rc, _ = run_simple(
        "usb-write", USB_QEMU_ARGS, USB_WRITE_COMMANDS,
        USB_WRITE_EXPECTED, min_c=10, min_ua=2,
    )
    if rc != 0:
        print("RESULT: usb FAIL (write session)")
        return 1

    # Second boot of the SAME USB image: the written file must survive
    # (proves the USB filesystem is persistent, not the RAM disk).
    rc, _ = run_simple(
        "usb-reboot", USB_QEMU_ARGS, USB_REBOOT_COMMANDS,
        USB_REBOOT_EXPECTED, min_c=3, min_ua=0,
    )
    if rc != 0:
        print("RESULT: usb FAIL (reboot session)")
        return 1
    print("RESULT: usb PASS")
    return 0


def main():
    ap = argparse.ArgumentParser(description="Drive CCPM64 in QEMU over serial")
    ap.add_argument("--mode", choices=["default", "usb"], default="default",
                    help="default: two IDE drives; usb: + a USB storage device as UA:")
    args = ap.parse_args()

    for path in (BOOT_IMG, FAT_IMG, OVMF_CODE, OVMF_VARS):
        if not os.path.exists(path):
            print(f"FAIL: missing {path} (run build.sh first)")
            return 1

    if args.mode == "usb":
        return run_usb()

    # Default mode: scratch copy of the FAT disk (the session writes
    # to it).
    shutil.copyfile(FAT_IMG, WORK_IMG)
    print(f"testing on scratch FAT image {WORK_IMG}")
    return run_default([])


if __name__ == "__main__":
    sys.exit(main())
