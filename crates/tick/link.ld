/* Linker script for the TICK demo program (CCPM64 program slot 0).
 *
 * Programs are flat binaries loaded at a slot base address. Slot 0
 * is 0x400000; the entry (_start) is at 0x400100, leaving
 * 0x400000..0x400100 as the "zero page" (command tail at +0x80).
 * The kernel jumps to _start with RBX = the API entry address and
 * RSP = the top of the task's stack.
 */

ENTRY(_start)

SECTIONS {
    . = 0x400100;

    .text : {
        /* _start must be first: the kernel jumps to the load address. */
        KEEP(*(.text._start))
        *(.text)
        *(.text.*)
    }

    .rodata : {
        *(.rodata)
        *(.rodata.*)
    }

    .data : {
        *(.data)
        *(.data.*)
    }

    .bss : {
        *(.bss)
        *(.bss.*)
        *(COMMON)
    }
}
