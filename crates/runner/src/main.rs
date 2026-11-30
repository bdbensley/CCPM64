//! Runner: builds the UEFI disk image for the kernel and launches QEMU.
//!
//! The kernel is an artifact dependency (built for
//! `x86_64-unknown-none`); its path arrives via the
//! `CARGO_BIN_FILE_KERNEL` environment variable (cargo bindeps).
//!
//! Usage:
//!   runner [--image-only] [--image <path>] [--disk <path>] [-- <qemu args>...]
//!
//! Default: build the UEFI image at `disk/boot.img`, then launch QEMU
//! interactively (serial console on stdio, no graphical display).
//! The FAT disk is attached as the second IDE drive (primary slave,
//! index 1) so the kernel's ATA driver finds it as drive 1.

use bootloader::DiskImageBuilder;
use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const OVMF_CODE: &str = "/usr/share/OVMF/OVMF_CODE_4M.fd";
const OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";

fn workspace_root() -> PathBuf {
    // The runner runs from the workspace root (build.sh/run.sh cd there).
    env::current_dir().expect("cannot get current dir")
}

fn main() -> ExitCode {
    let mut image_only = false;
    let mut image_path: Option<String> = None;
    let mut disk_path: Option<String> = None;
    let mut extra_qemu_args: Vec<String> = Vec::new();
    let mut args = env::args().skip(1);
    let mut after_dashdash = false;
    while let Some(arg) = args.next() {
        if after_dashdash {
            extra_qemu_args.push(arg);
            continue;
        }
        match arg.as_str() {
            "--image-only" => image_only = true,
            "--image" => image_path = args.next(),
            "--disk" => disk_path = args.next(),
            "--" => after_dashdash = true,
            other => {
                eprintln!("runner: unknown argument: {}", other);
                return ExitCode::from(2);
            }
        }
    }

    let root = workspace_root();
    let kernel_path = env!("CARGO_BIN_FILE_KERNEL");
    let image = image_path
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("disk/boot.img"));
    let disk = disk_path
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("disk/fat.img"));

    // ---- Build the UEFI image ----
    println!("runner: building UEFI image from {}", kernel_path);
    let builder = DiskImageBuilder::new(PathBuf::from(kernel_path));
    if let Err(e) = builder.create_uefi_image(&image) {
        eprintln!("runner: failed to create UEFI image: {:?}", e);
        return ExitCode::from(1);
    }
    println!("runner: UEFI image at {}", image.display());

    if image_only {
        return ExitCode::SUCCESS;
    }

    if !disk.exists() {
        eprintln!(
            "runner: FAT disk image not found at {} (run build.sh first)",
            disk.display()
        );
        return ExitCode::from(1);
    }

    // ---- Launch QEMU ----
    // OVMF needs a writable copy of its vars (NVRAM).
    let vars_copy = env::temp_dir().join("cpm64-ovmf-vars.fd");
    if let Err(e) = std::fs::copy(OVMF_VARS, &vars_copy) {
        eprintln!("runner: cannot copy OVMF vars: {}", e);
        return ExitCode::from(1);
    }

    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.arg("-m").arg("128");
    qemu.arg("-drive").arg(format!(
        "if=pflash,format=raw,unit=0,readonly=on,file={}",
        OVMF_CODE
    ));
    qemu.arg("-drive").arg(format!(
        "if=pflash,format=raw,unit=1,file={}",
        vars_copy.display()
    ));
    qemu.arg("-drive").arg(format!(
        "file={},format=raw,if=ide,index=0",
        image.display()
    ));
    qemu.arg("-drive").arg(format!(
        "file={},format=raw,if=ide,index=1",
        disk.display()
    ));
    qemu.arg("-serial").arg("mon:stdio");
    qemu.arg("-display").arg("none");
    qemu.arg("-device").arg("isa-debug-exit,iobase=0xf4,iosize=0x04");
    for a in &extra_qemu_args {
        qemu.arg(a);
    }

    println!("runner: launching QEMU (Ctrl-A X to quit the monitor, BYE to shut down)");
    let status = match qemu.status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("runner: failed to launch QEMU: {}", e);
            return ExitCode::from(1);
        }
    };
    // isa-debug-exit makes QEMU exit with (value<<1)|1; writing 0 (BYE)
    // gives exit code 1, which is the clean-shutdown signal.
    match status.code() {
        Some(1) => {
            println!("runner: QEMU exited (clean shutdown via BYE)");
            ExitCode::SUCCESS
        }
        Some(code) => {
            println!("runner: QEMU exited with code {}", code);
            ExitCode::from(code as u8)
        }
        None => ExitCode::from(1),
    }
}
