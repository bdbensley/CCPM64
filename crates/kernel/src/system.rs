//! The shell's `System` implementation and the kernel API entry for
//! user programs.
//!
//! All shared state lives in globals (the shell runs as a task, and
//! user programs call the API from their own tasks):
//! * [`DRIVES`] — the mounted filesystems, one slot per drive
//!   letter (C:, UA:, UB:), each with its own current directory
//!   (spin Mutex).
//! * [`CURRENT_DRIVE`] — the index of the current drive.
//! * [`CONSOLE`] — the dual console (spin Mutex).
//! * [`HANDLES`] — the open-file table (spin Mutex); each entry
//!   records which drive the handle belongs to.
//! * [`LOADER`] — the program loader state: page mapper, frame
//!   allocator, physical-memory offset (spin Mutex), set once at
//!   boot.
//!
//! Lock discipline: the console and the filesystem are never held
//! at the same time, and neither is ever held across a yield. The
//! filesystem lock is always taken before the handle-table lock.
//! The timer handler takes no locks at all.

use crate::console::{Console, DualConsole};
use crate::memory::BootFrameAllocator;
use crate::program;
use alloc::string::String;
use alloc::vec::Vec;
use fatfs::{Disk, Fat16, FileHandle, OpenMode};
use shell::{
    DirEntryInfo, ProgramError, System, TaskInfo as ShellTaskInfo, TaskState as ShellTaskState,
};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;

/// Drive letters, in slot order: C: is the system disk, UA: and UB:
/// are the first and second USB mass-storage devices found at boot.
pub const DRIVE_LETTERS: [&str; 3] = ["C", "UA", "UB"];

/// One mounted drive: its filesystem and its current directory.
pub struct DriveSlot {
    /// Drive letter ("C", "UA", "UB").
    pub letter: &'static str,
    /// The mounted filesystem (`None` until `kernel_main` mounts it).
    pub fs: Option<Fat16<'static, dyn Disk + Send>>,
    /// Current directory on this drive (absolute, `/`-separated,
    /// e.g. `/` or `/DOCS`). Each drive remembers its own cwd,
    /// like DOS.
    pub cwd: String,
}

/// The drive table. Set once per drive in `kernel_main` (see
/// [`mount_drive`]); slot 0 is always C:.
pub static DRIVES: Mutex<[DriveSlot; 3]> = Mutex::new([
    DriveSlot {
        letter: "C",
        fs: None,
        cwd: String::new(),
    },
    DriveSlot {
        letter: "UA",
        fs: None,
        cwd: String::new(),
    },
    DriveSlot {
        letter: "UB",
        fs: None,
        cwd: String::new(),
    },
]);

/// Index into [`DRIVES`] of the current drive (0 = C:).
pub static CURRENT_DRIVE: Mutex<usize> = Mutex::new(0);

/// Mount a filesystem on drive `index` (0 = C:, 1 = UA:, 2 = UB:)
/// and set that drive's current directory to the root. Called once
/// per drive at boot, before the scheduler starts.
pub fn mount_drive(index: usize, fs: Fat16<'static, dyn Disk + Send>) {
    let mut drives = DRIVES.lock();
    drives[index].fs = Some(fs);
    drives[index].cwd = String::from("/");
}

/// Index of a drive letter ("C", "UA", "UB"; case-insensitive), or
/// `None` for an unknown letter.
fn drive_index(letter: &str) -> Option<usize> {
    DRIVE_LETTERS
        .iter()
        .position(|&l| l.eq_ignore_ascii_case(letter))
}

/// Index of the current drive.
fn current_drive_index() -> usize {
    *CURRENT_DRIVE.lock()
}

/// The dual console (framebuffer + serial in, keyboard + serial out).
/// Set once in `kernel_main`.
pub static CONSOLE: Mutex<Option<DualConsole>> = Mutex::new(None);

