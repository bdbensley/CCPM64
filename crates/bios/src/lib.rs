#![no_std]
//! BIOS — hardware drivers for CCPM64 (bare-metal 64-bit concurrent DOS).
//!
//! Library crate, `no_std` + `alloc`. It compiles for the host (so
//! `cargo test` can exercise the pure logic) and for
//! `x86_64-unknown-none` (nightly).
//!
//! Modules:
//! * [`serial`] — COM1 UART (16550) console.
//! * [`framebuffer`] — pixel-framebuffer text console + pure [`framebuffer::TextGrid`].
//! * [`keyboard`] — PS/2 keyboard, set-1 scancodes, polling.
//! * [`ata`] — ATA PIO disk, LBA28, primary channel.
//! * [`pic`] — 8259 PIC remap + end-of-interrupt.
//! * [`pit`] — 8253/8254 PIT system tick.
//!
//! The hardware modules ([`serial`], [`keyboard::Ps2Keyboard`],
//! [`ata`], [`pic`], [`pit`]) only *compile* on the host; actually
//! running them requires real x86 hardware (or QEMU) and ring 0 /
//! port-I/O permission.
//! The pure logic — [`framebuffer::TextGrid`],
//! [`keyboard::KeyboardState::translate`], and the framebuffer pixel
//! rendering in [`framebuffer::FramebufferConsole`] — is fully
//! host-testable (see the unit tests in each module).

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod ata;
pub mod framebuffer;
pub mod keyboard;
pub mod pic;
pub mod pit;
pub mod serial;

pub use ata::{AtaDisk, AtaError};
pub use framebuffer::{Cell, FramebufferConsole, PixelFormat, TextGrid};
pub use keyboard::{KeyEvent, KeyboardState, Ps2Keyboard};
pub use serial::Serial;
