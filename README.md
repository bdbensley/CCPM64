# CCPM64 — Concurrent DOS, native 64-bit

A bare-metal, 64-bit, **concurrent** DOS (DR-DOS-inspired), written
mostly in Rust, booting from UEFI. It is the successor to
[cpm64-native](../cpm64-native/) (a native 64-bit CP/M): same boot
and driver patterns, but with two things cpm64-native did not have —
**preemptive multitasking** and a **hierarchical filesystem**.

- **Concurrency:** IDT + 8259 PIC + 8253 PIT timer interrupt at
  100 Hz, preemptive round-robin scheduler, tasks with separate
  64 KiB stacks, context switch in assembly. The shell and a
  background `TICK` counter run at the same time; `TASK` lists
  tasks, `RUN <prog>` starts one in the background, `KILL <id>`
  stops one.
- **Filesystem:** a real **FAT16** filesystem on the disk image,
  with true directories — `MD`/`CD`/`RD`, paths with `/`
  separators, `DIR` showing `<DIR>` entries, files living inside
  subdirectories. No flat CP/M-style filesystem.
- **USB storage:** a UHCI (USB 1.1) host driver with Mass Storage
  Bulk-Only Transport and SCSI, mounting FAT16 USB sticks as
  drives **UA:** and **UB:** — `DIR UA:`, `COPY README.TXT
  UA:/HELLO.TXT`, and so on. The ATA disk stays **C:**.
- **Install path:** a GPT `disk/install.img` (EFI system partition
  + FAT16 filesystem at a fixed LBA) with `install-usb.sh` /
  `install-disk.sh` to write it to a real stick or disk — the
  kernel finds the filesystem on the stick at runtime through the
  USB driver, so writes persist across reboots.
- **Shell:** `DIR [path]`, `CD`, `MD`, `RD`, `TYPE`, `DEL`, `REN`,
  `COPY`, `CLS`, `TASK`, `MEM`, `RUN`, `KILL`, `HELP`, `VER`, `BYE`/`EXIT`.
  Paths accept drive prefixes (`C:`, `UA:`, `UB:`); each drive
  remembers its own current directory, like DOS.
- **Kernel API for programs:** open/read/write/close with paths,
  mkdir/chdir, spawn task, sleep/yield, exit — see
  `crates/ccpm64-sys/`.

## Layout

```
crates/
  kernel/       The kernel: boot, memory (frame allocator with
                free list + heap), disk selection, shell System
                impl, kernel API entry, program loading (slots
                with frame reclamation)
  bios/         Hardware drivers: serial COM1, framebuffer, PS/2
                keyboard, ATA PIO disk, 8259 PIC, 8253 PIT
  usb/          UHCI (USB 1.1) host controller, USB enumeration,
                Mass Storage Bulk-Only Transport + SCSI (no_std)
  fatfs/        FAT16 filesystem (no_std + alloc, host-testable)
  sched/        Preemptive round-robin scheduler + IDT
  shell/        The DOS-like command shell (no_std + alloc)
  ccpm64-sys/   User library for native programs
  tick/         Demo: background tick counter (RUN TICK)
  filedemo/     Demo: writes/reads a file inside a subdirectory
  runner/       Builds the UEFI boot image, launches QEMU
tools/
  mkfat/        Builds the 16 MiB FAT16 disk image (seeded)
  mkinstall/    Builds the GPT install image (EFI + FAT16 at a
                fixed LBA)
disk/           boot.img (UEFI), fat.img (FAT16), install.img (GPT),
                tick.bin, filedemo.bin
tests/
  drive_test.py     Automated QEMU session (used by test.sh)
  install_test.py   Automated QEMU session for install.img
                    (used by test-install.sh)
install-usb.sh  Write install.img to a USB stick (with safety checks)
install-disk.sh Write install.img to a disk (with safety checks)
```

## Build / run / test