/// Maximum number of simultaneously open files (kernel-wide, v1:
/// handles are global, not per-task).
pub const MAX_HANDLES: usize = 16;

/// The open-file table: kernel file handles for user programs, each
/// tagged with the drive index it belongs to (a handle opened on
/// UA: must be read and closed against UA:'s filesystem).
pub static HANDLES: Mutex<[Option<(usize, FileHandle)>; MAX_HANDLES]> = Mutex::new([
    None, None, None, None, None, None, None, None, None, None, None, None, None, None,
    None, None,
]);

/// Program loader state (page mapper + frame allocator). Set once in
/// `kernel_main`; guarded because program loading can happen from
/// the shell task and from program tasks (API spawn).
pub struct LoaderState {
    pub mapper: &'static mut OffsetPageTable<'static>,
    pub frame_allocator: &'static mut BootFrameAllocator,
    pub phys_mem_offset: u64,
}

pub static LOADER: Mutex<Option<LoaderState>> = Mutex::new(None);

/// Serializes program loading + spawning (slot allocation, mapping,
/// task creation) so two concurrent spawns cannot grab the same slot.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// The kernel API entry address (passed to programs in RBX).
pub fn api_entry_addr() -> u64 {
    api_entry as *const () as u64
}

// ---- console helpers (short critical sections, never across a yield) ----

pub(crate) fn console_write_str(s: &str) {
    if let Some(c) = CONSOLE.lock().as_mut() {
        for b in s.bytes() {
            c.write_char(b);
        }
    }
}

fn console_write_char(ch: u8) {
    if let Some(c) = CONSOLE.lock().as_mut() {
        c.write_char(ch);
    }
}

fn console_try_read() -> Option<u8> {
    CONSOLE.lock().as_mut().and_then(|c| c.try_read_char())
}

fn console_unread(b: u8) {
    if let Some(c) = CONSOLE.lock().as_mut() {
        c.unread(b);
    }
}

fn console_clear() {
    if let Some(c) = CONSOLE.lock().as_mut() {
        c.clear();
    }
}

// ---- filesystem helpers ----

