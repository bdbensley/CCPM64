//! Dual console: output goes to both the framebuffer and the serial
//! port; input comes from the PS/2 keyboard or the serial port,
//! whichever has data. The serial side is what makes automated QEMU
//! testing possible.

use bios::{FramebufferConsole, KeyEvent, KeyboardState, Ps2Keyboard, Serial};

/// The console interface the kernel (shell + API) uses.
/// Only `write_char` is used directly; the other methods document
/// the full console contract (and are used by the `DualConsole`
/// implementation for the framebuffer/serial split).
#[allow(dead_code)]
pub trait Console {
    /// Blocking read of one byte.
    fn read_char(&mut self) -> u8;
    /// Write one byte.
    fn write_char(&mut self, ch: u8);
    /// True if an input byte is waiting.
    fn char_ready(&mut self) -> bool;
    /// Printer output (routed to the serial port in v1).
    fn list_out(&mut self, ch: u8);
}

pub struct DualConsole {
    serial: Serial,
    fb: FramebufferConsole,
    keyboard: Ps2Keyboard,
    kb_state: KeyboardState,
    /// One-byte input pushback (see `unread`).
    pushback: Option<u8>,
}

impl DualConsole {
    pub fn new(fb: FramebufferConsole) -> Self {
        Self {
            serial: Serial::new(),
            fb,
            keyboard: Ps2Keyboard::new(),
            kb_state: KeyboardState::new(),
            pushback: None,
        }
    }

    /// Write a string directly (early boot, before the kernel API exists).
    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            self.write_char(b);
        }
    }

    /// Poll once for an input byte (serial first, then PS/2
    /// keyboard). Returns None if nothing is waiting. The shell's
    /// line reader uses this and yields the CPU between polls so
    /// background tasks keep running while the user types.
    pub fn try_read_char(&mut self) -> Option<u8> {
        if let Some(b) = self.pushback.take() {
            return Some(b);
        }
        if self.serial.data_ready() {
            return Some(self.serial.read_byte());
        }
        if self.keyboard.data_ready() {
            let scancode = self.keyboard.read_scancode();
            if let Some(event) = self.kb_state.translate(scancode) {
                return match event {
                    KeyEvent::Char(c) => {
                        if (c as u32) < 0x80 {
                            Some(c as u8)
                        } else {
                            None
                        }
                    }
                    KeyEvent::Enter => Some(b'\r'),
                    KeyEvent::Backspace => Some(0x08),
                    KeyEvent::Tab => Some(b'\t'),
                    KeyEvent::Escape => Some(0x1B),
                    KeyEvent::Ignore => None,
                };
            }
        }
        None
    }

    /// Push a byte back into the input stream (read again by the
    /// next `try_read_char`). Used by the shell's foreground-run wait
    /// loop: it peeks at keys to catch Ctrl-C, and pushes back any
    /// other key so the running program can read it.
    pub fn unread(&mut self, b: u8) {
        self.pushback = Some(b);
    }

    /// Clear the screen: the framebuffer grid, plus an ANSI clear
    /// for the serial terminal.
    pub fn clear(&mut self) {
        self.fb.clear();
        self.serial.write_str("\x1B[2J\x1B[H");
    }
}

impl Console for DualConsole {
    /// Blocking read. Polls serial first, then the PS/2 keyboard.
    /// Translates key events to bytes (Enter -> CR, Backspace -> 0x08).
    fn read_char(&mut self) -> u8 {
        loop {
            if self.serial.data_ready() {
                return self.serial.read_byte();
            }
            if self.keyboard.data_ready() {
                let scancode = self.keyboard.read_scancode();
                if let Some(event) = self.kb_state.translate(scancode) {
                    match event {
                        KeyEvent::Char(c) => {
                            // Only ASCII chars fit in a byte.
                            if (c as u32) < 0x80 {
                                return c as u8;
                            }
                        }
                        KeyEvent::Enter => return b'\r',
                        KeyEvent::Backspace => return 0x08,
                        KeyEvent::Tab => return b'\t',
                        KeyEvent::Escape => return 0x1B,
                        KeyEvent::Ignore => {}
                    }
                }
            }
            core::hint::spin_loop();
        }
    }

    /// Write one byte to both the framebuffer and the serial port.
    fn write_char(&mut self, ch: u8) {
        self.serial.write_byte(ch);
        // The framebuffer console handles \r, \n, \t and backspace.
        self.fb.write_char(ch as char);
    }

    fn char_ready(&mut self) -> bool {
        self.serial.data_ready() || self.keyboard.data_ready()
    }

    /// Printer output: routed to the serial port in v1.
    fn list_out(&mut self, ch: u8) {
        self.serial.write_byte(ch);
    }
}
