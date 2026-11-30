//! PCI config-space access and UHCI controller discovery.
//!
//! Config space is reached through ports `0xCF8` (address) / `0xCFC`
//! (data), the same port-I/O pattern as `bios::ata`. This module only
//! *compiles* on the host; running it requires ring 0 / port-I/O
//! permission and real PCI hardware (or QEMU).
//!
//! The scan covers bus 0, devices 0..32, functions 0..8 (functions past
//! 0 only on multifunction devices), and matches base class `0x0C`,
//! subclass `0x03`, prog-if `0x00` (UHCI). QEMU's `piix3-usb` is
//! normally at `00:01.2` (vendor `0x8086`, device `0x7020`), but no slot
//! is hardcoded. When a match is found, BAR4 (offset `0x20`) is read —
//! its bit 0 must be 1 (I/O space) — and I/O space (bit 0) plus bus
//! mastering (bit 2) are enabled in the command register (offset `0x04`).

use x86_64::instructions::port::Port;

/// PCI config address port.
pub const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
/// PCI config data port.
pub const PCI_CONFIG_DATA: u16 = 0xCFC;

/// UHCI class code: base class `0x0C` (serial bus), subclass `0x03`
/// (USB), prog-if `0x00` (UHCI).
pub const UHCI_CLASS: u8 = 0x0C;
/// UHCI subclass (USB).
pub const UHCI_SUBCLASS: u8 = 0x03;
/// UHCI programming interface.
pub const UHCI_PROG_IF: u8 = 0x00;

/// Offset of BAR4 (the UHCI I/O-space BAR) in config space.
pub const BAR4_OFFSET: u8 = 0x20;
/// Offset of the command register in config space.
pub const COMMAND_OFFSET: u8 = 0x04;
/// Command register: I/O space enable.
pub const CMD_IO_SPACE: u16 = 0x0001;
/// Command register: bus master enable.
pub const CMD_BUS_MASTER: u16 = 0x0004;

/// Build a config-space address word: enable bit (31), bus (23..16),
/// device (15..11), function (10..8), register offset (7..0, dword
/// aligned). Pure function, host-testable.
pub fn config_address(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    0x8000_0000
        | ((bus as u32) << 16)
        | ((device as u32) << 11)
        | ((function as u32) << 8)
        | ((offset & 0xFC) as u32)
}

/// True when the 32-bit class/revision register read at offset `0x08`
/// (class in bits 31..24, subclass in bits 23..16, prog-if in bits
/// 15..8) describes a UHCI controller. Pure function, host-testable.
pub fn is_uhci_class(class_reg: u32) -> bool {
    ((class_reg >> 24) & 0xFF) as u8 == UHCI_CLASS
        && ((class_reg >> 16) & 0xFF) as u8 == UHCI_SUBCLASS
        && ((class_reg >> 8) & 0xFF) as u8 == UHCI_PROG_IF
}

/// Extract the I/O base from a BAR value: bit 0 must be 1 (I/O space)
/// and the base must be non-zero. The base is bits 15..2. Pure
/// function, host-testable.
pub fn io_bar_base(bar: u32) -> Option<u16> {
    if bar & 0x1 == 0 {
        return None;
    }
    let base = (bar & 0xFFFF_FFFC) as u16;
    if base == 0 {
        None
    } else {
        Some(base)
    }
}

/// Read a 32-bit config-space register.
pub fn read_config_u32(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    let mut addr: Port<u32> = Port::new(PCI_CONFIG_ADDRESS);
    unsafe { addr.write(config_address(bus, device, function, offset)) };
    let mut data: Port<u32> = Port::new(PCI_CONFIG_DATA);
    unsafe { data.read() }
}

/// Read a 16-bit config-space register (via a 32-bit read).
pub fn read_config_u16(bus: u8, device: u8, function: u8, offset: u8) -> u16 {
    let v = read_config_u32(bus, device, function, offset & 0xFC);
    ((v >> ((offset & 0x2) * 8)) & 0xFFFF) as u16
}