/// Run `f` with drive `drive`'s filesystem locked.
fn fs_lock_for<F, R>(drive: usize, f: F) -> R
where
    F: FnOnce(&mut Fat16<'static, dyn Disk + Send>) -> R,
{
    let mut guard = DRIVES.lock();
    let slot = &mut guard[drive];
    let fs = slot.fs.as_mut().expect("drive filesystem not mounted");
    f(fs)
}

/// Resolve `path` into `(drive index, absolute path on that drive)`.
/// The drive comes from an explicit `C:`/`UA:`/`UB:` prefix, or
/// defaults to the current drive; the path part is resolved against
/// that drive's current directory. Returns `None` when the named
/// drive is not mounted (the caller reports "Invalid drive").
fn resolve(path: &str) -> Option<(usize, String)> {
    let (prefix, rest) = shell::split_drive(path);
    let drive = match prefix {
        Some(name) => drive_index(&name)?,
        None => current_drive_index(),
    };
    let cwd = {
        let drives = DRIVES.lock();
        let slot = drives.get(drive)?;
        if slot.fs.is_none() {
            return None;
        }
        slot.cwd.clone()
    };
    Some((drive, shell::resolve_path(&cwd, rest)))
}

/// Read a line from the console into `buf` (without the trailing
/// CR), with line editing (backspace, Ctrl-C clears the line) and
/// echo. Yields the CPU while waiting for input. Returns the number
/// of bytes placed in `buf`.
fn read_line_into(buf: &mut [u8]) -> usize {
    let mut line: [u8; 128] = [0; 128];
    let mut len = 0usize;
    loop {
        match console_try_read() {
            Some(b'\r') => {
                console_write_str("\r\n");
                let n = len.min(buf.len());
                buf[..n].copy_from_slice(&line[..n]);
                return n;
            }
            Some(0x08) | Some(0x7F) => {
                if len > 0 {
                    len -= 1;
                    console_write_str("\x08 \x08");
                }
            }
            Some(0x03) => {
                // Ctrl-C: clear the line and return it empty.
                while len > 0 {
                    len -= 1;
                    console_write_str("\x08 \x08");
                }
                console_write_str("^C\r\n");
                return 0;
            }
            Some(b) if (0x20..0x7F).contains(&b) => {
                if len < 127 {
                    line[len] = b;
                    len += 1;
                    console_write_char(b);
                }
            }
            Some(_) => {}
            None => sched::yield_now(),
        }
    }
}

// ---- program loading + spawning ----

/// Find a program file by name: `<name>` then `<name>.BIN`, first in
/// the current directory of drive C:, then in C:'s root. Programs
/// live on the system disk only. Returns the absolute path, or None.
fn find_program(name: &str) -> Option<String> {
    let up = name.to_ascii_uppercase();
    let cwd = {
        let drives = DRIVES.lock();
        drives[0].cwd.clone()
    };
    for cand in [&up, &alloc::format!("{}.BIN", up)] {
        let p = shell::resolve_path(&cwd, cand);
        if fs_lock_for(0, |fs| fs.exists(&p).unwrap_or(false)) {
            return Some(p);
        }
        let p2 = alloc::format!("/{}", cand);
        if fs_lock_for(0, |fs| fs.exists(&p2).unwrap_or(false)) {
            return Some(p2);
        }
    }
    None
}

/// Reap dead program slots (frames back to the allocator) and
/// dead tasks (stacks back to the heap). Caller must hold
/// SPAWN_LOCK. Slot frames are released before task stacks: the
/// slot reap keys off `sched::is_dead`, which stays true after a
/// task is reaped, so either order works — frames first keeps the
/// "code unmapped before stack freed" story simple.
fn reap_dead_locked() {
    {
        let mut loader = LOADER.lock();
        let loader = loader.as_mut().expect("loader not initialized");
        program::reap_dead_slots(loader.mapper, loader.frame_allocator);
    }
    sched::reap_dead_tasks();
}

/// Reap dead programs and tasks. Safe points: after a foreground
/// program exits, after a kill, and from TASK/MEM. Serialized by
/// SPAWN_LOCK so it cannot race a concurrent spawn.
pub fn reap_dead_programs() {
    let _guard = SPAWN_LOCK.lock();
    reap_dead_locked();
}

/// Load a program and spawn it as a task. Returns the task id.
/// Serialized by SPAWN_LOCK so two concurrent spawns cannot
/// collide on a slot.
fn load_and_spawn(name: &str, args: &str) -> Result<u32, ProgramError> {
    let _guard = SPAWN_LOCK.lock();
    // Return dead programs' frames and dead tasks' stacks before
    // allocating anything new, so this load reuses them.
    reap_dead_locked();
    let path = find_program(name).ok_or(ProgramError::NotFound)?;
    let image = fs_lock_for(0, |fs| fs.read_file(&path)).map_err(|_| ProgramError::NotFound)?;
    if image.is_empty() {
        return Err(ProgramError::LoadFailed);
    }
    let slot = program::alloc_slot(name)?;
    let loaded = {
        let mut loader = LOADER.lock();
        let loader = loader.as_mut().expect("loader not initialized");
        program::load_into_slot(
            loader.mapper,
            loader.frame_allocator,
            loader.phys_mem_offset,
            slot,
            &image,
            args,
        )?
    };
    let entry = program::slot_entry(slot);
    let id = match sched::spawn(
        sched::TaskStart::Program {
            trampoline: program::enter_program,
            entry,
            api_entry: api_entry_addr(),
        },
        name,
    ) {
        Ok(id) => id,
        Err(_) => {
            // Loaded but never ran: give the frames straight back.
            let mut loader = LOADER.lock();
            let loader = loader.as_mut().expect("loader not initialized");
            program::release_loaded_program(loader.mapper, loader.frame_allocator, slot, &loaded);
            return Err(ProgramError::NoTaskSlot);
        }
    };
    program::reserve_slot(slot, name, id, loaded);
    Ok(id)
}

// ---- the shell's System implementation ----

/// The kernel's implementation of the shell's `System` trait.
/// Unit struct: all state lives in the globals above.
pub struct KernelSystem;

impl System for KernelSystem {
    fn print_str(&mut self, s: &str) {
        console_write_str(s);
    }

    fn print_char(&mut self, ch: u8) {
        console_write_char(ch);
    }

    fn read_line(&mut self, buf: &mut [u8]) -> usize {
        read_line_into(buf)
    }

    fn clear_screen(&mut self) {
        console_clear();
    }

    fn dir(&mut self, path: Option<&str>) -> Result<Vec<DirEntryInfo>, ()> {
        let (drive, p) = match path {
            Some(p) => resolve(p).ok_or(())?,
            None => {
                let d = current_drive_index();
                let cwd = {
                    let drives = DRIVES.lock();
                    drives[d].cwd.clone()
                };
                (d, cwd)
            }
        };
        let entries = fs_lock_for(drive, |fs| fs.list_dir(&p)).map_err(|_| ())?;
        let mut out: Vec<DirEntryInfo> = entries
            .into_iter()
            .map(|e| DirEntryInfo {
                name: e.name,
                is_dir: e.is_dir,
                size: e.size,
            })
            .collect();
        // Directories first, then files, each by name.
        out.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => core::cmp::Ordering::Less,
            (false, true) => core::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        });
        Ok(out)
    }

    fn mkdir(&mut self, path: &str) -> Result<(), ()> {
        let (drive, p) = resolve(path).ok_or(())?;
        fs_lock_for(drive, |fs| fs.mkdir(&p)).map_err(|_| ())
    }

    fn rmdir(&mut self, path: &str) -> Result<(), ()> {
        let (drive, p) = resolve(path).ok_or(())?;
        fs_lock_for(drive, |fs| fs.rmdir(&p)).map_err(|_| ())
    }

    fn chdir(&mut self, path: &str) -> Result<(), ()> {
        let (drive, p) = resolve(path).ok_or(())?;
        let is_dir = fs_lock_for(drive, |fs| fs.is_dir(&p)).map_err(|_| ())?;
        if !is_dir {
            return Err(());
        }
        {
            let mut drives = DRIVES.lock();
            drives[drive].cwd = p;
        }
        // A drive-qualified chdir switches the current drive too.
        *CURRENT_DRIVE.lock() = drive;
        Ok(())
    }

    fn getcwd(&self) -> String {
        let d = current_drive_index();
        DRIVES.lock()[d].cwd.clone()
    }

    fn current_drive(&self) -> String {
        let d = current_drive_index();
        String::from(DRIVES.lock()[d].letter)
    }

    fn getcwd_for(&self, drive: &str) -> Option<String> {
        let idx = drive_index(drive)?;
        let drives = DRIVES.lock();
        if drives[idx].fs.is_none() {
            return None;
        }
        Some(drives[idx].cwd.clone())
    }

    fn delete(&mut self, path: &str) -> Result<(), ()> {
        let (drive, p) = resolve(path).ok_or(())?;
        fs_lock_for(drive, |fs| fs.delete(&p)).map_err(|_| ())
    }

    fn rename(&mut self, old: &str, new: &str) -> Result<(), ()> {
        let (drive_o, o) = resolve(old).ok_or(())?;
        let (drive_n, n) = resolve(new).ok_or(())?;
        // Rename is within one filesystem: cross-drive renames are
        // refused, like DOS.
        if drive_o != drive_n {
            return Err(());
        }
        fs_lock_for(drive_o, |fs| fs.rename(&o, &n)).map_err(|_| ())
    }

    fn copy(&mut self, src: &str, dst: &str) -> Result<(), ()> {
        let (drive_s, s) = resolve(src).ok_or(())?;
        let (drive_d, d) = resolve(dst).ok_or(())?;
        // Read from the source drive, then write to the destination
        // drive. The two filesystem locks are taken one at a time,
        // never nested, so cross-drive copies cannot deadlock.
        let data = fs_lock_for(drive_s, |fs| fs.read_file(&s)).map_err(|_| ())?;
        fs_lock_for(drive_d, |fs| fs.write_file(&d, &data)).map_err(|_| ())
    }

    fn read_file(&mut self, path: &str) -> Option<Vec<u8>> {
        let (drive, p) = resolve(path)?;
        fs_lock_for(drive, |fs| fs.read_file(&p)).ok()
    }

    fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), ()> {
        let (drive, p) = resolve(path).ok_or(())?;
        fs_lock_for(drive, |fs| fs.write_file(&p, data)).map_err(|_| ())
    }

    fn run_program(&mut self, name: &str, args: &str) -> Result<(), ProgramError> {
        let id = load_and_spawn(name, args)?;
        // Wait for the task to die. Ctrl-C kills it. Other keys are
        // pushed back unread so the program itself can read them.
        loop {
            if sched::is_dead(id) {
                // Program exited: return its frames and stack now,
                // not at the next spawn.
                reap_dead_programs();
                return Ok(());
            }
            if let Some(b) = console_try_read() {
                if b == 0x03 {
                    sched::kill(id);
                    reap_dead_programs();
                    console_write_str("^C\r\n");
                    return Ok(());
                }
                console_unread(b);
            }
            sched::yield_now();
        }
    }

    fn spawn_program(&mut self, name: &str, args: &str) -> Result<u32, ProgramError> {
        load_and_spawn(name, args)
    }

    fn tasks(&self) -> Vec<ShellTaskInfo> {
        // TASK is a safe reap point: a background program that
        // exited on its own gets its frames and stack back here.
        reap_dead_programs();
        sched::task_list()
            .into_iter()
            .map(|t| ShellTaskInfo {
                id: t.id,
                name: t.name,
                state: match t.state {
                    sched::TaskState::Ready => ShellTaskState::Ready,
                    sched::TaskState::Running => ShellTaskState::Running,
                    sched::TaskState::Blocked => ShellTaskState::Blocked,
                    sched::TaskState::Dead => ShellTaskState::Dead,
                },
                ticks: t.ticks,
            })
            .collect()
    }

    fn kill_task(&mut self, id: u32) -> bool {
        let killed = sched::kill(id);
        if killed {
            // sched::kill already freed the task's stack; release
            // its program slot frames too.
            reap_dead_programs();
        }
        killed
    }

    fn memory_info(&self) -> String {
        reap_dead_programs();
        let frames = {
            let loader = LOADER.lock();
            loader
                .as_ref()
                .map(|l| l.frame_allocator.stats())
        };
        let tasks = sched::stats();
        match frames {
            Some(f) => alloc::format!(
                "MEM frames free-list={} allocated={} freed={} reused={} outstanding={} tasks-reaped={} dead-unreaped={}",
                f.free_list_frames,
                f.allocated_frames,
                f.freed_frames,
                f.reused_frames,
                f.outstanding_frames(),
                tasks.total_reaped,
                tasks.dead_unreaped
            ),
            None => String::from("MEM frames n/a"),
        }
    }

    fn exit(&mut self) {
        // Shut QEMU down via the isa-debug-exit device (port 0xF4).
        // QEMU exits with status (value << 1) | 1; writing 0 is the
        // clean-shutdown signal.
        use x86_64::instructions::port::Port;
        unsafe {
            Port::<u32>::new(0xF4).write(0);
        }
        loop {
            x86_64::instructions::hlt();
        }
    }
}