```sh
./build.sh        # programs -> FAT image -> kernel -> UEFI boot image
                  # (+ install.img)
./run.sh          # build, then boot interactively in QEMU (serial on stdio)
./test.sh         # build, then the automated QEMU sessions (default + USB);
                  # prints PASS/FAIL
./test-install.sh # build, then prove install.img boots from a single
                  # IDE drive and from a USB stick, with persistence
                  # across reboot
```

Requirements: Rust 1.99.1 via rustup (`source ~/.cargo/env`),
nightly toolchain, the `x86_64-unknown-none` target, QEMU +
OVMF (`sudo apt install qemu-system-x86 ovmf` if missing).

## Design choices

### Why FAT16 (not FAT32, not a custom filesystem)

FAT16 fits the job and nothing more. The disk is 16 MiB, so a
16-bit FAT is the natural size: 32 KiB of FAT tables, 512 root
entries, 1 sector per cluster, ~32k clusters — small enough that
the whole filesystem driver is one crate (`fatfs`, ~1600 lines)
with no allocation in the hot paths beyond the caller's buffers.
FAT32 would add a second FAT size class, a free-space search
(`FSInfo`), and LFN-adjacent complexity for a 16 MiB disk that
does not need it; the extra code would buy nothing the shell can
use. FAT16 is also the format every other tool on the planet can
read: `mtools`, `mkfs.fat`, Windows, and Linux can all mount
`disk/fat.img` directly, which makes debugging the image trivial
(no custom tooling to inspect it). The cost is the classic FAT16
limits: 8.3 filenames only (no long filenames), 2 GiB max volume
(we use 16 MiB), 512 root-directory entries, and no journaling —
a power cut mid-write can leave a cross-linked file. Those are
documented limits, not surprises.

The on-disk geometry is fixed (see `crates/fatfs/src/lib.rs`):
16 MiB, 32768 sectors, 1 reserved sector, 2 FATs of 128 sectors,
32-sector root directory (512 entries), 1 sector per cluster,
32479 data clusters, first data cluster 2. The BPB is a standard
FAT16 BPB (media 0xF8, volume label `CCPM64 `).

### Scheduler design

- **One timer, one queue.** The PIT fires IRQ0 at 100 Hz. The
  8259 is remapped to vectors 0x20–0x2F and only IRQ0 is unmasked
  (the keyboard stays polled, as in cpm64-native). The IRQ handler
  is a naked function: it pushes all general-purpose registers,
  sends the EOI, calls `timer_tick()` + `schedule_from_irq()`,
  pops, and `iretq`s. There is no separate "scheduler thread" —
  the timer interrupt *is* the scheduler.
- **Round-robin, fixed quantum.** Each tick, the running task is
  preempted and the next Ready task runs. There are no priorities
  in v1; the quantum is one tick (10 ms). A task that blocks on
  `sleep(n)` is not scheduled until its wake tick; `yield_now()`
  gives up the rest of its quantum voluntarily.
- **Tasks are cheap structs.** `MAX_TASKS = 8`, each with a
  64 KiB heap stack. A task is a saved stack pointer + a small
  state machine (Ready / Running / Blocked / Dead). Fresh tasks
  get a fabricated context whose return address is
  `task_trampoline`, which enables interrupts and then calls the
  task's start function — fresh tasks inherit IF=0 from the
  switching context (the IRQ handler or `start()`), so the
  trampoline's `sti` is what makes the timer fire again after the
  first fresh task runs. Without it, the first task switch would
  be the last.
- **One lock, no lock in the handler.** All scheduler state lives
  behind a single `spin::Mutex<Scheduler>`. The IRQ handler runs
  with IF=0, so it can take that lock without deadlocking against
  code that takes it with interrupts disabled — and every
  scheduler entry point that can run with IF=1 (`sleep`,
  `yield_now`, `spawn`, `kill`) disables interrupts first
  (`without_interrupts`). The handler itself takes no other lock.
