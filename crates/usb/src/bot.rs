//! USB Mass Storage Bulk-Only Transport (BOT, USB MSC spec rev 1.0).
//!
//! One command is three phases, all on the bulk endpoints:
//!
//! 1. **CBW** (Command Block Wrapper, 31 bytes, bulk-OUT): signature
//!    `"USBC"` (`0x43425355`), an incrementing tag, the data-transfer
//!    length, flags (bit 7 = data-IN), LUN 0, the CDB length, and the
//!    16-byte CDB.
//! 2. **Data** phase (if any): bulk-IN or bulk-OUT, per the CBW flags.
//! 3. **CSW** (Command Status Wrapper, 13 bytes, bulk-IN): signature
//!    `"USBS"` (`0x53425355`), the same tag, the data residue, and a
//!    status byte (0 = passed).
//!
//! CBW/CSW framing (`Cbw::serialize`, [`parse_csw`], [`check_csw`]) is
//! pure and host-testable. [`UhciCore::bot_transfer`] runs a whole
//! command: on a stall it clears the halt on the stalled endpoint and
//! retries the command once; if the retry also fails it runs the
//! reset-recovery sequence (Mass Storage Reset + clear both halts)
//! and returns the error.

use crate::uhci::{DeviceState, UhciCore};
use crate::UsbError;

/// Errors from Bulk-Only Transport framing (see [`parse_csw`] and
/// [`check_csw`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotError {
    /// Fewer than 13 bytes were supplied for a CSW.
    ShortBuffer,
    /// The CSW signature was not `"USBS"`; carries the signature seen.
    BadSignature(u32),
    /// The CSW tag did not match the CBW tag.
    TagMismatch { expected: u32, got: u32 },
    /// The CSW status byte was non-zero (1 = failed, 2 = phase error).
    BadStatus(u8),
    /// The CSW residue was non-zero (bytes not transferred).
    Residue(u32),
}

/// CBW signature: `"USBC"`, little-endian.
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
/// CSW signature: `"USBS"`, little-endian.
pub const CSW_SIGNATURE: u32 = 0x5342_5355;
/// CBW length in bytes.
pub const CBW_LEN: usize = 31;
/// CSW length in bytes.
pub const CSW_LEN: usize = 13;

/// A Command Block Wrapper: one SCSI command to send on bulk-OUT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cbw {
    /// Incrementing tag, echoed in the CSW.
    pub tag: u32,
    /// Number of data bytes in the data phase (0 = no data phase).
    pub data_len: u32,
    /// True when the data phase is device-to-host.
    pub data_in: bool,
    /// Logical unit number (always 0 here).
    pub lun: u8,
    /// Length of the CDB in bytes (6 or 10).
    pub cdb_len: u8,
    /// The CDB, zero-padded to 16 bytes.
    pub cdb: [u8; 16],
}

impl Cbw {
    /// Build a CBW. `cdb` is the full 16-byte (padded) CDB and
    /// `cdb_len` its real length; only the first `cdb_len` bytes are
    /// significant on the wire, the rest are zero.
    pub fn new(tag: u32, data_len: u32, data_in: bool, cdb: &[u8; 16], cdb_len: u8) -> Self {
        let mut full = [0u8; 16];
        let n = core::cmp::min(cdb_len as usize, 16);
        full[..n].copy_from_slice(&cdb[..n]);
        Self {
            tag,
            data_len,
            data_in,
            lun: 0,
            cdb_len,
            cdb: full,
        }
    }

    /// Serialise to the exact 31-byte wire layout.
    pub fn serialize(&self) -> [u8; CBW_LEN] {
        let mut out = [0u8; CBW_LEN];
        out[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        out[4..8].copy_from_slice(&self.tag.to_le_bytes());
        out[8..12].copy_from_slice(&self.data_len.to_le_bytes());
        out[12] = if self.data_in { 0x80 } else { 0x00 };
        out[13] = self.lun;
        out[14] = self.cdb_len;
        out[15..31].copy_from_slice(&self.cdb);
        out
    }
}

/// A parsed Command Status Wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Csw {
    /// Tag echoed from the CBW.
    pub tag: u32,
    /// Bytes not transferred (0 when the whole transfer completed).
    pub residue: u32,
    /// 0 = command passed, 1 = failed, 2 = phase error.
    pub status: u8,
}

/// Parse and tag-check a 13-byte CSW. Signature and tag errors are
/// reported here; residue and status are left in the returned [`Csw`]
/// for [`check_csw`] (or the caller) to judge.
pub fn parse_csw(buf: &[u8], expected_tag: u32) -> Result<Csw, BotError> {
    if buf.len() < CSW_LEN {
        return Err(BotError::ShortBuffer);
    }
    let sig = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if sig != CSW_SIGNATURE {
        return Err(BotError::BadSignature(sig));
    }
    let tag = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if tag != expected_tag {
        return Err(BotError::TagMismatch {
            expected: expected_tag,
            got: tag,
        });
    }
    Ok(Csw {
        tag,
        residue: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        status: buf[12],
    })
}

