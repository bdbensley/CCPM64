//! ccpm64-sys — user library for native 64-bit CCPM64 programs.
//!
//! Programs are `no_std` Rust binaries. The kernel jumps to `_start`
//! with:
//! * RBX = address of the kernel API entry
//!   (`extern "C" fn api_entry(func: u64, arg1: u64, arg2: u64, arg3: u64) -> u64`)
//! * RSP = top of the task's stack (the exit stub's address is pushed,
//!   so a bare `ret` returns to the kernel's task exit)
//!
//! `_start` (here) captures RBX, calls the program's `main`, then
//! exits via API function 0. Every API call goes through the entry
//! in RBX.
//!
//! API function numbers (see the CCPM64 README):
//! * 0 exit, 1 print_char, 2 print_str, 3 read_char, 4 read_line,
//! * 5 open, 6 read, 7 write, 8 close,
//! * 9 mkdir, 10 chdir, 11 getcwd, 12 spawn,
//! * 13 sleep, 14 yield, 15 get_ticks, 16 delete, 17 rename.
//!
//! A program crate looks like:
//! ```ignore
//! #![no_std]
//! #![no_main]
//! use ccpm64_sys::*;
//!
//! #[no_mangle]
//! pub extern "C" fn main() -> i32 {
//!     print_str("Hello from CCPM64!\r\n");
//!     0
//! }
//! ```

#![no_std]

use core::arch::asm;

/// The kernel API entry address, captured from RBX by `_start`.
static mut API_ENTRY: u64 = 0;

/// Error sentinel returned by API calls that fail (u64::MAX).
pub const API_ERROR: u64 = u64::MAX;

extern "C" {
    /// The program's entry point, defined by the program crate.
    fn main() -> i32;
}

/// Program entry point. The kernel jumps here (the linker script sets
/// ENTRY(_start)). RBX holds the API entry address.
/// Placed in its own section so the linker script can put it first
/// (at the program load address).
#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start() -> ! {
    let entry: u64;
    unsafe {
        asm!("mov {}, rbx", out(reg) entry, options(nostack));
        API_ENTRY = entry;
    }
    let code = unsafe { main() };
    exit(code);
}

/// Call the kernel API. `func` is the function number; `arg1..arg3`
/// are its arguments. Returns the result in RAX (u64::MAX on error
/// for calls that can fail).
pub fn api(func: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    let entry = unsafe { API_ENTRY };
    let ret: u64;
    unsafe {
        asm!(
            "call {entry}",
            entry = in(reg) entry,
            in("rdi") func,
            in("rsi") arg1,
            in("rdx") arg2,
            in("rcx") arg3,
            lateout("rax") ret,
            clobber_abi("C"),
        );
    }
    ret
}

/// Exit the program (API function 0). Returns to the kernel, which
/// ends this task.
pub fn exit(_code: i32) -> ! {
    api(0, 0, 0, 0);
    // Function 0 should never return; loop forever if it does.
    loop {
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// Print one character (API function 1).
pub fn print_char(ch: u8) {
    api(1, ch as u64, 0, 0);
}

/// Print a NUL-terminated string (API function 2).
pub fn print_str(s: &str) {
    let mut buf = [0u8; 256];
    let n = s.len().min(255);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    buf[n] = 0;
    api(2, buf.as_ptr() as u64, 0, 0);
}

/// Read one console character, blocking (API function 3). The kernel
/// yields the CPU while waiting, so other tasks keep running.
pub fn read_char() -> u8 {
    api(3, 0, 0, 0) as u8
}

/// Read a console line into `buf` (API function 4). Returns the
/// number of bytes read (without the trailing CR).
pub fn read_line(buf: &mut [u8]) -> usize {
    api(4, buf.as_mut_ptr() as u64, buf.len() as u64, 0) as usize
}

/// Open modes (API function 5, arg2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// Open for reading; fails if the file does not exist.
    Read = 0,
    /// Create or truncate, open for writing.
    Write = 1,
    /// Open for reading and writing; create if missing, no truncate.
    ReadWrite = 2,
}

/// An open file (a kernel file handle).
pub struct File {
    handle: u64,
}

impl File {
    /// Open a file. Paths are resolved against the kernel's current
    /// directory (absolute paths start with `/`). Returns None on
    /// failure.
    pub fn open(path: &str, mode: OpenMode) -> Option<File> {
        let mut buf = [0u8; 256];
        let n = path.len().min(255);
        buf[..n].copy_from_slice(&path.as_bytes()[..n]);
        buf[n] = 0;
        let h = api(5, buf.as_ptr() as u64, mode as u64, 0);
        if h == API_ERROR {
            None
        } else {
            Some(File { handle: h })
        }
    }

    /// Read up to `buf.len()` bytes. Returns the number of bytes
    /// read (0 at end of file), or None on error.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let n = api(6, self.handle, buf.as_mut_ptr() as u64, buf.len() as u64);
        if n == API_ERROR {
            None
        } else {
            Some(n as usize)
        }
    }

    /// Write all of `data`. Returns the number of bytes written, or
    /// None on error.
    pub fn write(&mut self, data: &[u8]) -> Option<usize> {
        let n = api(7, self.handle, data.as_ptr() as u64, data.len() as u64);
        if n == API_ERROR {
            None
        } else {
            Some(n as usize)
        }
    }

    /// Close the file (API function 8).
    pub fn close(self) {
        api(8, self.handle, 0, 0);
    }
}

