//! FAT16 filesystem for CCPM64.
//!
//! A small, synchronous FAT16 implementation for a fixed-geometry 16 MiB
//! disk image. `no_std` + `alloc`, host-testable via [`RamDisk`].
//!
//! # Fixed geometry
//!
//! * Image size: 16 MiB, 32768 sectors of 512 bytes.
//! * 1 reserved sector (boot sector with BPB).
//! * 2 FATs of 128 sectors each.
//! * Root directory: 32 sectors (512 entries).
//! * 1 sector per cluster.
//! * Data clusters: 32768 - 1 - 256 - 32 = 32479; first data cluster = 2.
//! * BPB: jump `EB 3C 90`, OEM `"CCPM64  "`, bytes/sector 512,
//!   sectors/cluster 1, reserved 1, FATs 2, root entries 512, total16 32768,
//!   media `0xF8`, FAT size 128, sectors/track 63, heads 255, hidden 0,
//!   total32 0, drive `0x80`, boot signature `0x29`, volume id
//!   `0x20261128`, label `"CCPM64     "`, filesystem type `"FAT16   "`,
//!   sector signature `0x55AA`.
//! * `FAT[0] = 0xFFF8`, `FAT[1] = 0xFFFF` on format. Both FAT copies are
//!   written on every FAT update (mirroring).
//!
//! # Limits
//!
//! * Long file names are NOT supported: 8.3 names only.
//! * `format` zeroes the boot sector, both FATs and the root directory,
//!   but does not zero the data area: stale data sectors are never read,
//!   because all reads are bounded by the directory-entry file size, and
//!   newly allocated directory clusters are zeroed at `mkdir` time.
//! * Path components are uppercased by this crate (the caller is expected
//!   to pass uppercase already); lowercase input is accepted and folded.
//! * `free_bytes` does not require a prior `mount`: it scans the FAT at
//!   the fixed geometry. All other filesystem operations require `mount`
//!   (or `format`, which leaves the volume mounted) and return
//!   [`FsError::NotFormatted`] otherwise.
//! * There is no seek API: a [`FileHandle`] reads/writes sequentially from
//!   its current position, which starts at 0 on `open`.
//! * `rmdir` on a file returns [`FsError::InvalidPath`]: the path names a
//!   file where a directory was required, and neither `NotADirectory`
//!   ("expected a directory, found a file" is the reverse shape) nor
//!   `IsADirectory` fits; `delete` on a directory returns
//!   [`FsError::IsADirectory`].
//! * Writing through a handle opened [`OpenMode::Read`] returns
//!   [`FsError::InvalidPath`] (no dedicated "wrong mode" variant exists);
//!   reading through a write-mode handle is allowed and just reads the
//!   bytes written so far.

#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const SECTOR_SIZE: usize = 512;
pub const DISK_SIZE: u64 = 16 * 1024 * 1024; // 16 MiB
pub const TOTAL_SECTORS: u64 = DISK_SIZE / 512; // 32768
/// LBA where the FAT16 filesystem lives inside `disk/install.img`
/// (128 MiB offset). Single source of truth shared with `mkinstall`
/// and the kernel, which probes ATA drives at this offset (see
/// `crates/kernel/src/disk.rs`).
pub const INSTALL_FAT_LBA: u64 = 262144;

// ---- Fixed geometry (see module docs) ----
const RESERVED_SECTORS: u64 = 1;
const NUM_FATS: u64 = 2;
const FAT_SECTORS: u64 = 128;
const ROOT_ENTRIES: u64 = 512;
const ROOT_SECTORS: u64 = ROOT_ENTRIES * 32 / SECTOR_SIZE as u64; // 32
const FAT_START: u64 = RESERVED_SECTORS; // 1
const ROOT_START: u64 = FAT_START + NUM_FATS * FAT_SECTORS; // 257
const DATA_START: u64 = ROOT_START + ROOT_SECTORS; // 289
const DATA_CLUSTERS: u64 = TOTAL_SECTORS - DATA_START; // 32479
const FIRST_DATA_CLUSTER: u16 = 2;
const LAST_DATA_CLUSTER: u16 = (FIRST_DATA_CLUSTER as u64 + DATA_CLUSTERS - 1) as u16; // 32480
const EOC: u16 = 0xFFFF;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_LFN: u8 = 0x0F;
const VOLUME_ID: u32 = 0x2026_1128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    Io,
    OutOfRange,
}

pub trait Disk {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError>;
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError>;
    fn num_sectors(&self) -> u64;
}

impl<D: Disk + ?Sized> Disk for &mut D {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        (**self).read_sector(lba, buf)
    }
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        (**self).write_sector(lba, buf)
    }
    fn num_sectors(&self) -> u64 {
        (**self).num_sectors()
    }
}

/// In-memory disk backed by a `Vec<u8>`.
pub struct RamDisk {
    data: Vec<u8>,
}

impl RamDisk {
    /// Zero-filled disk. `size_bytes` must be a multiple of 512 (panics otherwise).
    pub fn new(size_bytes: usize) -> Self {
        assert!(
            size_bytes % SECTOR_SIZE == 0,
            "RamDisk size must be a multiple of 512"
        );
        Self {
            data: alloc::vec![0u8; size_bytes],
        }
    }

    /// Disk from existing bytes; padded with zeroes to a whole sector if needed.
    pub fn from_bytes(mut data: Vec<u8>) -> Self {
        let rem = data.len() % SECTOR_SIZE;
        if rem != 0 {
            data.resize(data.len() + SECTOR_SIZE - rem, 0);
        }
        Self { data }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

impl Disk for RamDisk {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors() {
            return Err(DiskError::OutOfRange);
        }
        let off = lba as usize * SECTOR_SIZE;
        buf.copy_from_slice(&self.data[off..off + SECTOR_SIZE]);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.num_sectors() {
            return Err(DiskError::OutOfRange);
        }
        let off = lba as usize * SECTOR_SIZE;
        self.data[off..off + SECTOR_SIZE].copy_from_slice(buf);
        Ok(())
    }

    fn num_sectors(&self) -> u64 {
        (self.data.len() / SECTOR_SIZE) as u64
    }
}

/// A view onto a contiguous range of another disk, translating LBAs by `base`.
pub struct OffsetDisk<D: Disk> {
    inner: D,
    base: u64,
    sectors: u64,
}

impl<D: Disk> OffsetDisk<D> {
    pub fn new(inner: D, base: u64, sectors: u64) -> Self {
        Self {
            inner,
            base,
            sectors,
        }
    }

    pub fn into_inner(self) -> D {
        self.inner
    }
}

impl<D: Disk> Disk for OffsetDisk<D> {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        self.inner.read_sector(self.base + lba, buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        self.inner.write_sector(self.base + lba, buf)
    }

