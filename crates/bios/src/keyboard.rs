//! PS/2 keyboard driver (polling, set-1 scancodes).
//!
//! [`KeyboardState::translate`] is pure logic — feed it scancode bytes
//! and it returns [`KeyEvent`]s — and is fully host-testable.
//! [`Ps2Keyboard`] is the thin hardware wrapper: it reads the status
//! port (`0x64`, bit 0 = output buffer full) and the data port
//! (`0x60`) via the `x86_64` crate's [`Port`].
//!
//! Layout is US QWERTY. Letters honour Shift XOR Caps Lock; the digit
//! row and punctuation honour Shift. Extended (`0xE0`) codes are
//! ignored (arrow keys, etc. produce no event in this BIOS).

use x86_64::instructions::port::Port;

/// Status port for the PS/2 controller.
pub const PS2_STATUS_PORT: u16 = 0x64;
/// Data port for the PS/2 controller.
pub const PS2_DATA_PORT: u16 = 0x60;

/// An event produced by a key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    /// A printable character.
    Char(char),
    Backspace,
    Enter,
    Tab,
    Escape,
    /// The scancode produced no event (release, modifier, unknown,
    /// or extended key). `translate` returns `None` for these rather
    /// than `Some(Ignore)`; this variant exists for callers that want
    /// an explicit "nothing" value.
    Ignore,
}

/// Modifier / prefix state for scancode translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyboardState {
    /// Either Shift key is currently held.
    pub shift: bool,
    /// Caps Lock is toggled on.
    pub caps_lock: bool,
    /// An `0xE0` extended prefix was seen; the next byte is extended.
    pub extended: bool,
    // Track the two Shift keys separately so releasing one while the
    // other is still held does not clear `shift`.
    left_shift: bool,
    right_shift: bool,
}

impl KeyboardState {
    pub fn new() -> Self {
        KeyboardState {
            shift: false,
            caps_lock: false,
            extended: false,
            left_shift: false,
            right_shift: false,
        }
    }

    /// Feed one scancode byte; returns an event when a key *press*
    /// produces one.
    ///
    /// Handles: key releases (scancode with bit 7 set), left/right
    /// Shift press/release (`0x2A`/`0x36`, `0xAA`/`0xB6`), Caps Lock
    /// toggle (`0x3A`), the `0xE0` extended prefix (the following code
    /// is treated as extended and ignored), Backspace (`0x0E`), Enter
    /// (`0x1C`), Tab (`0x0F`), Escape (`0x01`), Space (`0x39`),
    /// digits, letters (with Shift/Caps Lock), and US punctuation.
    /// Unknown codes produce `None`.
    pub fn translate(&mut self, scancode: u8) -> Option<KeyEvent> {
        // Extended prefix: the next byte belongs to an extended key.
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }
        if self.extended {
            self.extended = false;
            return None;
        }

        // Key release (bit 7 set).
        if scancode & 0x80 != 0 {
            let code = scancode & 0x7F;
            match code {
                0x2A => {
                    self.left_shift = false;
                    self.shift = self.left_shift || self.right_shift;
                }
                0x36 => {
                    self.right_shift = false;
                    self.shift = self.left_shift || self.right_shift;
                }
                _ => {}
            }
            return None;
        }

        match scancode {
            0x2A => {
                self.left_shift = true;
                self.shift = true;
                None
            }
            0x36 => {
                self.right_shift = true;
                self.shift = true;
                None
            }
            0x3A => {
                self.caps_lock = !self.caps_lock;
                None
            }
            0x0E => Some(KeyEvent::Backspace),
            0x1C => Some(KeyEvent::Enter),
            0x0F => Some(KeyEvent::Tab),
            0x01 => Some(KeyEvent::Escape),
            0x39 => Some(KeyEvent::Char(' ')),
            code => map_char(code, self.shift, self.caps_lock).map(KeyEvent::Char),
        }
    }
}

/// Map a set-1 make code (no release bit, no `0xE0` prefix) to a
/// character, or `None` if the code is not a printable key.
fn map_char(code: u8, shift: bool, caps_lock: bool) -> Option<char> {
    // Letters: base is lowercase; uppercase iff Shift XOR Caps Lock.
    let letter: Option<char> = match code {
        0x10 => Some('q'),
        0x11 => Some('w'),
        0x12 => Some('e'),
        0x13 => Some('r'),
        0x14 => Some('t'),
        0x15 => Some('y'),
        0x16 => Some('u'),
        0x17 => Some('i'),
        0x18 => Some('o'),
        0x19 => Some('p'),
        0x1E => Some('a'),
        0x1F => Some('s'),
        0x20 => Some('d'),
        0x21 => Some('f'),
        0x22 => Some('g'),
        0x23 => Some('h'),
        0x24 => Some('j'),
        0x25 => Some('k'),
        0x26 => Some('l'),
        0x2C => Some('z'),
        0x2D => Some('x'),
        0x2E => Some('c'),
        0x2F => Some('v'),
        0x30 => Some('b'),
        0x31 => Some('n'),
        0x32 => Some('m'),
        _ => None,
    };
    if let Some(base) = letter {
        if shift ^ caps_lock {
            return Some(base.to_ascii_uppercase());
        }
        return Some(base);
    }

    // Digits and punctuation: (unshifted, shifted).
    let pair: Option<(char, char)> = match code {
        0x02 => Some(('1', '!')),
        0x03 => Some(('2', '@')),
        0x04 => Some(('3', '#')),
        0x05 => Some(('4', '$')),
        0x06 => Some(('5', '%')),
        0x07 => Some(('6', '^')),
        0x08 => Some(('7', '&')),
        0x09 => Some(('8', '*')),
        0x0A => Some(('9', '(')),
        0x0B => Some(('0', ')')),
        0x0C => Some(('-', '_')),
        0x0D => Some(('=', '+')),
        0x1A => Some(('[', '{')),
        0x1B => Some((']', '}')),
        0x27 => Some((';', ':')),
        0x28 => Some(('\'', '"')),
        0x29 => Some(('`', '~')),
        0x2B => Some(('\\', '|')),
        0x33 => Some((',', '<')),
        0x34 => Some(('.', '>')),
        0x35 => Some(('/', '?')),
        _ => None,
    };
    pair.map(|(normal, shifted)| if shift { shifted } else { normal })
}