- **Programs are tasks.** `RUN <prog>` loads a flat binary into
  one of 4 program slots (1 MiB stride, slot base
  `0x400000 + i * 0x100000`, entry at base + `0x100`), then spawns
  a task whose start function jumps to the program entry with RBX
  = the kernel API entry and RSP = the task's stack top. A bare
  `ret` in a program (or API function 0) ends the task. One
  instance per program at a time (a binary is linked at its slot
  address and cannot be relocated); a slot is freed when its task
  is observed dead. `RUN` of a program that is already running is
  refused with `Program already running`.
- **The shell is a task too.** It is the first task the scheduler
  starts. It blocks on input by polling the console and yielding
  between polls, so background tasks keep running while the user
  types. A foreground program runs as a task the shell waits on;
  Ctrl-C kills it (other keys are pushed back unread so the
  program itself can read them).
- **Dead tasks are reaped, not leaked.** A task that exits marks
  itself Dead and switches away; its stack cannot be freed on its
  own exit path (it is running on it), so the next task-context
  safe point — `spawn`, `kill`, the idle loop, or the shell's
  TASK/MEM commands — extracts dead tasks from the table and drops
  them, returning their 64 KiB stacks and name strings to the
  heap. The timer handler never reaps (it must stay
  allocation-free). The current task and the idle task are never
  reaped, and `kill` refuses the idle task.

### Memory reclamation

Program pages and task stacks are returned and reused across
load/exit cycles:

- The frame allocator (`crates/kernel/src/memory.rs`) keeps a
  free list of returned single frames. `allocate_frame` serves
  the free list first, so a program page freed at exit is the
  next load's page. `deallocate_frame` rejects frames outside
  the managed regions and double frees. Contiguous allocations
  (heap, USB DMA pool) are boot-time only and still come from the
  bump cursor.
- Each program slot tracks the frames backing its pages
  (`LoadedProgram` in `crates/kernel/src/program.rs`). When the
  slot's task dies, the slot reaper unmaps those pages and
  returns exactly the frames the mapper unmaps. A load that
  fails partway (out of frames, map error, spawn failure) frees
  everything it mapped before returning.
- Reaping runs at safe points under the spawn lock: before a
  spawn allocates anything, after a foreground program exits,
  after a kill, and from TASK/MEM. Page-table frames for the
  slot regions persist across loads (bounded: the four slots
  share two 2 MiB regions), so after warmup the outstanding
  frame count stays flat across cycles.
- The shell's `MEM` command prints the counters (free-list,
  allocated, freed, reused, outstanding frames; tasks reaped;
  dead-unreaped), and the QEMU test asserts them across 12
  FILEDEMO load/exit cycles: freed and reused rise, outstanding
  stays flat, no dead task is left unreaped.

### Lock discipline (kernel globals)

The filesystem, console, current directory, handle table, and
loader state live in globals behind spin Mutexes. The rules are
in `crates/kernel/src/system.rs`: the console and the filesystem
are never held at the same time, neither is ever held across a
yield, and the filesystem lock is always taken before the
handle-table lock. The timer handler takes no locks at all.

### Disk selection

At boot the kernel probes, in order: ATA drive 1 sector 0, ATA
drive 0 sector 0, ATA drive 0 at the install offset
(`INSTALL_FAT_LBA` = 262144), ATA drive 1 at the install offset,
then each enumerated USB mass-storage device — sector 0, then the
install offset. At most one ATA filesystem is mounted (the first
hit wins); up to two USB filesystems are mounted. If nothing is
found at all, the kernel falls back to the FAT image compiled into
it as a RAM disk. The first filesystem mounted becomes **C:**,
the USB ones become **UA:** and **UB:** in enumeration order
(root-hub port order). Each drive remembers its own current
directory; a drive-qualified `CD` (`CD UA:`) switches the current
drive. Programs are loaded from C: only.

The two-drive QEMU setup (`disk/boot.img` + `disk/fat.img`) is
the normal path; the RAM disk is the fallback for booting with no
disk at all. RAM-disk writes are lost on reboot.

### USB storage (UHCI + BOT + SCSI)

