//! mkfat: build a 16 MiB FAT16 disk image for CCPM64.
//!
//! Usage: `mkfat <output.img> [hostpath:fatpath ...]`
//!
//! Each extra argument is `hostpath:fatpath` (fatpath like `/TICK.BIN`
//! or `/DOCS/NOTES.TXT`). The image always also contains the embedded
//! seed file `/README.TXT` (from `seed/README.TXT`, baked in at compile
//! time via `include_str!`). Parent directories of seeded files are
//! auto-created as needed.

use fatfs::{Fat16, RamDisk, DISK_SIZE};
use std::env;
use std::fs;
use std::process::exit;

const SEED_README: &str = include_str!("../seed/README.TXT");
const SEED_PATH: &str = "/README.TXT";

fn main() {
    if let Err(msg) = run() {
        eprintln!("mkfat: {msg}");
        eprintln!("usage: mkfat <output.img> [hostpath:fatpath ...]");
        exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        return Err("missing output image path".into());
    }
    let out = args[1].clone();

    let mut disk = RamDisk::new(DISK_SIZE as usize);
    let mut written = 0usize;
    let free: u64;
    {
        let mut fs = Fat16::new(&mut disk);
        fs.format().map_err(|e| format!("format failed: {e:?}"))?;

        fs.write_file(SEED_PATH, SEED_README.as_bytes())
            .map_err(|e| format!("cannot write seed {SEED_PATH}: {e:?}"))?;
        written += 1;

        for spec in &args[2..] {
            let (host, fat) = spec
                .split_once(':')
                .ok_or_else(|| format!("bad file spec '{spec}' (want hostpath:fatpath)"))?;
            let fat = fat.to_uppercase();
            let data = fs::read(host).map_err(|e| format!("cannot read '{host}': {e}"))?;
            ensure_parent_dirs(&mut fs, &fat)?;
            fs.write_file(&fat, &data)
                .map_err(|e| format!("cannot write '{fat}': {e:?}"))?;
            written += 1;
        }
        free = fs.free_bytes();
    }

    let bytes = disk.into_bytes();
    fs::write(&out, &bytes).map_err(|e| format!("cannot write '{out}': {e}"))?;

    println!("image: {out}");
    println!("size: {} bytes", bytes.len());
    println!("files written: {written}");
    println!("free: {free} bytes");
    Ok(())
}

/// Parent directory of a FAT path: "/DOCS/NOTES.TXT" -> "/DOCS", "/TICK.BIN" -> "/".
fn parent_of(fatpath: &str) -> &str {
    match fatpath.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &fatpath[..i],
    }
}

/// Create each missing ancestor of `fatpath`, ignoring AlreadyExists.
fn ensure_parent_dirs(fs: &mut Fat16<'_, RamDisk>, fatpath: &str) -> Result<(), String> {
    let parent = parent_of(fatpath);
    if parent == "/" {
        return Ok(());
    }
    let mut prefix = String::new();
    for comp in parent.split('/').filter(|c| !c.is_empty()) {
        prefix.push('/');
        prefix.push_str(comp);
        match fs.mkdir(&prefix) {
            Ok(()) => {}
            Err(fatfs::FsError::AlreadyExists) => {}
            Err(e) => return Err(format!("cannot create directory '{prefix}': {e:?}")),
        }
    }
    Ok(())
}