/// Validate a parsed CSW: status must be 0 (passed) and residue 0.
pub fn check_csw(csw: &Csw) -> Result<(), BotError> {
    if csw.status != 0 {
        return Err(BotError::BadStatus(csw.status));
    }
    if csw.residue != 0 {
        return Err(BotError::Residue(csw.residue));
    }
    Ok(())
}

impl<'a> UhciCore<'a> {
    /// Run one BOT command: CBW, optional data phase, CSW.
    /// `data_out` and `data_in` are mutually exclusive (at most one
    /// may be `Some`); the data length is the slice length. Retries
    /// the whole command once after a stall (with the halt cleared);
    /// any other error returns immediately.
    pub(crate) fn bot_transfer(
        &mut self,
        dev: &mut DeviceState,
        cdb: &[u8; 16],
        cdb_len: u8,
        data_out: Option<&[u8]>,
        mut data_in: Option<&mut [u8]>,
    ) -> Result<(), UsbError> {
        let mut last_err = UsbError::Stall;
        for _ in 0..2 {
            match self.bot_attempt(dev, cdb, cdb_len, data_out, data_in.as_deref_mut()) {
                Ok(()) => return Ok(()),
                Err(UsbError::Stall) => {
                    last_err = UsbError::Stall;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        // Reset recovery (best effort): Mass Storage Reset, then clear
        // the halt on both bulk endpoints and reset both toggles.
        let _ = self.mass_storage_reset(dev);
        let ep_in = dev.bulk_in_ep;
        let ep_out = dev.bulk_out_ep;
        let _ = self.clear_endpoint_halt(dev, ep_in);
        let _ = self.clear_endpoint_halt(dev, ep_out);
        Err(last_err)
    }

    /// One attempt at a BOT command (no retry). A stall on any bulk
    /// phase clears the halt on that endpoint before returning the
    /// stall, so the caller can retry the command.
    fn bot_attempt(
        &mut self,
        dev: &mut DeviceState,
        cdb: &[u8; 16],
        cdb_len: u8,
        data_out: Option<&[u8]>,
        data_in: Option<&mut [u8]>,
    ) -> Result<(), UsbError> {
        let tag = self.next_tag();
        let (data_len, data_in_flag) = match (&data_out, &data_in) {
            (Some(d), _) => (d.len() as u32, false),
            (_, Some(d)) => (d.len() as u32, true),
            _ => (0, false),
        };
        let cbw = Cbw::new(tag, data_len, data_in_flag, cdb, cdb_len);
        let cbw_bytes = cbw.serialize();
        self.bot_bulk_out(dev, &cbw_bytes)?;

        // Data phase. A short data-IN read is not returned early: the
        // CSW is still pending and must be drained, and its residue
        // reports the shortfall.
        let mut short_read = false;
        if let Some(d) = data_out {
            self.bot_bulk_out(dev, d)?;
        }
        if let Some(d) = data_in {
            let want = d.len();
            let n = self.bot_bulk_in(dev, d)?;
            if n != want {
                short_read = true;
            }
        }

        let mut csw_buf = [0u8; CSW_LEN];
        let n = self.bot_bulk_in(dev, &mut csw_buf)?;
        if n != CSW_LEN {
            return Err(UsbError::ShortTransfer);
        }
        let csw = parse_csw(&csw_buf, tag)?;
        check_csw(&csw)?;
        if short_read {
            return Err(UsbError::ShortTransfer);
        }
        Ok(())
    }

    /// Bulk-OUT with stall recovery: on a stall, clear the halt on
    /// the bulk-OUT endpoint (which also resets its toggle) and report
    /// the stall to the caller.
    fn bot_bulk_out(&mut self, dev: &mut DeviceState, data: &[u8]) -> Result<(), UsbError> {
        match self.bulk_out(dev, data) {
            Ok(()) => Ok(()),
            Err(UsbError::Stall) => {
                let ep = dev.bulk_out_ep;
                self.clear_endpoint_halt(dev, ep)?;
                Err(UsbError::Stall)
            }
            Err(e) => Err(e),
        }
    }

    /// Bulk-IN with stall recovery: on a stall, clear the halt on
    /// the bulk-IN endpoint (which also resets its toggle) and report
    /// the stall to the caller.
    fn bot_bulk_in(
        &mut self,
        dev: &mut DeviceState,
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        match self.bulk_in(dev, buf) {
            Ok(n) => Ok(n),
            Err(UsbError::Stall) => {
                let ep = dev.bulk_in_ep;
                self.clear_endpoint_halt(dev, ep)?;
                Err(UsbError::Stall)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbw_serialization_exact_layout() {
        // READ(10): LBA 0, 1 sector. CDB length 10, data-IN, 512 bytes.
        let mut cdb = [0u8; 16];
        cdb[0] = 0x28;
        cdb[8] = 1;
        let cbw = Cbw::new(0x1122_3344, 512, true, &cdb, 10);
        let wire = cbw.serialize();
        let expected: [u8; 31] = [
            // Signature "USBC".
            0x55, 0x53, 0x42, 0x43,
            // Tag 0x11223344, little-endian.
            0x44, 0x33, 0x22, 0x11,
            // Data transfer length 512.
            0x00, 0x02, 0x00, 0x00,
            // Flags: data-IN.
            0x80,
            // LUN 0, CDB length 10.
            0x00, 0x0A,
            // CDB (10 bytes) + 6 bytes padding.
            0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        assert_eq!(wire, expected);
        assert_eq!(wire.len(), 31);
    }

    #[test]
    fn cbw_serialization_out_and_no_data() {
        // WRITE(10), data-OUT: flags byte is 0x00.
        let mut cdb = [0u8; 16];
        cdb[0] = 0x2A;
        let cbw = Cbw::new(7, 512, false, &cdb, 10);
        let wire = cbw.serialize();
        assert_eq!(&wire[0..4], b"USBC");
        assert_eq!(u32::from_le_bytes([wire[4], wire[5], wire[6], wire[7]]), 7);
        assert_eq!(wire[12], 0x00);
        assert_eq!(wire[14], 10);
        // TEST UNIT READY: no data phase, 6-byte CDB.
        let cdb = [0u8; 16];
        let cbw = Cbw::new(8, 0, false, &cdb, 6);
        let wire = cbw.serialize();
        assert_eq!(u32::from_le_bytes([wire[8], wire[9], wire[10], wire[11]]), 0);
        assert_eq!(wire[12], 0x00);
        assert_eq!(wire[14], 6);
        // Only the first cdb_len bytes of the CDB are significant.
        let mut cdb = [0xFFu8; 16];
        cdb[0] = 0x12;
        let cbw = Cbw::new(9, 36, true, &cdb, 6);
        assert_eq!(&cbw.serialize()[15..21], &[0x12, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(&cbw.serialize()[21..31], &[0u8; 10]);
    }

    fn csw_bytes(tag: u32, residue: u32, status: u8) -> [u8; 13] {
        let mut b = [0u8; 13];
        b[0..4].copy_from_slice(b"USBS");
        b[4..8].copy_from_slice(&tag.to_le_bytes());
        b[8..12].copy_from_slice(&residue.to_le_bytes());
        b[12] = status;
        b
    }

    #[test]
    fn csw_parse_valid() {
        let csw = parse_csw(&csw_bytes(42, 0, 0), 42).unwrap();
        assert_eq!(csw.tag, 42);
        assert_eq!(csw.residue, 0);
        assert_eq!(csw.status, 0);
        assert_eq!(check_csw(&csw), Ok(()));
    }

    #[test]
    fn csw_parse_bad_signature() {
        let mut b = csw_bytes(42, 0, 0);
        b[0] = b'X';
        assert_eq!(parse_csw(&b, 42), Err(BotError::BadSignature(0x5342_5358)));
        // Short buffer.
        assert_eq!(parse_csw(&[0u8; 12], 42), Err(BotError::ShortBuffer));
    }

    #[test]
    fn csw_parse_tag_mismatch() {
        assert_eq!(
            parse_csw(&csw_bytes(43, 0, 0), 42),
            Err(BotError::TagMismatch {
                expected: 42,
                got: 43
            })
        );
    }

    #[test]
    fn csw_residue_and_status() {
        // Residue parses fine, but check_csw rejects it.
        let csw = parse_csw(&csw_bytes(42, 128, 0), 42).unwrap();
        assert_eq!(csw.residue, 128);
        assert_eq!(check_csw(&csw), Err(BotError::Residue(128)));
        // Non-zero status: failed (1) and phase error (2).
        let csw = parse_csw(&csw_bytes(42, 0, 1), 42).unwrap();
        assert_eq!(check_csw(&csw), Err(BotError::BadStatus(1)));
        let csw = parse_csw(&csw_bytes(42, 0, 2), 42).unwrap();
        assert_eq!(check_csw(&csw), Err(BotError::BadStatus(2)));
        // Status is checked before residue.
        let csw = parse_csw(&csw_bytes(42, 7, 1), 42).unwrap();
        assert_eq!(check_csw(&csw), Err(BotError::BadStatus(1)));
    }
}