`crates/usb/` is a `no_std` driver for the UHCI (USB 1.1)
controller QEMU provides on the `piix3-usb` root hub
(`-usb` / `-device piix3-usb-uhci`). The layers, bottom to top:

- **PCI discovery** (`pci.rs`): config-space scan (bus 0) for
  class `0x0C`/subclass `0x03`/prog-if `0x00`, reads the I/O BAR
  (BAR4), enables I/O space + bus mastering. No hardcoded slot.
- **UHCI** (`uhci.rs`): frame list (1024 entries, 4 KiB), a single
  control/bulk queue head, transfer descriptors, HCRESET/GRESET
  bring-up, root-hub port reset/enable, control transfers (SETUP /
  DATA / STATUS with the spec toggle rules) and bulk IN/OUT
  chunked by max-packet, with per-endpoint data toggles. TD
  completion is polled with a timeout; on timeout the TDs are
  deactivated and unlinked and the DMA is not reused until two
  frames have passed. Delays use the FRNUM frame counter once the
  controller is running.
- **Enumeration** (`descriptors.rs`, `storage.rs`): 8-byte then
  18-byte device descriptor, SET_ADDRESS, full configuration
  descriptor, SET_CONFIGURATION, then INQUIRY (must be a direct-
  access device), TEST UNIT READY retries, and READ CAPACITY.
  Only 512-byte-block devices are accepted; up to 2 devices
  (root-hub port order). Non-mass-storage devices are skipped.
- **Bulk-Only Transport** (`bot.rs`): CBW (31 bytes, `USBC`) /
  CSW (13 bytes, `USBS`) framing with tag, status, and residue
  checks. On a stall, Clear Feature (ENDPOINT_HALT) + one retry,
  then Mass Storage Reset + clear both halts.
- **SCSI** (`scsi.rs`): INQUIRY, TEST UNIT READY, READ CAPACITY
  (10), READ (10), WRITE (10); multi-sector commands chunked at
  32 sectors.
- **Block device** (`storage.rs`): `UsbMassStorage` implements
  `fatfs::Disk` (single-sector READ(10)/WRITE(10)); the existing
  FAT16 driver mounts on top of it unchanged.

The driver never allocates DMA memory: the kernel provides a
4 KiB-aligned frame list and a page-aligned 64 KiB DMA pool as
statics, plus the physical-memory offset for virt→phys
translation; all TD/QH pointers are physical. The controller
state lives behind a `spin::Mutex`, so the two storages from one
enumeration serialise on it; transfers are polling-only, never
in interrupt context. Enumeration happens once at boot, after ATA
probing and before the scheduler starts; if no UHCI controller
or no USB device is present, boot continues without USB.

One performance note, found by testing: the FAT16 driver reads
a directory one entry at a time and re-reads the sector for
every slot, so a root listing issued 512 reads for 32 distinct
sectors. On ATA that is invisible (microseconds per read); on
USB 1.1, where each read is a full BOT transfer with several TD
chains and frame delays, it cost ~10 s per `DIR`. The FAT16
driver therefore keeps a single-sector read cache (write-through
on a write to the cached sector, so it never returns stale data);
a root listing now issues 32 reads and takes well under a second.

### Install path

`./build.sh` also builds `disk/install.img` (144 MiB GPT, via
`tools/mkinstall`): partition 1 is the EFI system partition
(holding the UEFI boot image), partition 2 is the 16 MiB FAT16
filesystem at fixed LBA 262144 (`INSTALL_FAT_LBA` in
`crates/fatfs/src/lib.rs`, shared by the builder and the kernel
probe). To write it to real hardware:

```sh
./install-usb.sh /dev/sdX    # USB stick (asks you to type the device back)
./install-disk.sh /dev/sdX   # internal disk, same safety checks
```

Both scripts show `lsblk` first, refuse system/root disks, and
require typing the device name back (or `--yes`). The kernel
finds the filesystem on the stick at runtime through the USB
driver — `Disk: USB FAT16 filesystem found (drive C:)` at boot —
so files written on a real stick persist across reboots; the
RAM-disk fallback only applies when no physical filesystem is
found at all. See `test-install.sh` for the QEMU proof (single
IDE drive + USB stick, write a file, reboot, read it back).