    fn num_sectors(&self) -> u64 {
        self.sectors
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Disk(DiskError),
    NotFound,
    AlreadyExists,
    NoSpace,
    InvalidName,
    InvalidPath,
    NotADirectory,
    NotEmpty,
    IsADirectory,
    NotFormatted,
    Corrupt,
}

impl From<DiskError> for FsError {
    fn from(e: DiskError) -> Self {
        FsError::Disk(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub cluster: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Read,
    Write,
    ReadWrite,
}

/// Opaque streaming handle. Holds the directory-entry slot so `close` can
/// flush the size/first-cluster, plus a cached cluster chain.
pub struct FileHandle {
    entry_lba: u64,
    entry_off: usize,
    chain: Vec<u16>,
    size: u64,
    pos: u64,
    mode: OpenMode,
}

// ---- On-disk directory entry (32 bytes) ----

#[derive(Debug, Clone, Copy)]
struct RawEntry {
    raw_name: [u8; 11],
    attr: u8,
    first_cluster: u16,
    size: u32,
}

impl RawEntry {
    fn parse(buf: &[u8]) -> Self {
        let mut raw_name = [0u8; 11];
        raw_name.copy_from_slice(&buf[0..11]);
        Self {
            raw_name,
            attr: buf[11],
            first_cluster: u16::from_le_bytes([buf[26], buf[27]]),
            size: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        }
    }

    fn serialize(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..11].copy_from_slice(&self.raw_name);
        out[11] = self.attr;
        out[26..28].copy_from_slice(&self.first_cluster.to_le_bytes());
        out[28..32].copy_from_slice(&self.size.to_le_bytes());
        out
    }

    fn is_free(&self) -> bool {
        self.raw_name[0] == 0x00 || self.raw_name[0] == 0xE5
    }

    fn is_dir(&self) -> bool {
        self.attr & ATTR_DIRECTORY != 0
    }
}

/// Location of a directory: the fixed root region, or a cluster chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirLoc {
    Root,
    Cluster(u16),
}

impl DirLoc {
    /// Cluster number of this directory itself (`0` for the root).
    fn self_cluster(self) -> u16 {
        match self {
            DirLoc::Root => 0,
            DirLoc::Cluster(c) => c,
        }
    }
}

// ---- Path handling ----

fn is_allowed_name_char(b: u8) -> bool {
    matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' | b'%' | b'\'' | b'-' | b'@' | b'~' | b'`' | b'!' | b'(' | b')' | b'{' | b'}' | b'^' | b'#' | b'&')
}

/// Validate one 8.3 component (already uppercased by the caller, folded here
/// anyway) and return its 11-byte on-disk form, space-padded.
fn component_to_raw(part: &str) -> Result<[u8; 11], FsError> {
    if !part.is_ascii() {
        return Err(FsError::InvalidName);
    }
    let upper = part.to_ascii_uppercase();
    let mut split = upper.split('.');
    let name = split.next().unwrap_or("");
    let ext = split.next().unwrap_or("");
    if split.next().is_some() {
        return Err(FsError::InvalidName);
    }
    if name.is_empty() || name.len() > 8 || ext.len() > 3 {
        return Err(FsError::InvalidName);
    }
    for &b in name.as_bytes().iter().chain(ext.as_bytes().iter()) {
        if !is_allowed_name_char(b) {
            return Err(FsError::InvalidName);
        }
    }
    let mut raw = [b' '; 11];
    raw[..name.len()].copy_from_slice(name.as_bytes());
    raw[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    Ok(raw)
}

/// Split an absolute path into its raw 8.3 components. `"/"` yields `[]`.
/// Empty path / missing leading `/` / empty component -> `InvalidPath`;
/// `.` / `..` / bad characters / bad lengths -> `InvalidName`.
fn split_path(path: &str) -> Result<Vec<[u8; 11]>, FsError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(FsError::InvalidPath);
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut comps = Vec::new();
    for part in trimmed[1..].split('/') {
        if part.is_empty() {
            return Err(FsError::InvalidPath);
        }
        if part == "." || part == ".." {
            return Err(FsError::InvalidName);
        }
        comps.push(component_to_raw(part)?);
    }
    Ok(comps)
}

fn display_name(raw: &[u8; 11]) -> String {
    let name = core::str::from_utf8(&raw[0..8])
        .unwrap_or("")
        .trim_end_matches(' ');
    let ext = core::str::from_utf8(&raw[8..11])
        .unwrap_or("")
        .trim_end_matches(' ');
    if ext.is_empty() {
        String::from(name)
    } else {
        format!("{name}.{ext}")
    }
}

fn is_dot_or_dotdot(raw: &[u8; 11]) -> bool {
    if raw[0] != b'.' {
        return false;
    }
    if raw[1] == b' ' {
        return raw[2..].iter().all(|&b| b == b' ');
    }
    if raw[1] == b'.' {
        return raw[2] == b' ' && raw[3..].iter().all(|&b| b == b' ');
    }
    false
}

// ---- BPB ----

/// Shared BPB sanity check used by both `mount` and `is_fat16`.
fn bpb_is_fat16(sec: &[u8; 512]) -> bool {
    if sec[0] != 0xEB || sec[2] != 0x90 {
        return false;
    }
    if u16::from_le_bytes([sec[11], sec[12]]) != 512 {
        return false;
    }
    if sec[13] != 1 {
        return false; // sectors/cluster
    }
    if u16::from_le_bytes([sec[14], sec[15]]) != 1 {
        return false; // reserved sectors
    }
    if sec[16] != 2 {
        return false; // FAT count
    }
    if u16::from_le_bytes([sec[17], sec[18]]) != 512 {
        return false; // root entries
    }
    if u16::from_le_bytes([sec[19], sec[20]]) != 32768 {
        return false; // total16
    }
    if sec[21] != 0xF8 {
        return false; // media
    }
    if u16::from_le_bytes([sec[22], sec[23]]) != 128 {
        return false; // FAT size in sectors
    }
    if u16::from_le_bytes([sec[24], sec[25]]) != 63 {
        return false; // sectors/track
    }
    if u16::from_le_bytes([sec[26], sec[27]]) != 255 {
        return false; // heads
    }
    if &sec[54..62] != b"FAT16   " {
        return false;
    }
    sec[510] == 0x55 && sec[511] == 0xAA
}

fn build_boot_sector() -> [u8; 512] {
    let mut sec = [0u8; 512];
    sec[0] = 0xEB;
    sec[1] = 0x3C;
    sec[2] = 0x90;
    sec[3..11].copy_from_slice(b"CCPM64  ");
    sec[11..13].copy_from_slice(&512u16.to_le_bytes());
    sec[13] = 1;
    sec[14..16].copy_from_slice(&1u16.to_le_bytes());
    sec[16] = 2;
    sec[17..19].copy_from_slice(&512u16.to_le_bytes());
    sec[19..21].copy_from_slice(&32768u16.to_le_bytes());
    sec[21] = 0xF8;
    sec[22..24].copy_from_slice(&128u16.to_le_bytes());
    sec[24..26].copy_from_slice(&63u16.to_le_bytes());
    sec[26..28].copy_from_slice(&255u16.to_le_bytes());
    sec[28..32].copy_from_slice(&0u32.to_le_bytes());
    sec[32..36].copy_from_slice(&0u32.to_le_bytes());
    sec[36] = 0x80;
    sec[37] = 0;
    sec[38] = 0x29;
    sec[39..43].copy_from_slice(&VOLUME_ID.to_le_bytes());
    sec[43..54].copy_from_slice(b"CCPM64     ");
    sec[54..62].copy_from_slice(b"FAT16   ");
    sec[510] = 0x55;
    sec[511] = 0xAA;
    sec
}

// ---- Filesystem ----

pub struct Fat16<'a, D: Disk + ?Sized> {
    disk: &'a mut D,
    mounted: bool,
    /// Single-sector read cache: the most recently read sector.
    ///
    /// Directory scans read one entry at a time and `read_entry_at`
    /// re-reads the sector for every slot, so a root listing issues
    /// 512 reads for 32 distinct sectors. On a fast disk (ATA, RAM)
    /// that is invisible; on USB 1.1, where each read is a full BOT
    /// transfer with several TD chains and frame delays, it costs
    /// ~10 s per listing. Caching the last sector turns that into
    /// 32 reads. A write updates the cached copy when it targets
    /// the cached sector (write-through), and a write to any other
    /// sector leaves the cached sector valid, so the cache never
    /// returns stale data: every access to a drive goes through
    /// this one `Fat16` instance.
    cache: Option<(u64, [u8; 512])>,
}