/// Write a 16-bit config-space register (read-modify-write of the
/// containing dword, so neighbouring bytes are preserved).
pub fn write_config_u16(bus: u8, device: u8, function: u8, offset: u8, value: u16) {
    let aligned = offset & 0xFC;
    let shift = (offset & 0x2) * 8;
    let cur = read_config_u32(bus, device, function, aligned);
    let mask: u32 = !(0xFFFFu32 << shift);
    let next = (cur & mask) | ((value as u32) << shift);
    let mut addr: Port<u32> = Port::new(PCI_CONFIG_ADDRESS);
    unsafe { addr.write(config_address(bus, device, function, aligned)) };
    let mut data: Port<u32> = Port::new(PCI_CONFIG_DATA);
    unsafe { data.write(next) };
}

/// Find a UHCI host controller on PCI bus 0 and return its I/O base
/// address (from BAR4). Enables I/O space and bus mastering in the
/// command register before returning. Returns `None` when no UHCI
/// controller is present (or its BAR4 is not I/O space).
pub fn find_uhci() -> Option<u16> {
    for device in 0..32u8 {
        // Function 0 decides whether the slot exists at all, and
        // whether it is multifunction (header type, offset 0x0E,
        // bit 7).
        let vendor = read_config_u16(0, device, 0, 0x00);
        if vendor == 0xFFFF {
            continue;
        }
        let header_type = (read_config_u32(0, device, 0, 0x0C) >> 16) as u8;
        let multifunction = header_type & 0x80 != 0;
        let max_function = if multifunction { 8 } else { 1 };
        for function in 0..max_function {
            if function > 0 && read_config_u16(0, device, function, 0x00) == 0xFFFF {
                continue;
            }
            let class_reg = read_config_u32(0, device, function, 0x08);
            if !is_uhci_class(class_reg) {
                continue;
            }
            let bar4 = read_config_u32(0, device, function, BAR4_OFFSET);
            let base = match io_bar_base(bar4) {
                Some(b) => b,
                None => continue,
            };
            let mut cmd = read_config_u16(0, device, function, COMMAND_OFFSET);
            cmd |= CMD_IO_SPACE | CMD_BUS_MASTER;
            write_config_u16(0, device, function, COMMAND_OFFSET, cmd);
            return Some(base);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_address_layout() {
        // bus 0, device 1, function 2, offset 0x20 (QEMU piix3-usb slot):
        // (1 << 11) | (2 << 8) | 0x20 = 0xA20.
        assert_eq!(config_address(0, 1, 2, 0x20), 0x8000_0A20);
        // Offset is dword-aligned by masking.
        assert_eq!(config_address(0, 1, 2, 0x23), 0x8000_0A20);
        assert_eq!(config_address(0, 0, 0, 0x00), 0x8000_0000);
        assert_eq!(config_address(1, 31, 7, 0xFC), 0x8001_FFFC);
    }

    #[test]
    fn uhci_class_match() {
        // class 0x0C, subclass 0x03, prog-if 0x00, revision 0x01.
        assert!(is_uhci_class(0x0C03_0001));
        assert!(is_uhci_class(0x0C03_0000));
        // Prog-if 0x10 is OHCI, not UHCI.
        assert!(!is_uhci_class(0x0C03_1000));
        // Subclass 0x02 is not USB.
        assert!(!is_uhci_class(0x0C02_0000));
        // Class 0x03 is a display controller.
        assert!(!is_uhci_class(0x0300_0000));
        // EHCI is prog-if 0x20.
        assert!(!is_uhci_class(0x0C03_2000));
    }

    #[test]
    fn io_bar_decoding() {
        // Typical QEMU BAR4 value: I/O base 0xC000.
        assert_eq!(io_bar_base(0x0000_C001), Some(0xC000));
        // Bit 0 clear: memory space, not an I/O BAR.
        assert_eq!(io_bar_base(0x0000_C000), None);
        // Zero BAR: unassigned.
        assert_eq!(io_bar_base(0x0000_0000), None);
        // Low bits are reserved, not part of the base.
        assert_eq!(io_bar_base(0xFFFF_FFFD), Some(0xFFFC));
        // Bit 0 set but base zero (value 0x00000001) is unusable.
        assert_eq!(io_bar_base(0x0000_0001), None);
    }
}