/// Create a directory (API function 9). `path` is resolved against
/// the current directory. Returns true on success.
pub fn mkdir(path: &str) -> bool {
    let mut buf = [0u8; 256];
    let n = path.len().min(255);
    buf[..n].copy_from_slice(&path.as_bytes()[..n]);
    buf[n] = 0;
    api(9, buf.as_ptr() as u64, 0, 0) != API_ERROR
}

/// Change the current directory (API function 10). Returns true on
/// success.
pub fn chdir(path: &str) -> bool {
    let mut buf = [0u8; 256];
    let n = path.len().min(255);
    buf[..n].copy_from_slice(&path.as_bytes()[..n]);
    buf[n] = 0;
    api(10, buf.as_ptr() as u64, 0, 0) != API_ERROR
}

/// Get the current directory into `buf` (API function 11). Returns
/// the number of bytes written (without a trailing NUL).
pub fn getcwd(buf: &mut [u8]) -> usize {
    api(11, buf.as_mut_ptr() as u64, buf.len() as u64, 0) as usize
}

/// Start a program as a background task (API function 12). Returns
/// the task id, or None on failure.
pub fn spawn(path: &str, args: &str) -> Option<u32> {
    let mut pbuf = [0u8; 256];
    let n = path.len().min(255);
    pbuf[..n].copy_from_slice(&path.as_bytes()[..n]);
    pbuf[n] = 0;
    let mut abuf = [0u8; 128];
    let m = args.len().min(127);
    abuf[..m].copy_from_slice(&args.as_bytes()[..m]);
    abuf[m] = 0;
    let id = api(12, pbuf.as_ptr() as u64, abuf.as_ptr() as u64, 0);
    if id == API_ERROR {
        None
    } else {
        Some(id as u32)
    }
}

/// Sleep for `ticks` timer ticks (100 ticks = 1 second; API
/// function 13). Other tasks run while this one sleeps.
pub fn sleep(ticks: u64) {
    api(13, ticks, 0, 0);
}

/// Yield the CPU to another task (API function 14).
pub fn yield_now() {
    api(14, 0, 0, 0);
}

/// Current tick count (API function 15). 100 ticks = 1 second.
pub fn get_ticks() -> u64 {
    api(15, 0, 0, 0)
}

/// Delete a file (API function 16). Returns true on success.
pub fn delete(path: &str) -> bool {
    let mut buf = [0u8; 256];
    let n = path.len().min(255);
    buf[..n].copy_from_slice(&path.as_bytes()[..n]);
    buf[n] = 0;
    api(16, buf.as_ptr() as u64, 0, 0) != API_ERROR
}

/// Rename a file or directory (API function 17). Returns true on
/// success.
pub fn rename(old: &str, new: &str) -> bool {
    let mut obuf = [0u8; 256];
    let n = old.len().min(255);
    obuf[..n].copy_from_slice(&old.as_bytes()[..n]);
    obuf[n] = 0;
    let mut nbuf = [0u8; 256];
    let m = new.len().min(255);
    nbuf[..m].copy_from_slice(&new.as_bytes()[..m]);
    nbuf[m] = 0;
    api(17, obuf.as_ptr() as u64, nbuf.as_ptr() as u64, 0) != API_ERROR
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    print_str("\r\nProgram panic\r\n");
    exit(1);
}