// ---- the kernel API for user programs ----

/// Error sentinel for API calls (u64::MAX).
pub const API_ERROR: u64 = u64::MAX;

/// Read a NUL-terminated string from a program's address space
/// (max 255 chars). Programs run in the same address space as the
/// kernel (ring 0, trusted), so this reads the pointer directly.
fn read_cstr(ptr: u64) -> String {
    let mut bytes = Vec::new();
    for i in 0..255u64 {
        let b = unsafe { core::ptr::read((ptr + i) as *const u8) };
        if b == 0 {
            break;
        }
        bytes.push(b);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The kernel API entry for native programs. Called with
/// (func, arg1, arg2, arg3) in (RDI, RSI, RDX, RCX); returns the
/// result in RAX (API_ERROR on failure).
///
/// Function numbers (see the README and ccpm64-sys):
/// 0 exit, 1 print_char, 2 print_str, 3 read_char, 4 read_line,
/// 5 open, 6 read, 7 write, 8 close, 9 mkdir, 10 chdir, 11 getcwd,
/// 12 spawn, 13 sleep, 14 yield, 15 get_ticks, 16 delete, 17 rename.
///
/// Paths accept the same `C:`/`UA:`/`UB:` drive prefixes as the
/// shell; a path without a prefix uses the current drive.
pub extern "C" fn api_entry(func: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    match func {
        0 => {
            // Exit this task (never returns).
            sched::exit_current_task();
        }
        1 => {
            console_write_char(arg1 as u8);
            0
        }
        2 => {
            let s = read_cstr(arg1);
            console_write_str(&s);
            0
        }
        3 => {
            // Blocking read, yielding while waiting.
            loop {
                if let Some(b) = console_try_read() {
                    return b as u64;
                }
                sched::yield_now();
            }
        }
        4 => {
            let mut tmp = [0u8; 128];
            let n = read_line_into(&mut tmp);
            let max = (arg2 as usize).min(n);
            unsafe {
                core::ptr::copy_nonoverlapping(tmp.as_ptr(), arg1 as *mut u8, max);
            }
            max as u64
        }
        5 => {
            // Open: arg1 = path, arg2 = mode (0 read, 1 write, 2 read/write).
            let (drive, path) = match resolve(&read_cstr(arg1)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            let mode = match arg2 {
                0 => OpenMode::Read,
                1 => OpenMode::Write,
                2 => OpenMode::ReadWrite,
                _ => return API_ERROR,
            };
            let handle = match fs_lock_for(drive, |fs| fs.open(&path, mode)) {
                Ok(h) => h,
                Err(_) => return API_ERROR,
            };
            let mut table = HANDLES.lock();
            for (i, slot) in table.iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some((drive, handle));
                    return i as u64;
                }
            }
            // No free handle: close what we just opened.
            fs_lock_for(drive, |fs| {
                let _ = fs.close(handle);
            });
            API_ERROR
        }
        6 => {
            // Read: arg1 = handle, arg2 = buf, arg3 = len.
            let idx = arg1 as usize;
            let len = (arg3 as usize).min(65536);
            let buf = unsafe { core::slice::from_raw_parts_mut(arg2 as *mut u8, len) };
            // Which drive owns this handle? Read it first (brief
            // lock), then take that drive's filesystem lock; inside,
            // verify the slot still belongs to that drive (it may
            // have been closed and the slot reused in between).
            // FS lock first, then the handle-table lock (the lock
            // order used everywhere: FS before HANDLES).
            let drive = {
                let table = HANDLES.lock();
                match table.get(idx).and_then(|s| s.as_ref()) {
                    Some((d, _)) => *d,
                    None => return API_ERROR,
                }
            };
            let n = fs_lock_for(drive, |fs| {
                let mut table = HANDLES.lock();
                let slot = match table.get_mut(idx).and_then(|s| s.as_mut()) {
                    Some((d, h)) if *d == drive => h,
                    _ => return Err(fatfs::FsError::NotFound),
                };
                fs.read(slot, buf)
            });
            match n {
                Ok(n) => n as u64,
                Err(_) => API_ERROR,
            }
        }
        7 => {
            // Write: arg1 = handle, arg2 = buf, arg3 = len.
            let idx = arg1 as usize;
            let len = (arg3 as usize).min(65536);
            let buf = unsafe { core::slice::from_raw_parts(arg2 as *const u8, len) };
            let drive = {
                let table = HANDLES.lock();
                match table.get(idx).and_then(|s| s.as_ref()) {
                    Some((d, _)) => *d,
                    None => return API_ERROR,
                }
            };
            let n = fs_lock_for(drive, |fs| {
                let mut table = HANDLES.lock();
                let slot = match table.get_mut(idx).and_then(|s| s.as_mut()) {
                    Some((d, h)) if *d == drive => h,
                    _ => return Err(fatfs::FsError::NotFound),
                };
                fs.write(slot, buf)
            });
            match n {
                Ok(n) => n as u64,
                Err(_) => API_ERROR,
            }
        }
        8 => {
            // Close: arg1 = handle. Take the handle (and its drive)
            // out of the table first, then close it against that
            // drive's filesystem.
            let idx = arg1 as usize;
            let (drive, handle) = {
                let mut table = HANDLES.lock();
                match table.get_mut(idx) {
                    Some(slot) => match slot.take() {
                        Some((d, h)) => (d, h),
                        None => return API_ERROR,
                    },
                    None => return API_ERROR,
                }
            };
            match fs_lock_for(drive, |fs| fs.close(handle)) {
                Ok(()) => 0,
                Err(_) => API_ERROR,
            }
        }
        9 => {
            let (drive, path) = match resolve(&read_cstr(arg1)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            match fs_lock_for(drive, |fs| fs.mkdir(&path)) {
                Ok(()) => 0,
                Err(_) => API_ERROR,
            }
        }
        10 => {
            let (drive, path) = match resolve(&read_cstr(arg1)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            let is_dir = match fs_lock_for(drive, |fs| fs.is_dir(&path)) {
                Ok(v) => v,
                Err(_) => return API_ERROR,
            };
            if !is_dir {
                return API_ERROR;
            }
            {
                let mut drives = DRIVES.lock();
                drives[drive].cwd = path;
            }
            *CURRENT_DRIVE.lock() = drive;
            0
        }
        11 => {
            // getcwd: arg1 = buf, arg2 = len. Returns bytes written.
            let cwd = {
                let d = current_drive_index();
                DRIVES.lock()[d].cwd.clone()
            };
            let bytes = cwd.as_bytes();
            let n = bytes.len().min(arg2 as usize);
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), arg1 as *mut u8, n);
            }
            n as u64
        }
        12 => {
            // Spawn: arg1 = program path, arg2 = args.
            let prog = read_cstr(arg1);
            let args = read_cstr(arg2);
            match load_and_spawn(&prog, &args) {
                Ok(id) => id as u64,
                Err(_) => API_ERROR,
            }
        }
        13 => {
            sched::sleep(arg1);
            0
        }
        14 => {
            sched::yield_now();
            0
        }
        15 => sched::ticks(),
        16 => {
            let (drive, path) = match resolve(&read_cstr(arg1)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            match fs_lock_for(drive, |fs| fs.delete(&path)) {
                Ok(()) => 0,
                Err(_) => API_ERROR,
            }
        }
        17 => {
            let (drive_o, old) = match resolve(&read_cstr(arg1)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            let (drive_n, new) = match resolve(&read_cstr(arg2)) {
                Some(v) => v,
                None => return API_ERROR,
            };
            if drive_o != drive_n {
                return API_ERROR;
            }
            match fs_lock_for(drive_o, |fs| fs.rename(&old, &new)) {
                Ok(()) => 0,
                Err(_) => API_ERROR,
            }
        }
        _ => API_ERROR,
    }
}