/// PS/2 keyboard hardware access (polling).
pub struct Ps2Keyboard;

impl Ps2Keyboard {
    pub fn new() -> Self {
        Ps2Keyboard
    }

    /// True if a scancode is waiting (status port `0x64`, bit 0).
    pub fn data_ready(&self) -> bool {
        let mut status: Port<u8> = Port::new(PS2_STATUS_PORT);
        unsafe { status.read() & 0x01 != 0 }
    }

    /// Read one scancode byte from the data port (`0x60`).
    /// The caller should check [`Ps2Keyboard::data_ready`] first, or
    /// accept blocking on the controller.
    pub fn read_scancode(&self) -> u8 {
        let mut data: Port<u8> = Port::new(PS2_DATA_PORT);
        unsafe { data.read() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    fn feed(state: &mut KeyboardState, codes: &[u8]) -> Vec<KeyEvent> {
        codes
            .iter()
            .filter_map(|&c| state.translate(c))
            .collect()
    }

    #[test]
    fn letters_without_shift_are_lowercase() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x1E, 0x30, 0x2C]), vec![
            KeyEvent::Char('a'),
            KeyEvent::Char('b'),
            KeyEvent::Char('z'),
        ]);
    }

    #[test]
    fn letters_with_shift_are_uppercase() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x2A, 0x1E, 0xAA]), vec![
            KeyEvent::Char('A'),
        ]);
        // Shift released: back to lowercase.
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
    }

    #[test]
    fn right_shift_works_and_release_clears_shift() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x36, 0x20]), vec![KeyEvent::Char('D')]);
        assert_eq!(feed(&mut k, &[0xB6, 0x20]), vec![KeyEvent::Char('d')]);
    }

    #[test]
    fn holding_both_shifts_releasing_one_keeps_shift() {
        let mut k = KeyboardState::new();
        feed(&mut k, &[0x2A, 0x36]);
        assert!(k.shift);
        feed(&mut k, &[0xAA]);
        assert!(k.shift);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('A')]);
        feed(&mut k, &[0xB6]);
        assert!(!k.shift);
    }

    #[test]
    fn caps_lock_toggles_and_xors_with_shift() {
        let mut k = KeyboardState::new();
        feed(&mut k, &[0x3A]); // caps on
        assert!(k.caps_lock);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('A')]);
        // Shift + caps = lowercase.
        assert_eq!(feed(&mut k, &[0x2A, 0x1E, 0xAA]), vec![
            KeyEvent::Char('a'),
        ]);
        feed(&mut k, &[0x3A]); // caps off
        assert!(!k.caps_lock);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
        // Caps release produces nothing.
        assert_eq!(feed(&mut k, &[0xBA]), vec![]);
    }

    #[test]
    fn special_keys() {
        let mut k = KeyboardState::new();
        assert_eq!(
            feed(&mut k, &[0x0E, 0x1C, 0x0F, 0x01, 0x39]),
            vec![
                KeyEvent::Backspace,
                KeyEvent::Enter,
                KeyEvent::Tab,
                KeyEvent::Escape,
                KeyEvent::Char(' '),
            ]
        );
    }

    #[test]
    fn digit_row_with_shift_produces_symbols() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x02, 0x03, 0x0B]), vec![
            KeyEvent::Char('1'),
            KeyEvent::Char('2'),
            KeyEvent::Char('0'),
        ]);
        assert_eq!(feed(&mut k, &[0x2A, 0x02, 0x03, 0x0B, 0xAA]), vec![
            KeyEvent::Char('!'),
            KeyEvent::Char('@'),
            KeyEvent::Char(')'),
        ]);
    }

    #[test]
    fn punctuation_with_shift() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x0C, 0x0D, 0x33, 0x35]), vec![
            KeyEvent::Char('-'),
            KeyEvent::Char('='),
            KeyEvent::Char(','),
            KeyEvent::Char('/'),
        ]);
        assert_eq!(feed(&mut k, &[0x2A, 0x0C, 0x0D, 0x33, 0x35, 0xAA]), vec![
            KeyEvent::Char('_'),
            KeyEvent::Char('+'),
            KeyEvent::Char('<'),
            KeyEvent::Char('?'),
        ]);
    }

    #[test]
    fn key_releases_produce_nothing() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x1E, 0x9E, 0x30, 0xB0]), vec![
            KeyEvent::Char('a'),
            KeyEvent::Char('b'),
        ]);
    }

    #[test]
    fn unknown_and_extended_codes_are_ignored() {
        let mut k = KeyboardState::new();
        // 0x00, 0x7F, 0xE1 (pause prefix), and an unknown make code.
        assert_eq!(feed(&mut k, &[0x00, 0x7F, 0x5B]), vec![]);
        // Extended: 0xE0 prefix + code (e.g. right arrow 0x4D) ignored,
        // and the following normal key still works.
        assert_eq!(feed(&mut k, &[0xE0, 0x4D]), vec![]);
        assert!(!k.extended);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
        // Extended release (0xE0 0xAA) is ignored, not a shift release.
        feed(&mut k, &[0x2A]);
        assert_eq!(feed(&mut k, &[0xE0, 0xAA]), vec![]);
        assert!(k.shift);
    }
}