impl<'a, D: Disk + ?Sized> Fat16<'a, D> {
    pub fn new(disk: &'a mut D) -> Self {
        Self {
            disk,
            mounted: false,
            cache: None,
        }
    }

    /// Format the disk with the fixed geometry and leave it mounted.
    pub fn format(&mut self) -> Result<(), FsError> {
        self.disk.write_sector(0, &build_boot_sector())?;
        // FATs: FAT[0]=0xFFF8, FAT[1]=0xFFFF, rest zero. Write both copies.
        let mut fat_first = [0u8; 512];
        fat_first[0..4].copy_from_slice(&[0xF8, 0xFF, 0xFF, 0xFF]);
        let zero = [0u8; 512];
        for fat in 0..NUM_FATS {
            let base = FAT_START + fat * FAT_SECTORS;
            self.disk.write_sector(base, &fat_first)?;
            for i in 1..FAT_SECTORS {
                self.disk.write_sector(base + i, &zero)?;
            }
        }
        for i in 0..ROOT_SECTORS {
            self.disk.write_sector(ROOT_START + i, &zero)?;
        }
        self.mounted = true;
        Ok(())
    }

    /// Validate the BPB of sector 0 and mark the volume mounted.
    pub fn mount(&mut self) -> Result<(), FsError> {
        let mut sec = [0u8; 512];
        self.disk.read_sector(0, &mut sec)?;
        if !bpb_is_fat16(&sec) {
            return Err(FsError::NotFormatted);
        }
        self.mounted = true;
        Ok(())
    }

    /// True when sector 0 looks like one of our FAT16 images. Does not
    /// require (or perform) a mount.
    pub fn is_fat16(disk: &mut D) -> bool {
        let mut sec = [0u8; 512];
        match disk.read_sector(0, &mut sec) {
            Ok(()) => bpb_is_fat16(&sec),
            Err(_) => false,
        }
    }

    // ---- Low-level helpers ----

    fn check_mounted(&self) -> Result<(), FsError> {
        if self.mounted {
            Ok(())
        } else {
            Err(FsError::NotFormatted)
        }
    }

    fn read_sector_buf(&mut self, lba: u64) -> Result<[u8; 512], FsError> {
        if let Some((cached_lba, cached)) = &self.cache {
            if *cached_lba == lba {
                return Ok(*cached);
            }
        }
        let mut buf = [0u8; 512];
        self.disk.read_sector(lba, &mut buf)?;
        self.cache = Some((lba, buf));
        Ok(buf)
    }

    fn write_sector_buf(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), FsError> {
        self.disk.write_sector(lba, buf)?;
        // Write-through: keep the cached copy coherent.
        if let Some((cached_lba, cached)) = &mut self.cache {
            if *cached_lba == lba {
                *cached = *buf;
            }
        }
        Ok(())
    }

    fn cluster_lba(cluster: u16) -> u64 {
        DATA_START + (cluster as u64 - FIRST_DATA_CLUSTER as u64)
    }

    fn fat_get(&mut self, cluster: u16) -> Result<u16, FsError> {
        let off = cluster as u64 * 2;
        let sec = self.read_sector_buf(FAT_START + off / 512)?;
        let i = (off % 512) as usize;
        Ok(u16::from_le_bytes([sec[i], sec[i + 1]]))
    }

    /// Write one FAT entry to both FAT copies (mirroring).
    fn fat_set(&mut self, cluster: u16, value: u16) -> Result<(), FsError> {
        let off = cluster as u64 * 2;
        let idx = off / 512;
        let i = (off % 512) as usize;
        for fat in 0..NUM_FATS {
            let lba = FAT_START + fat * FAT_SECTORS + idx;
            let mut sec = self.read_sector_buf(lba)?;
            sec[i..i + 2].copy_from_slice(&value.to_le_bytes());
            self.write_sector_buf(lba, &sec)?;
        }
        Ok(())
    }

    /// First-fit allocation starting at cluster 2.
    fn alloc_cluster(&mut self) -> Result<u16, FsError> {
        let mut c = FIRST_DATA_CLUSTER;
        while c <= LAST_DATA_CLUSTER {
            if self.fat_get(c)? == 0 {
                self.fat_set(c, EOC)?;
                return Ok(c);
            }
            c += 1;
        }
        Err(FsError::NoSpace)
    }

    fn free_chain(&mut self, start: u16) -> Result<(), FsError> {
        if start < FIRST_DATA_CLUSTER {
            return Ok(());
        }
        let mut c = start;
        let mut guard = 0u32;
        loop {
            let next = self.fat_get(c)?;
            self.fat_set(c, 0)?;
            if next < FIRST_DATA_CLUSTER || next >= 0xFFF8 {
                break;
            }
            c = next;
            guard += 1;
            if guard > DATA_CLUSTERS as u32 {
                return Err(FsError::Corrupt);
            }
        }
        Ok(())
    }

    /// Cluster chain starting at `start` (`0` means an empty file).
    fn chain_clusters(&mut self, start: u16) -> Result<Vec<u16>, FsError> {
        let mut out = Vec::new();
        if start == 0 {
            return Ok(out);
        }
        if start < FIRST_DATA_CLUSTER {
            return Err(FsError::Corrupt);
        }
        let mut c = start;
        loop {
            out.push(c);
            let next = self.fat_get(c)?;
            if next >= 0xFFF8 {
                break;
            }
            if next < FIRST_DATA_CLUSTER {
                return Err(FsError::Corrupt);
            }
            c = next;
            if out.len() as u64 > DATA_CLUSTERS {
                return Err(FsError::Corrupt);
            }
        }
        Ok(out)
    }

    // ---- Directory helpers ----

    /// All (lba, byte-offset) slots of a directory, in order.
    fn dir_slots(&mut self, loc: DirLoc) -> Result<Vec<(u64, usize)>, FsError> {
        match loc {
            DirLoc::Root => Ok((0..ROOT_ENTRIES)
                .map(|i| (ROOT_START + i / 16, ((i % 16) as usize) * 32))
                .collect()),
            DirLoc::Cluster(c) => {
                let chain = self.chain_clusters(c)?;
                let mut v = Vec::new();
                for cl in chain {
                    for i in 0..16 {
                        v.push((Self::cluster_lba(cl), i * 32));
                    }
                }
                Ok(v)
            }
        }
    }

