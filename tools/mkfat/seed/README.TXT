CCPM64 - Concurrent CP/M for 64-bit bare metal
=============================================

CCPM64 is a bare-metal 64-bit concurrent DOS: a CP/M-compatible
operating system rewritten natively for x86-64, with preemptive
multitasking, a FAT16 filesystem, and a command shell.

This disk image is a 16 MiB FAT16 volume (32768 sectors of 512
bytes, 1 sector per cluster) built by the mkfat host tool.

Boot it under QEMU or write it to a USB stick and boot it on
real hardware. Type HELP at the shell prompt to get started.