## The kernel API (for programs)

Programs are `no_std` Rust binaries linked at their slot address
(see `crates/tick/link.ld`). The kernel jumps to `_start` with
RBX = the API entry and RSP = the task stack top. `ccpm64-sys`
wraps the raw calls; the function numbers are:

| #  | Function | Arguments |
|----|----------|-----------|
| 0  | exit | — (never returns) |
| 1  | print_char | ch |
| 2  | print_str | NUL-terminated string |
| 3  | read_char | — (blocks, yields while waiting) |
| 4  | read_line | buf, len |
| 5  | open | path, mode (0 read, 1 write, 2 read/write) |
| 6  | read | handle, buf, len |
| 7  | write | handle, buf, len |
| 8  | close | handle |
| 9  | mkdir | path |
| 10 | chdir | path |
| 11 | getcwd | buf, len |
| 12 | spawn | program, args |
| 13 | sleep | ticks (100 = 1 second) |
| 14 | yield | — |
| 15 | get_ticks | — |
| 16 | delete | path |
| 17 | rename | old, new |

Failures return `u64::MAX` (`API_ERROR`). Paths are resolved
against the current directory of the named drive (or the current
drive when no `C:`/`UA:`/`UB:` prefix is given), are
case-insensitive, and use `/` separators. Programs must be built
static/non-PIE (`-C relocation-model=static`): a PIE flat binary
triple-faults because the GOT is zeros — the same gotcha as
cpm64-native.

## Verification

- **Host tests** (`cargo test -Z bindeps -p bios -p fatfs -p sched
  -p shell -p usb`): 137 tests, all passing — bios 22 (serial/keyboard/ATA
  drivers), fatfs 18 (format/mount, nested dirs, subdir file
  roundtrip, streaming I/O, delete/rename/rmdir, invalid names,
  free-space accounting, multi-cluster files, overwrite truncation,
  and the sector-cache test: a root listing reads each sector
  once, and a write stays visible),
  sched 6 (round-robin selection, dead-task extraction reaping
  only unprotected dead tasks, free slots coming from empty slots
  only), shell 54 (every
  command including MEM, path resolution, program lookup, task listing, plus 10
  drive tests: `C:`/`UA:`/`UB:` prefixes, cross-drive COPY, drive
  switching, invalid drive), usb 37 (PCI discovery, UHCI TD/QH
  layout and toggles, descriptor parsing and interface selection,
  CBW/CSW framing and error handling, SCSI CDBs and capacity
  parsing). The kernel binary and `ccpm64-sys` define their own
  `#[panic_handler]`, so they cannot be `cargo test`ed (the test
  harness would bring a second panic handler); they are verified by
  the QEMU test instead — the same split cpm64-native uses.
- **`./test.sh`** boots the real kernel in QEMU with OVMF and
  drives it over the serial console, in two modes. Default mode
  asserts: boot OK and the ATA FAT16 disk message; `MD DEMO`
  shows as `<DIR>`; `FILEDEMO` creates `/DEMO/NOTES.TXT` and
  reads it back (also listed by `DIR DEMO` and printed by
  `TYPE`); `RUN TICK` prints at least 3 `TICK n` lines while the
  shell stays responsive at its prompt (concurrency); `TASK`
  lists TICK; after `KILL`, no further TICK lines appear; `BYE`
  shuts QEMU down cleanly; no kernel panic. USB mode attaches a
  FAT16 image as a USB storage device and asserts: `Drive UA:
  USB FAT16 filesystem found`, `DIR UA:` lists the stick,
  `MD UA:/USBDIR` + `COPY README.TXT UA:/HELLO.TXT` +
  `TYPE UA:/HELLO.TXT` work, `CD UA:` switches the prompt to
  `UA:\>`, and a second boot of the same USB image still lists
  `HELLO.TXT` (persistence across reboot). Both sessions run
  against scratch copies, so the pristine images are never
  mutated. The default session also runs a reclamation stress:
  a baseline `MEM`, 12 further FILEDEMO load/exit cycles, then
  `MEM` again — asserting freed and reused frames rose,
  outstanding frames stayed flat, 12 tasks were reaped with none
  left unreaped, and after `KILL` the killed task's frames are
  back on the free list.
