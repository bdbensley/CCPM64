//! 8259 Programmable Interrupt Controller (PIC) driver.
//!
//! The two cascaded PICs are remapped so hardware IRQs start at
//! vector 0x20 (master, IRQ0-7) and 0x28 (slave, IRQ8-15), clear of
//! the CPU exception vectors. Only IRQ0 (the PIT timer) is unmasked;
//! everything else stays masked.
//!
//! This module only *compiles* on the host; running it requires real
//! x86 hardware (or QEMU) with port-I/O permission.

use x86_64::instructions::port::Port;

/// Master PIC command port.
const PIC1_CMD: u16 = 0x20;
/// Master PIC data port.
const PIC1_DATA: u16 = 0x21;
/// Slave PIC command port.
const PIC2_CMD: u16 = 0xA0;
/// Slave PIC data port.
const PIC2_DATA: u16 = 0xA1;

/// End-of-interrupt command byte.
const EOI: u8 = 0x20;

/// Remap the PICs: master to `offset1`, slave to `offset2` (CCPM64
/// uses 0x20 and 0x28). Masks all IRQs except IRQ0 (timer) on the
/// master, and all IRQs on the slave.
pub fn remap(offset1: u8, offset2: u8) {
    unsafe {
        let mut p1c: Port<u8> = Port::new(PIC1_CMD);
        let mut p1d: Port<u8> = Port::new(PIC1_DATA);
        let mut p2c: Port<u8> = Port::new(PIC2_CMD);
        let mut p2d: Port<u8> = Port::new(PIC2_DATA);

        // ICW1: start initialization, expect ICW4.
        p1c.write(0x11);
        p2c.write(0x11);
        // ICW2: vector offsets.
        p1d.write(offset1);
        p2d.write(offset2);
        // ICW3: master has a slave on IRQ2; slave identity is 2.
        p1d.write(0x04);
        p2d.write(0x02);
        // ICW4: 8086 mode.
        p1d.write(0x01);
        p2d.write(0x01);
        // OCW1 masks: only IRQ0 unmasked on the master, all masked
        // on the slave.
        p1d.write(0xFE);
        p2d.write(0xFF);
    }
}

/// Send an end-of-interrupt for `irq` (0-15). IRQs 8-15 also need an
/// EOI to the slave PIC.
pub fn send_eoi(irq: u8) {
    unsafe {
        if irq >= 8 {
            let mut p2c: Port<u8> = Port::new(PIC2_CMD);
            p2c.write(EOI);
        }
        let mut p1c: Port<u8> = Port::new(PIC1_CMD);
        p1c.write(EOI);
    }
}