    fn read_entry_at(&mut self, lba: u64, off: usize) -> Result<RawEntry, FsError> {
        let sec = self.read_sector_buf(lba)?;
        Ok(RawEntry::parse(&sec[off..off + 32]))
    }

    fn write_entry_at(&mut self, lba: u64, off: usize, e: &RawEntry) -> Result<(), FsError> {
        let mut sec = self.read_sector_buf(lba)?;
        sec[off..off + 32].copy_from_slice(&e.serialize());
        self.write_sector_buf(lba, &sec)
    }

    fn mark_slot_deleted(&mut self, lba: u64, off: usize) -> Result<(), FsError> {
        let mut sec = self.read_sector_buf(lba)?;
        sec[off] = 0xE5;
        self.write_sector_buf(lba, &sec)
    }

    fn find_in_dir(
        &mut self,
        loc: DirLoc,
        raw: &[u8; 11],
    ) -> Result<Option<(u64, usize, RawEntry)>, FsError> {
        for (lba, off) in self.dir_slots(loc)? {
            let e = self.read_entry_at(lba, off)?;
            if e.is_free() {
                continue;
            }
            if e.attr == ATTR_LFN || e.attr & ATTR_VOLUME_ID != 0 {
                continue;
            }
            if &e.raw_name == raw {
                return Ok(Some((lba, off, e)));
            }
        }
        Ok(None)
    }

    /// Walk `comps` from the root; every component must be an existing directory.
    fn resolve_dir(&mut self, comps: &[[u8; 11]]) -> Result<DirLoc, FsError> {
        let mut loc = DirLoc::Root;
        for comp in comps {
            match self.find_in_dir(loc, comp)? {
                Some((_, _, e)) if e.is_dir() => {
                    if e.first_cluster < FIRST_DATA_CLUSTER {
                        return Err(FsError::Corrupt);
                    }
                    loc = DirLoc::Cluster(e.first_cluster);
                }
                Some(_) => return Err(FsError::NotADirectory),
                None => return Err(FsError::NotFound),
            }
        }
        Ok(loc)
    }

    /// Append an entry to a directory, growing a subdirectory chain if full.
    fn add_entry(
        &mut self,
        parent: DirLoc,
        raw: &[u8; 11],
        attr: u8,
        cluster: u16,
        size: u32,
    ) -> Result<(u64, usize), FsError> {
        let entry = RawEntry {
            raw_name: *raw,
            attr,
            first_cluster: cluster,
            size,
        };
        for (lba, off) in self.dir_slots(parent)? {
            let e = self.read_entry_at(lba, off)?;
            if e.is_free() {
                self.write_entry_at(lba, off, &entry)?;
                return Ok((lba, off));
            }
        }
        // Directory full: grow a subdirectory chain (the root cannot grow).
        match parent {
            DirLoc::Root => Err(FsError::NoSpace),
            DirLoc::Cluster(_) => {
                let (lba, off) = self.grow_dir(parent)?;
                self.write_entry_at(lba, off, &entry)?;
                Ok((lba, off))
            }
        }
    }

    /// Allocate one more cluster for a subdirectory and return its first slot.
    fn grow_dir(&mut self, loc: DirLoc) -> Result<(u64, usize), FsError> {
        let cluster = match loc {
            DirLoc::Root => return Err(FsError::NoSpace),
            DirLoc::Cluster(c) => c,
        };
        let chain = self.chain_clusters(cluster)?;
        let last = *chain.last().ok_or(FsError::Corrupt)?;
        let new = self.alloc_cluster()?;
        if let Err(e) = self.fat_set(last, new) {
            let _ = self.fat_set(new, 0);
            return Err(e);
        }
        self.write_sector_buf(Self::cluster_lba(new), &[0u8; 512])?;
        Ok((Self::cluster_lba(new), 0))
    }

    /// Split a path into (parent directory, last component).
    fn split_parent(&mut self, path: &str) -> Result<(DirLoc, [u8; 11]), FsError> {
        let comps = split_path(path)?;
        if comps.is_empty() {
            return Err(FsError::InvalidPath);
        }
        let (parent_comps, last) = comps.split_at(comps.len() - 1);
        let parent = self.resolve_dir(parent_comps)?;
        Ok((parent, last[0]))
    }

    /// True when `loc` is `ancestor` itself or lives inside it.
    fn is_within(&mut self, loc: DirLoc, ancestor: u16) -> Result<bool, FsError> {
        let mut cur = loc;
        let mut guard = 0u32;
        loop {
            match cur {
                DirLoc::Root => return Ok(false),
                DirLoc::Cluster(c) => {
                    if c == ancestor {
                        return Ok(true);
                    }
                    let sec = self.read_sector_buf(Self::cluster_lba(c))?;
                    let parent = u16::from_le_bytes([sec[32 + 26], sec[32 + 27]]);
                    cur = if parent == 0 {
                        DirLoc::Root
                    } else {
                        DirLoc::Cluster(parent)
                    };
                }
            }
            guard += 1;
            if guard > 4096 {
                return Err(FsError::Corrupt);
            }
        }
    }

    /// Allocate a cluster chain for `data` and write it; returns first cluster (0 if empty).
    fn write_new_chain(&mut self, data: &[u8]) -> Result<u16, FsError> {
        let n = data.len().div_ceil(SECTOR_SIZE);
        let mut chain: Vec<u16> = Vec::new();
        let mut prev: Option<u16> = None;
        for _ in 0..n {
            match self.alloc_cluster() {
                Ok(c) => {
                    if let Some(p) = prev {
                        self.fat_set(p, c)?;
                    }
                    prev = Some(c);
                    chain.push(c);
                }
                Err(e) => {
                    if let Some(&first) = chain.first() {
                        let _ = self.free_chain(first);
                    }
                    return Err(e);
                }
            }
        }
        for (i, &c) in chain.iter().enumerate() {
            let mut sec = [0u8; 512];
            let start = i * SECTOR_SIZE;
            let end = core::cmp::min(start + SECTOR_SIZE, data.len());
            sec[..end - start].copy_from_slice(&data[start..end]);
            self.write_sector_buf(Self::cluster_lba(c), &sec)?;
        }
        Ok(chain.first().copied().unwrap_or(0))
    }

    fn read_chain_data(&mut self, cluster: u16, size: u32) -> Result<Vec<u8>, FsError> {
        if cluster == 0 || size == 0 {
            return Ok(Vec::new());
        }
        let chain = self.chain_clusters(cluster)?;
        let mut out = Vec::new();
        let mut remaining = size as usize;
        for &c in &chain {
            if remaining == 0 {
                break;
            }
            let sec = self.read_sector_buf(Self::cluster_lba(c))?;
            let n = core::cmp::min(remaining, SECTOR_SIZE);
            out.extend_from_slice(&sec[..n]);
            remaining -= n;
        }
        if remaining > 0 {
            return Err(FsError::Corrupt);
        }
        Ok(out)
    }
}