- **`./test-install.sh`** verifies `disk/install.img`: GPT
  validity (primary + backup header and entry CRCs, FAT16 BPB at
  LBA 262144), then two QEMU boots — install.img as the single
  IDE drive, and install.img as a USB storage device with no IDE
  drives — each asserting the kernel finds the filesystem at the
  install offset, `FILEDEMO` works, a copied file survives a
  reboot of the same image, and `BYE` exits cleanly.

## Honest limits

- **Untested on real hardware.** Verified in QEMU only. The
  UEFI boot, ATA PIO driver, and PS/2 keyboard are the same
  patterns cpm64-native used in QEMU; nothing here has touched a
  real machine, a real disk, or a real USB stick. The
  `install-usb.sh` / `install-disk.sh` dd step cannot be tested
  end-to-end in this VM (no block devices); only their refusal
  paths were verified.
- **UHCI only — USB 1.1 speeds (~12 Mbps).** No EHCI/xHCI, so no
  USB 2.0/3.0 speeds and no USB 3-only devices. No low-speed
  devices, no USB hubs, no isochronous transfers, one controller,
  max 2 devices, 512-byte blocks only. Enumeration happens once
  at boot; there is no hot-plug — a stick inserted after boot is
  not seen until the next boot.
- **No SMP.** One CPU. The scheduler is a single-CPU round-robin;
  there is no locking for multiple cores and no AP startup.
- **Ring 0 only.** Programs run in ring 0 in the same address
  space as the kernel. A buggy program can corrupt the kernel or
  the filesystem. There is no memory protection, no per-task
  address space, and no privilege separation.
- **FAT16 limits.** 8.3 filenames only, no long filenames, no
  journaling, 512 root entries, 16 MiB volume. A power cut
  mid-write can corrupt the filesystem. The driver also only
  accepts its own exact BPB geometry (`bpb_is_fat16` in
  `crates/fatfs/src/lib.rs`) — a stick formatted by another tool
  will not mount; use `install.img` or `disk/fat.img`.
- **One instance per program, fixed slots.** A program binary is
  linked at its slot address (TICK at slot 0, FILEDEMO at slot 1),
  so `RUN TICK` while TICK is already running is refused, and the
  kernel maps program names to slots (`slot_for_program` in
  `crates/kernel/src/program.rs`) — a program for an unknown slot
  cannot run. To add a program, link it at a free slot address and
  add its name to that table. Programs are limited to 64 KiB, 4
  concurrent programs max, 8 tasks max, 16 open files kernel-wide
  (handles are global, not per-task).
- **Reclamation bounds.** Task stacks and program frames are
  reaped and reused (see Memory reclamation above), so repeated
  load/exit cycles do not consume fresh memory. What remains
  permanent by design: the heap and USB DMA pool frames, and the
  page-table frames for the program-slot regions (bounded, shared
  across loads). A dead task's stack is freed at the next reap
  safe point (spawn, kill, idle loop, TASK/MEM) rather than on its
  own exit path, and a background program's code frames are freed
  at the next spawn/TASK/MEM after it exits — bounded by the 8
  task slots and 4 program slots, never unbounded.
- **No clock, no IDT for keyboard.** The timer is the only
  interrupt; the keyboard is polled. There is no real-time clock,
  no date/time, and no interrupt-driven input.

## License

CCPM64 is dual-licensed under the MIT License and the Apache
License, Version 2.0. You may use, modify, and distribute it
under the terms of either license — see `LICENSE-MIT` and
`LICENSE-APACHE`. Copyright (c) 2026 Brett Bensley.
