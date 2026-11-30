//! COM1 serial port (16550 UART) driver.
//!
//! Wraps the `uart_16550` crate's [`uart_16550::SerialPort`].
//!
//! # Baud rate note
//!
//! `uart_16550` 0.3's `SerialPort::init()` hard-codes 38400 baud, so it
//! is *not* used here. Instead `Serial::new()` programs the UART
//! directly (via `x86_64` port I/O) for **9600 baud, 8 data bits, no
//! parity, 1 stop bit (8N1), FIFO enabled** (14-byte trigger, TX/RX
//! queues cleared), interrupts disabled (polling BIOS), DTR/RTS set and
//! OUT2 enabled — the same register sequence as the crate's `init()`,
//! with divisor 12 (115200 / 9600) instead of 3. `SerialPort` itself
//! is then used only for sending/receiving bytes.
//!
//! # Byte handling note
//!
//! `SerialPort::send()` treats 0x08 / 0x7F specially (it emits a
//! space-erase sequence for terminals). This BIOS must move bytes
//! verbatim (CP/M programs and binary transfers depend on it), so
//! [`Serial::write_byte`] uses `send_raw()` instead.

use uart_16550::SerialPort;
use x86_64::instructions::port::Port;

/// COM1 base I/O port.
pub const COM1_BASE: u16 = 0x3F8;

/// Line-status register offset from the base port.
const LINE_STATUS: u16 = COM1_BASE + 5;

/// Serial port wrapper (COM1).
pub struct Serial {
    port: SerialPort,
}

impl Serial {
    /// Create the COM1 port and initialise it for 9600 baud, 8N1,
    /// FIFO enabled, interrupts disabled (polling).
    ///
    /// # Safety
    ///
    /// The caller must be running on x86 hardware where port `0x3F8`
    /// is a 16550-compatible UART, with permission to do port I/O.
    /// Calling this on the host (e.g. under `cargo test`) would execute
    /// `in`/`out` instructions; do not call it in host tests.
    pub fn new() -> Self {
        let mut port = unsafe { SerialPort::new(COM1_BASE) };

        // Program the UART directly for 9600 8N1, FIFO on.
        // (See the module docs: uart_16550's init() is 38400-only.)
        unsafe {
            let mut int_en: Port<u8> = Port::new(COM1_BASE + 1);
            let mut line_ctrl: Port<u8> = Port::new(COM1_BASE + 3);
            let mut fifo_ctrl: Port<u8> = Port::new(COM1_BASE + 2);
            let mut modem_ctrl: Port<u8> = Port::new(COM1_BASE + 4);
            let mut data: Port<u8> = Port::new(COM1_BASE);

            // Disable interrupts.
            int_en.write(0x00);
            // Enable DLAB (divisor latch access).
            line_ctrl.write(0x80);
            // Divisor 12 = 115200 / 9600 (DLL then DLM).
            data.write(12);
            int_en.write(0x00);
            // Disable DLAB, 8 data bits, no parity, 1 stop bit.
            line_ctrl.write(0x03);
            // Enable FIFO, clear TX/RX queues, 14-byte interrupt trigger.
            fifo_ctrl.write(0xC7);
            // DTR + RTS + OUT2.
            modem_ctrl.write(0x0B);
            // Interrupts stay disabled: this BIOS polls.
            int_en.write(0x00);
        }

        let _ = &mut port;
        Self { port }
    }

    /// Send one byte verbatim (no terminal backspace translation).
    pub fn write_byte(&mut self, b: u8) {
        self.port.send_raw(b);
    }

    /// Send a string, byte by byte.
    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            self.write_byte(b);
        }
    }

    /// Receive one byte, blocking until data arrives.
    pub fn read_byte(&mut self) -> u8 {
        self.port.receive()
    }

    /// True if received data is available (line-status bit 0).
    ///
    /// `SerialPort` keeps its line-status accessor private, so this
    /// reads the line-status register directly.
    pub fn data_ready(&mut self) -> bool {
        let mut line_status: Port<u8> = Port::new(LINE_STATUS);
        unsafe { line_status.read() & 0x01 != 0 }
    }
}

impl core::fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        Serial::write_str(self, s);
        Ok(())
    }
}