impl<'a, D: Disk + ?Sized> Fat16<'a, D> {
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        self.check_mounted()?;
        let comps = split_path(path)?;
        let loc = self.resolve_dir(&comps)?;
        let mut out = Vec::new();
        for (lba, off) in self.dir_slots(loc)? {
            let e = self.read_entry_at(lba, off)?;
            if e.is_free() {
                continue;
            }
            if e.attr == ATTR_LFN || e.attr & ATTR_VOLUME_ID != 0 {
                continue;
            }
            if is_dot_or_dotdot(&e.raw_name) {
                continue;
            }
            out.push(DirEntry {
                name: display_name(&e.raw_name),
                is_dir: e.is_dir(),
                size: e.size as u64,
                cluster: e.first_cluster,
            });
        }
        Ok(out)
    }

    /// Single level only; the parent must already exist.
    pub fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        if split_path(path)?.is_empty() {
            return Err(FsError::AlreadyExists); // the root already exists
        }
        let (parent, raw) = self.split_parent(path)?;
        if self.find_in_dir(parent, &raw)?.is_some() {
            return Err(FsError::AlreadyExists);
        }
        let cluster = self.alloc_cluster()?;
        // Zero the new directory cluster, then write `.` and `..`.
        let mut sec = [0u8; 512];
        let dot = RawEntry {
            raw_name: *b".          ",
            attr: ATTR_DIRECTORY,
            first_cluster: cluster,
            size: 0,
        };
        let dotdot = RawEntry {
            raw_name: *b"..         ",
            attr: ATTR_DIRECTORY,
            first_cluster: parent.self_cluster(),
            size: 0,
        };
        sec[0..32].copy_from_slice(&dot.serialize());
        sec[32..64].copy_from_slice(&dotdot.serialize());
        if let Err(e) = self.write_sector_buf(Self::cluster_lba(cluster), &sec) {
            let _ = self.free_chain(cluster);
            return Err(e);
        }
        if let Err(e) = self.add_entry(parent, &raw, ATTR_DIRECTORY, cluster, 0) {
            let _ = self.free_chain(cluster);
            return Err(e);
        }
        Ok(())
    }

    /// Only if the directory is empty (only `.`/`..` entries).
    /// On a file: `InvalidPath` (see module docs).
    pub fn rmdir(&mut self, path: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (parent, raw) = self.split_parent(path)?;
        let (lba, off, e) = self
            .find_in_dir(parent, &raw)?
            .ok_or(FsError::NotFound)?;
        if !e.is_dir() {
            return Err(FsError::InvalidPath);
        }
        if e.first_cluster < FIRST_DATA_CLUSTER {
            return Err(FsError::Corrupt);
        }
        let loc = DirLoc::Cluster(e.first_cluster);
        for (slba, soff) in self.dir_slots(loc)? {
            let child = self.read_entry_at(slba, soff)?;
            if child.is_free() || is_dot_or_dotdot(&child.raw_name) {
                continue;
            }
            return Err(FsError::NotEmpty);
        }
        self.free_chain(e.first_cluster)?;
        self.mark_slot_deleted(lba, off)?;
        Ok(())
    }

    /// On a directory: `IsADirectory`.
    pub fn delete(&mut self, path: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (parent, raw) = self.split_parent(path)?;
        let (lba, off, e) = self
            .find_in_dir(parent, &raw)?
            .ok_or(FsError::NotFound)?;
        if e.is_dir() {
            return Err(FsError::IsADirectory);
        }
        if e.first_cluster != 0 {
            self.free_chain(e.first_cluster)?;
        }
        self.mark_slot_deleted(lba, off)?;
        Ok(())
    }

    /// Rename/move, including across directories and renaming directories.
    pub fn rename(&mut self, old: &str, new: &str) -> Result<(), FsError> {
        self.check_mounted()?;
        let (old_parent, old_raw) = self.split_parent(old)?;
        let (old_lba, old_off, old_entry) = self
            .find_in_dir(old_parent, &old_raw)?
            .ok_or(FsError::NotFound)?;
        let (new_parent, new_raw) = self.split_parent(new)?;
        if self.find_in_dir(new_parent, &new_raw)?.is_some() {
            return Err(FsError::AlreadyExists);
        }
        if old_entry.is_dir() {
            if self.is_within(new_parent, old_entry.first_cluster)? {
                return Err(FsError::InvalidPath);
            }
        }
        if old_parent == new_parent {
            let mut updated = old_entry;
            updated.raw_name = new_raw;
            self.write_entry_at(old_lba, old_off, &updated)?;
            return Ok(());
        }
        // Cross-directory move: add in the new parent first, then drop the old slot.
        self.add_entry(
            new_parent,
            &new_raw,
            old_entry.attr,
            old_entry.first_cluster,
            old_entry.size,
        )?;
        if old_entry.is_dir() && old_entry.first_cluster != 0 {
            // Point the moved directory's `..` at its new parent.
            let lba = Self::cluster_lba(old_entry.first_cluster);
            let mut sec = self.read_sector_buf(lba)?;
            sec[32 + 26..32 + 28]
                .copy_from_slice(&new_parent.self_cluster().to_le_bytes());
            self.write_sector_buf(lba, &sec)?;
        }
        self.mark_slot_deleted(old_lba, old_off)?;
        Ok(())
    }

    pub fn exists(&mut self, path: &str) -> Result<bool, FsError> {
        self.check_mounted()?;
        let comps = split_path(path)?;
        if comps.is_empty() {
            return Ok(true);
        }
        match self.resolve_dir(&comps[..comps.len() - 1]) {
            Ok(parent) => Ok(self
                .find_in_dir(parent, &comps[comps.len() - 1])?
                .is_some()),
            Err(FsError::NotFound) | Err(FsError::NotADirectory) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn is_dir(&mut self, path: &str) -> Result<bool, FsError> {
        self.check_mounted()?;
        let comps = split_path(path)?;
        if comps.is_empty() {
            return Ok(true);
        }
        let parent = self.resolve_dir(&comps[..comps.len() - 1])?;
        match self.find_in_dir(parent, &comps[comps.len() - 1])? {
            Some((_, _, e)) => Ok(e.is_dir()),
            None => Err(FsError::NotFound),
        }
    }

    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, FsError> {
        self.check_mounted()?;
        let (parent, raw) = self.split_parent(path)?;
        let (_, _, e) = self
            .find_in_dir(parent, &raw)?
            .ok_or(FsError::NotFound)?;
        if e.is_dir() {
            return Err(FsError::IsADirectory);
        }
        self.read_chain_data(e.first_cluster, e.size)
    }

    /// Create or replace (truncate); the parent must exist.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        self.check_mounted()?;
        let (parent, raw) = self.split_parent(path)?;
        match self.find_in_dir(parent, &raw)? {
            Some((lba, off, e)) => {
                if e.is_dir() {
                    return Err(FsError::IsADirectory);
                }
                if e.first_cluster != 0 {
                    self.free_chain(e.first_cluster)?;
                }
                let first = self.write_new_chain(data)?;
                let mut updated = e;
                updated.first_cluster = first;
                updated.size = data.len() as u32;
                self.write_entry_at(lba, off, &updated)?;
                Ok(())
            }
            None => {
                let first = self.write_new_chain(data)?;
                match self.add_entry(parent, &raw, ATTR_ARCHIVE, first, data.len() as u32) {
                    Ok(_) => Ok(()),
                    Err(e) => {
                        if first != 0 {
                            let _ = self.free_chain(first);
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    pub fn open(&mut self, path: &str, mode: OpenMode) -> Result<FileHandle, FsError> {
        self.check_mounted()?;
        let (parent, raw) = self.split_parent(path)?;
        let found = self.find_in_dir(parent, &raw)?;
        match mode {
            OpenMode::Read => {
                let (lba, off, e) = found.ok_or(FsError::NotFound)?;
                if e.is_dir() {
                    return Err(FsError::IsADirectory);
                }
                Ok(FileHandle {
                    entry_lba: lba,
                    entry_off: off,
                    chain: self.chain_clusters(e.first_cluster)?,
                    size: e.size as u64,
                    pos: 0,
                    mode,
                })
            }
            OpenMode::Write => {
                let (lba, off) = match found {
                    Some((lba, off, e)) => {
                        if e.is_dir() {
                            return Err(FsError::IsADirectory);
                        }
                        if e.first_cluster != 0 {
                            self.free_chain(e.first_cluster)?;
                        }
                        let mut truncated = e;
                        truncated.first_cluster = 0;
                        truncated.size = 0;
                        self.write_entry_at(lba, off, &truncated)?;
                        (lba, off)
                    }
                    None => self.add_entry(parent, &raw, ATTR_ARCHIVE, 0, 0)?,
                };
                Ok(FileHandle {
                    entry_lba: lba,
                    entry_off: off,
                    chain: Vec::new(),
                    size: 0,
                    pos: 0,
                    mode,
                })
            }
            OpenMode::ReadWrite => {
                let (lba, off, chain, size) = match found {
                    Some((lba, off, e)) => {
                        if e.is_dir() {
                            return Err(FsError::IsADirectory);
                        }
                        let chain = self.chain_clusters(e.first_cluster)?;
                        (lba, off, chain, e.size as u64)
                    }
                    None => {
                        let (lba, off) = self.add_entry(parent, &raw, ATTR_ARCHIVE, 0, 0)?;
                        (lba, off, Vec::new(), 0)
                    }
                };
                Ok(FileHandle {
                    entry_lba: lba,
                    entry_off: off,
                    chain,
                    size,
                    pos: 0,
                    mode,
                })
            }
        }
    }

    /// Read up to `buf.len()` bytes from the handle's position. `Ok(0)` at EOF.
    pub fn read(&mut self, handle: &mut FileHandle, buf: &mut [u8]) -> Result<usize, FsError> {
        self.check_mounted()?;
        if buf.is_empty() || handle.pos >= handle.size {
            return Ok(0);
        }
        let to_read = core::cmp::min(buf.len() as u64, handle.size - handle.pos) as usize;
        let mut done = 0usize;
        while done < to_read {
            let pos = handle.pos + done as u64;
            let idx = (pos / SECTOR_SIZE as u64) as usize;
            let off = (pos % SECTOR_SIZE as u64) as usize;
            let cluster = *handle.chain.get(idx).ok_or(FsError::Corrupt)?;
            let sec = self.read_sector_buf(Self::cluster_lba(cluster))?;
            let n = core::cmp::min(SECTOR_SIZE - off, to_read - done);
            buf[done..done + n].copy_from_slice(&sec[off..off + n]);
            done += n;
        }
        handle.pos += done as u64;
        Ok(done)
    }

    /// Write all of `data` at the handle's position, allocating clusters as
    /// needed and extending the file. Returns bytes written.
    pub fn write(&mut self, handle: &mut FileHandle, data: &[u8]) -> Result<usize, FsError> {
        self.check_mounted()?;
        if handle.mode == OpenMode::Read {
            return Err(FsError::InvalidPath);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = handle.pos + data.len() as u64;
        let needed = end.div_ceil(SECTOR_SIZE as u64) as usize;
        while handle.chain.len() < needed {
            let c = self.alloc_cluster()?;
            if let Some(&last) = handle.chain.last() {
                self.fat_set(last, c)?;
            }
            handle.chain.push(c);
        }
        let mut done = 0usize;
        while done < data.len() {
            let pos = handle.pos + done as u64;
            let idx = (pos / SECTOR_SIZE as u64) as usize;
            let off = (pos % SECTOR_SIZE as u64) as usize;
            let cluster = handle.chain[idx];
            let mut sec = self.read_sector_buf(Self::cluster_lba(cluster))?;
            let n = core::cmp::min(SECTOR_SIZE - off, data.len() - done);
            sec[off..off + n].copy_from_slice(&data[done..done + n]);
            self.write_sector_buf(Self::cluster_lba(cluster), &sec)?;
            done += n;
        }
        handle.pos += done as u64;
        if handle.pos > handle.size {
            handle.size = handle.pos;
        }
        Ok(done)
    }

    /// Flush the directory entry (first cluster and size) and release the handle.
    pub fn close(&mut self, handle: FileHandle) -> Result<(), FsError> {
        self.check_mounted()?;
        let mut e = self.read_entry_at(handle.entry_lba, handle.entry_off)?;
        e.first_cluster = handle.chain.first().copied().unwrap_or(0);
        e.size = handle.size as u32;
        self.write_entry_at(handle.entry_lba, handle.entry_off, &e)?;
        Ok(())
    }

    pub fn file_size(&self, handle: &FileHandle) -> u64 {
        handle.size
    }

    /// Free data bytes. Does not require a mount (fixed geometry).
    pub fn free_bytes(&mut self) -> u64 {
        let mut free = 0u64;
        let mut c = FIRST_DATA_CLUSTER;
        while c <= LAST_DATA_CLUSTER {
            if let Ok(v) = self.fat_get(c) {
                if v == 0 {
                    free += 1;
                }
            }
            c += 1;
        }
        free * SECTOR_SIZE as u64
    }

    pub fn total_bytes(&self) -> u64 {
        DATA_CLUSTERS * SECTOR_SIZE as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // Each test builds its own disk/fs pair inline (a Fat16 borrows its disk,
    // so a shared helper returning both is not expressible without unsafe).

    #[test]
    fn format_mount_roundtrip() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.mount().unwrap();
        assert_eq!(fs.list_dir("/").unwrap(), Vec::new());
        assert_eq!(fs.total_bytes(), 32479 * 512);
        assert!(fs.free_bytes() > 0);
    }

    #[test]
    fn mount_rejects_zeroed_disk() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        assert_eq!(fs.mount(), Err(FsError::NotFormatted));
        assert_eq!(fs.list_dir("/"), Err(FsError::NotFormatted));
    }

    #[test]
    fn is_fat16_true_and_false() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        assert!(!Fat16::<RamDisk>::is_fat16(&mut disk));
        {
            let mut fs = Fat16::new(&mut disk);
            fs.format().unwrap();
        }
        assert!(Fat16::<RamDisk>::is_fat16(&mut disk));
        // Garbage in sector 0 destroys the signature.
        let mut garbage = [0xAAu8; 512];
        garbage[510] = 0x55;
        garbage[511] = 0xAA;
        disk.write_sector(0, &garbage).unwrap();
        assert!(!Fat16::<RamDisk>::is_fat16(&mut disk));
    }

    #[test]
    fn mkdir_and_list_nested_dirs() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.mkdir("/DOCS").unwrap();
        fs.mkdir("/DOCS/SUB").unwrap();
        assert_eq!(fs.mkdir("/DOCS"), Err(FsError::AlreadyExists));
        assert_eq!(fs.mkdir("/NOPE/SUB"), Err(FsError::NotFound));
        let root = fs.list_dir("/").unwrap();
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].name, "DOCS");
        assert!(root[0].is_dir);
        let docs = fs.list_dir("/DOCS").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].name, "SUB");
        assert!(docs[0].is_dir);
        assert_eq!(fs.list_dir("/DOCS/SUB").unwrap(), Vec::new());
        // Trailing slash on a directory path is allowed.
        assert_eq!(fs.list_dir("/DOCS/").unwrap().len(), 1);
        assert!(fs.is_dir("/DOCS").unwrap());
        assert!(fs.is_dir("/").unwrap());
        assert!(fs.exists("/DOCS/SUB").unwrap());
        assert!(!fs.exists("/DOCS/MISSING").unwrap());
        assert!(!fs.exists("/MISSING/FILE.TXT").unwrap());
    }

    #[test]
    fn write_read_roundtrip_in_subdir() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.mkdir("/DOCS").unwrap();
        fs.write_file("/DOCS/NOTES.TXT", b"hello fat16").unwrap();
        assert_eq!(fs.read_file("/DOCS/NOTES.TXT").unwrap(), b"hello fat16");
        let entries = fs.list_dir("/DOCS").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "NOTES.TXT");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[0].size, 11);
        assert_eq!(fs.read_file("/DOCS/MISSING.TXT"), Err(FsError::NotFound));
        assert_eq!(fs.read_file("/DOCS"), Err(FsError::IsADirectory));
        assert_eq!(
            fs.write_file("/NOPE/F.TXT", b"x"),
            Err(FsError::NotFound)
        );
    }

    #[test]
    fn streaming_open_write_read_close() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        let mut h = fs.open("/STREAM.BIN", OpenMode::Write).unwrap();
        assert_eq!(fs.file_size(&h), 0);
        assert_eq!(fs.write(&mut h, b"ABCDEF").unwrap(), 6);
        assert_eq!(fs.write(&mut h, b"GHIJ").unwrap(), 4);
        assert_eq!(fs.file_size(&h), 10);
        fs.close(h).unwrap();
        assert_eq!(fs.read_file("/STREAM.BIN").unwrap(), b"ABCDEFGHIJ");

        let mut h = fs.open("/STREAM.BIN", OpenMode::Read).unwrap();
        let mut buf = [0u8; 3];
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"ABC");
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"DEF");
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"GHI");
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 1);
        assert_eq!(&buf[..1], b"J");
        // EOF reads return 0.
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 0);
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 0);
        fs.close(h).unwrap();

        assert!(matches!(
            fs.open("/MISSING.BIN", OpenMode::Read),
            Err(FsError::NotFound)
        ));
    }

    #[test]
    fn open_readwrite_creates_without_truncating() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.write_file("/RW.TXT", b"0123456789").unwrap();
        let mut h = fs.open("/RW.TXT", OpenMode::ReadWrite).unwrap();
        assert_eq!(fs.file_size(&h), 10);
        assert_eq!(fs.write(&mut h, b"AB").unwrap(), 2);
        fs.close(h).unwrap();
        assert_eq!(fs.read_file("/RW.TXT").unwrap(), b"AB23456789");
        // ReadWrite creates a missing file.
        let h = fs.open("/NEW.TXT", OpenMode::ReadWrite).unwrap();
        assert_eq!(fs.file_size(&h), 0);
        fs.close(h).unwrap();
        assert!(fs.exists("/NEW.TXT").unwrap());
        assert_eq!(fs.read_file("/NEW.TXT").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn delete_and_errors() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.write_file("/GONE.TXT", b"bye").unwrap();
        fs.mkdir("/ADIR").unwrap();
        assert_eq!(fs.delete("/ADIR"), Err(FsError::IsADirectory));
        assert_eq!(fs.delete("/MISSING.TXT"), Err(FsError::NotFound));
        fs.delete("/GONE.TXT").unwrap();
        assert!(!fs.exists("/GONE.TXT").unwrap());
        assert_eq!(fs.read_file("/GONE.TXT"), Err(FsError::NotFound));
    }

    #[test]
    fn rename_same_dir_and_cross_dir() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.mkdir("/A").unwrap();
        fs.mkdir("/B").unwrap();
        fs.write_file("/A/OLD.TXT", b"data").unwrap();
        fs.write_file("/B/TAKEN.TXT", b"other").unwrap();
        assert_eq!(
            fs.rename("/A/OLD.TXT", "/B/TAKEN.TXT"),
            Err(FsError::AlreadyExists)
        );
        fs.rename("/A/OLD.TXT", "/A/NEW.TXT").unwrap();
        assert!(!fs.exists("/A/OLD.TXT").unwrap());
        assert_eq!(fs.read_file("/A/NEW.TXT").unwrap(), b"data");
        fs.rename("/A/NEW.TXT", "/B/MOVED.TXT").unwrap();
        assert!(!fs.exists("/A/NEW.TXT").unwrap());
        assert_eq!(fs.read_file("/B/MOVED.TXT").unwrap(), b"data");
        // Renaming a directory moves its contents with it.
        fs.mkdir("/A/SUB").unwrap();
        fs.write_file("/A/SUB/INNER.TXT", b"inner").unwrap();
        fs.rename("/A/SUB", "/B/SUB").unwrap();
        assert_eq!(fs.read_file("/B/SUB/INNER.TXT").unwrap(), b"inner");
        assert!(!fs.exists("/A/SUB").unwrap());
        // Cannot move a directory into itself.
        assert_eq!(
            fs.rename("/B/SUB", "/B/SUB/INNER2"),
            Err(FsError::InvalidPath)
        );
        assert_eq!(fs.rename("/NOPE.TXT", "/X.TXT"), Err(FsError::NotFound));
    }

    #[test]
    fn rmdir_empty_vs_nonempty() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.mkdir("/EMPTY").unwrap();
        fs.mkdir("/FULL").unwrap();
        fs.write_file("/FULL/F.TXT", b"x").unwrap();
        fs.write_file("/AFILE.TXT", b"x").unwrap();
        assert_eq!(fs.rmdir("/FULL"), Err(FsError::NotEmpty));
        assert_eq!(fs.rmdir("/MISSING"), Err(FsError::NotFound));
        assert_eq!(fs.rmdir("/AFILE.TXT"), Err(FsError::InvalidPath));
        fs.delete("/FULL/F.TXT").unwrap();
        fs.rmdir("/FULL").unwrap();
        fs.rmdir("/EMPTY").unwrap();
        assert!(!fs.exists("/FULL").unwrap());
        assert_eq!(fs.list_dir("/").unwrap().len(), 1); // only AFILE.TXT left
    }

    #[test]
    fn invalid_names_rejected() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        assert_eq!(
            fs.write_file("/BAD NAME.TXT", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(
            fs.write_file("/TOOLONGNAME.TXT", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(
            fs.write_file("/A.B.C", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(
            fs.write_file("/LONGEXT.TOOLONG", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(
            fs.write_file("/../ESCAPE.TXT", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(
            fs.write_file("/./DOT.TXT", b"x"),
            Err(FsError::InvalidName)
        );
        assert_eq!(fs.write_file("", b"x"), Err(FsError::InvalidPath));
        assert_eq!(
            fs.write_file("/DOCS//X.TXT", b"x"),
            Err(FsError::InvalidPath)
        );
        assert_eq!(
            fs.write_file("RELATIVE.TXT", b"x"),
            Err(FsError::InvalidPath)
        );
        assert_eq!(fs.mkdir("/"), Err(FsError::AlreadyExists));
        assert_eq!(fs.delete("/"), Err(FsError::InvalidPath));
    }

    #[test]
    fn free_bytes_decreases_after_write() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        let before = fs.free_bytes();
        assert_eq!(before, fs.total_bytes());
        fs.write_file("/BIG.BIN", &[0x5Au8; 2048]).unwrap();
        let after = fs.free_bytes();
        assert_eq!(before - after, 2048);
        fs.delete("/BIG.BIN").unwrap();
        assert_eq!(fs.free_bytes(), before);
    }

    #[test]
    fn multi_cluster_roundtrip() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        let data: Vec<u8> = (0..3072u32).map(|i| (i % 251) as u8).collect();
        fs.write_file("/MULTI.BIN", &data).unwrap();
        assert_eq!(fs.read_file("/MULTI.BIN").unwrap(), data);
        // Streaming read across cluster boundaries.
        let mut h = fs.open("/MULTI.BIN", OpenMode::Read).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1000];
        loop {
            let n = fs.read(&mut h, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        fs.close(h).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn empty_file() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.write_file("/EMPTY.TXT", &[]).unwrap();
        assert_eq!(fs.read_file("/EMPTY.TXT").unwrap(), Vec::<u8>::new());
        assert_eq!(fs.list_dir("/").unwrap()[0].size, 0);
        let mut h = fs.open("/EMPTY.TXT", OpenMode::Read).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(fs.read(&mut h, &mut buf).unwrap(), 0);
        fs.close(h).unwrap();
    }

    #[test]
    fn overwrite_truncates() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.write_file("/F.TXT", &[b'A'; 1500]).unwrap();
        let free_after_big = fs.free_bytes();
        fs.write_file("/F.TXT", b"short").unwrap();
        assert_eq!(fs.read_file("/F.TXT").unwrap(), b"short");
        assert!(fs.free_bytes() > free_after_big);
        // Streaming Write mode also truncates.
        let mut h = fs.open("/F.TXT", OpenMode::Write).unwrap();
        fs.write(&mut h, b"xy").unwrap();
        fs.close(h).unwrap();
        assert_eq!(fs.read_file("/F.TXT").unwrap(), b"xy");
    }

    #[test]
    fn ramdisk_and_offsetdisk() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        assert_eq!(disk.num_sectors(), TOTAL_SECTORS);
        let mut buf = [0u8; 512];
        assert_eq!(
            disk.read_sector(TOTAL_SECTORS, &mut buf),
            Err(DiskError::OutOfRange)
        );
        assert_eq!(
            disk.write_sector(TOTAL_SECTORS, &buf),
            Err(DiskError::OutOfRange)
        );
        let mut off = OffsetDisk::new(RamDisk::new(DISK_SIZE as usize), 0, TOTAL_SECTORS);
        assert_eq!(off.num_sectors(), TOTAL_SECTORS);
        {
            let mut fs = Fat16::new(&mut off);
            fs.format().unwrap();
            fs.write_file("/VIA-OFF.TXT", b"offset").unwrap();
            assert_eq!(fs.read_file("/VIA-OFF.TXT").unwrap(), b"offset");
        }
        let mut inner = off.into_inner();
        assert!(Fat16::<RamDisk>::is_fat16(&mut inner));
    }

    /// A disk wrapper that counts sector reads, to prove the
    /// single-sector cache collapses repeated reads of one sector.
    /// The counter is shared (`Rc<Cell>`) so the test can read and
    /// reset it while the filesystem still borrows the disk.
    struct CountingDisk {
        inner: RamDisk,
        reads: alloc::rc::Rc<core::cell::Cell<u64>>,
    }

    impl CountingDisk {
        fn new(size_bytes: usize, reads: alloc::rc::Rc<core::cell::Cell<u64>>) -> Self {
            Self {
                inner: RamDisk::new(size_bytes),
                reads,
            }
        }
    }

    impl Disk for CountingDisk {
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
            self.reads.set(self.reads.get() + 1);
            self.inner.read_sector(lba, buf)
        }

        fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
            self.inner.write_sector(lba, buf)
        }

        fn num_sectors(&self) -> u64 {
            self.inner.num_sectors()
        }
    }

    #[test]
    fn root_listing_reads_each_sector_once() {
        use alloc::rc::Rc;
        use core::cell::Cell;
        let reads = Rc::new(Cell::new(0u64));
        let mut disk = CountingDisk::new(DISK_SIZE as usize, Rc::clone(&reads));
        let mut fs = Fat16::new(&mut disk);
        fs.format().unwrap();
        fs.write_file("/A.TXT", b"aaa").unwrap();
        fs.write_file("/B.TXT", b"bbb").unwrap();
        fs.mkdir("/SUB").unwrap();
        // A root listing touches 512 entry slots but only 32
        // distinct sectors; without the cache it would issue 512
        // reads. On USB 1.1 that costs ~10 s per listing.
        reads.set(0);
        let entries = fs.list_dir("/").unwrap();
        assert_eq!(entries.len(), 3);
        assert!(reads.get() <= 40, "root listing did {} reads", reads.get());
        // Write-through coherence: a file created after the listing
        // is visible in the next listing (no stale cached sector).
        fs.write_file("/C.TXT", b"ccc").unwrap();
        reads.set(0);
        let entries = fs.list_dir("/").unwrap();
        assert_eq!(entries.len(), 4);
        assert!(entries.iter().any(|e| e.name == "C.TXT"));
        assert!(reads.get() <= 40, "second listing did {} reads", reads.get());
    }

    #[test]
    fn fat_mirroring_and_remount_persists() {
        let mut disk = RamDisk::new(DISK_SIZE as usize);
        {
            let mut fs = Fat16::new(&mut disk);
            fs.format().unwrap();
            fs.mkdir("/KEEP").unwrap();
            fs.write_file("/KEEP/DATA.BIN", &[1u8, 2, 3, 4, 5]).unwrap();
        }
        // Both FAT copies agree: FAT[1] entry for the file's cluster is EOC.
        let fat1 = disk.as_bytes()[512..1024].to_vec();
        let fat2 = disk.as_bytes()[512 + 128 * 512..1024 + 128 * 512].to_vec();
        assert_eq!(fat1, fat2);
        // A fresh mount sees the same files.
        let mut fs = Fat16::new(&mut disk);
        fs.mount().unwrap();
        assert_eq!(fs.read_file("/KEEP/DATA.BIN").unwrap(), vec![1u8, 2, 3, 4, 5]);
        assert_eq!(fs.list_dir("/KEEP").unwrap().len(), 1);
    }
}
