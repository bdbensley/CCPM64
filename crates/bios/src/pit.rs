//! 8253/8254 Programmable Interval Timer (PIT) driver.
//!
//! Channel 0 is programmed in mode 3 (square-wave generator) as the
//! system tick source for the preemptive scheduler. The PIT input
//! clock is 1.193182 MHz; the divisor is `1193182 / hz`.
//!
//! This module only *compiles* on the host; running it requires real
//! x86 hardware (or QEMU) with port-I/O permission.

use x86_64::instructions::port::Port;

/// PIT channel 0 data port.
const PIT_CH0: u16 = 0x40;
/// PIT command port.
const PIT_CMD: u16 = 0x43;

/// PIT input clock frequency (Hz).
pub const PIT_HZ: u32 = 1_193_182;

/// Program channel 0 for `hz` ticks per second (mode 3, square wave).
/// Returns the divisor actually programmed.
pub fn init(hz: u32) -> u16 {
    let divisor = (PIT_HZ / hz.max(1)) as u16;
    let divisor = divisor.max(1);
    unsafe {
        let mut cmd: Port<u8> = Port::new(PIT_CMD);
        let mut data: Port<u8> = Port::new(PIT_CH0);
        // Channel 0, lobyte/hibyte access, mode 3.
        cmd.write(0x36);
        data.write((divisor & 0xFF) as u8);
        data.write(((divisor >> 8) & 0xFF) as u8);
    }
    divisor
}

/// The actual tick rate for a programmed `divisor`.
pub fn actual_hz(divisor: u16) -> u32 {
    PIT_HZ / divisor.max(1) as u32
}
