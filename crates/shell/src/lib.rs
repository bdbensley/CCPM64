#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Blocked,
    Dead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: u32,
    pub name: String,
    pub state: TaskState,
    pub ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramError {
    NotFound,
    LoadFailed,
    AlreadyRunning,
    NoTaskSlot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellAction {
    Continue,
    Exit,
}

/// OS services the shell needs. The kernel implements this trait.
pub trait System {
    fn print_str(&mut self, s: &str);
    fn print_char(&mut self, ch: u8);
    fn read_line(&mut self, buf: &mut [u8]) -> usize; // without trailing CR
    fn clear_screen(&mut self);
    fn dir(&mut self, path: Option<&str>) -> Result<Vec<DirEntryInfo>, ()>;
    fn mkdir(&mut self, path: &str) -> Result<(), ()>;
    fn rmdir(&mut self, path: &str) -> Result<(), ()>;
    fn chdir(&mut self, path: &str) -> Result<(), ()>;
    fn getcwd(&self) -> String; // absolute, e.g. "/" or "/DOCS"
    /// The current drive letter ("C", "UA", "UB"). Used for the
    /// prompt and for bare `CD` output. Defaults to "C" so test
    /// doubles that predate multi-drive support keep working.
    fn current_drive(&self) -> String {
        String::from("C")
    }
    /// The current directory of `drive` (absolute, e.g. "/" or
    /// "/DOCS"), or `None` if that drive is not mounted. Defaults
    /// to the current directory when `drive` is the current drive.
    fn getcwd_for(&self, drive: &str) -> Option<String> {
        if drive.eq_ignore_ascii_case(&self.current_drive()) {
            Some(self.getcwd())
        } else {
            None
        }
    }
    fn delete(&mut self, path: &str) -> Result<(), ()>;
    fn rename(&mut self, old: &str, new: &str) -> Result<(), ()>;
    fn copy(&mut self, src: &str, dst: &str) -> Result<(), ()>;
    fn read_file(&mut self, path: &str) -> Option<Vec<u8>>;
    fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), ()>;
    fn run_program(&mut self, name: &str, args: &str) -> Result<(), ProgramError>; // foreground, blocks until exit
    fn spawn_program(&mut self, name: &str, args: &str) -> Result<u32, ProgramError>; // background, returns task id
    fn tasks(&self) -> Vec<TaskInfo>;
    fn kill_task(&mut self, id: u32) -> bool;
    /// One-line memory/reclamation report for the MEM command.
    /// Defaults to n/a so test doubles keep working; the kernel
    /// overrides it with frame-allocator and scheduler counters.
    fn memory_info(&self) -> String {
        String::from("MEM frames n/a")
    }
    fn exit(&mut self);
}

/// Split an optional DOS drive prefix off a user-supplied path.
///
/// Recognizes a leading run of ASCII letters followed by `:` —
/// "C:", "UA:", "UB:" (case-insensitive; the drive is uppercased in
/// the result). Returns `(Some(drive), rest)` when present,
/// `(None, input)` otherwise. The rest is NOT resolved; resolve it
/// with `resolve_path` against the cwd of the drive.
pub fn split_drive(input: &str) -> (Option<String>, &str) {
    let input = input.trim();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i > 0 && i < bytes.len() && bytes[i] == b':' {
        (Some(input[..i].to_ascii_uppercase()), &input[i + 1..])
    } else {
        (None, input)
    }
}

/// Resolve a user-supplied path against `cwd` into an absolute, uppercased,
/// `/`-separated path. Accepts `/` and `\` separators; handles `.` and `..`
/// components lexically (`..` at root stays at root); collapses duplicate
/// separators; empty input returns `cwd` itself. Pure function, unit-tested.
pub fn resolve_path(cwd: &str, input: &str) -> String {
    let input = input.trim();

    // Empty input returns the cwd itself (normalized).
    if input.is_empty() {
        return normalize_absolute(cwd);
    }

    // Strip an optional DOS drive prefix such as "C:".
    let mut rest = input;
    let bytes = input.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        rest = &input[2..];
    }

    let absolute = rest.starts_with('/') || rest.starts_with('\\');

    let mut components: Vec<String> = Vec::new();
    if !absolute {
        // Start from the cwd components.
        for part in normalize_absolute(cwd).split('/') {
            if !part.is_empty() {
                components.push(part.to_string());
            }
        }
    }

    for part in rest.split(|c| c == '/' || c == '\\') {
        if part.is_empty() || part == "." {
            continue;
        } else if part == ".." {
            components.pop();
        } else {
            components.push(part.to_ascii_uppercase());
        }
    }

    if components.is_empty() {
        String::from("/")
    } else {
        let mut out = String::new();
        for c in components {
            out.push('/');
            out.push_str(&c);
        }
        out
    }
}

/// Normalize an already-absolute path: uppercase, collapse separators,
/// resolve `.`/`..` lexically. Used to canonicalize `cwd` inputs.
fn normalize_absolute(path: &str) -> String {
    let mut components: Vec<String> = Vec::new();
    for part in path.split(|c| c == '/' || c == '\\') {
        if part.is_empty() || part == "." {
            continue;
        } else if part == ".." {
            components.pop();
        } else {
            components.push(part.to_ascii_uppercase());
        }
    }
    if components.is_empty() {
        String::from("/")
    } else {
        let mut out = String::new();
        for c in components {
            out.push('/');
            out.push_str(&c);
        }
        out
    }
}

fn task_state_str(state: TaskState) -> &'static str {
    match state {
        TaskState::Ready => "Ready",
        TaskState::Running => "Running",
        TaskState::Blocked => "Blocked",
        TaskState::Dead => "Dead",
    }
}

pub struct Shell<S: System> {
    pub sys: S,
}

impl<S: System> Shell<S> {
    pub fn new(sys: S) -> Self {
        Shell { sys }
    }

    /// Current prompt: `C:\>` at root, `C:\DOCS>` in a subdirectory
    /// (drive letter from `current_drive`).
    fn prompt(&self) -> String {
        let cwd = self.sys.getcwd();
        let dos = cwd.replace('/', "\\");
        format!("{}:{dos}>", self.sys.current_drive())
    }

    /// Resolve a user path into a drive-qualified absolute path
    /// ("C:/DOCS/FILE.TXT", "UA:/", ...). The drive comes from an
    /// explicit prefix ("UA:/X") or defaults to the current drive;
    /// the path part is resolved against that drive's cwd. Returns
    /// `None` when the named drive is not mounted.
    fn resolve_qualified(&self, arg: &str) -> Option<String> {
        let (drive, rest) = split_drive(arg);
        let drive = drive.unwrap_or_else(|| self.sys.current_drive());
        let cwd = self.sys.getcwd_for(&drive)?;
        let resolved = resolve_path(&cwd, rest);
        Some(format!("{drive}:{resolved}"))
    }

    /// Print a line followed by CRLF.
    fn println(&mut self, s: &str) {
        self.sys.print_str(s);
        self.sys.print_str("\r\n");
    }

    pub fn run(&mut self) -> ! {
        let mut buf = [0u8; 256];
        loop {
            let prompt = self.prompt();
            self.sys.print_str(&prompt);
            let n = self.sys.read_line(&mut buf);
            let line = String::from_utf8_lossy(&buf[..n]).into_owned();
            if self.execute(&line) == ShellAction::Exit {
                self.sys.exit();
                // A conforming System::exit never returns (the kernel halts
                // or powers off). If it does return, park forever rather
                // than falling off the end of a `-> !` function.
                loop {
                    core::hint::spin_loop();
                }
            }
        }
    }

    pub fn execute(&mut self, line: &str) -> ShellAction {
        let line = line.trim();
        if line.is_empty() {
            return ShellAction::Continue;
        }

        // A bare drive letter ("UA:", "C:") switches the current
        // drive, DOS-style.
        if !line.contains(char::is_whitespace) {
            let (drive, rest) = split_drive(line);
            if drive.is_some() && rest.is_empty() {
                self.cmd_cd(line);
                return ShellAction::Continue;
            }
        }

        // Split into the command word and the rest of the line.
        let (cmd_word, rest) = match line.find(|c: char| c.is_whitespace()) {
            Some(idx) => (&line[..idx], line[idx..].trim()),
            None => (line, ""),
        };
        let cmd = cmd_word.to_ascii_uppercase();

        match cmd.as_str() {
            "DIR" => self.cmd_dir(rest),
            "CD" | "CHDIR" => self.cmd_cd(rest),
            "MD" | "MKDIR" => self.cmd_md(rest),
            "RD" | "RMDIR" => self.cmd_rd(rest),
            "TYPE" => self.cmd_type(rest),
            "DEL" | "ERASE" => self.cmd_del(rest),
            "REN" | "RENAME" => self.cmd_ren(rest),
            "COPY" => self.cmd_copy(rest),
            "CLS" => {
                self.sys.clear_screen();
            }
            "TASK" => self.cmd_task(),
            "MEM" => self.cmd_mem(),
            "RUN" => self.cmd_run(rest),
            "KILL" => self.cmd_kill(rest),
            "HELP" => self.cmd_help(),
            "VER" => {
                self.println("CCPM64 0.1.0 -- Concurrent DOS, native 64-bit");
            }
            "BYE" | "EXIT" => return ShellAction::Exit,
            _ => {
                // Anything else: try to run it as a program, first as given,
                // then with `.BIN` appended.
                self.cmd_run_program(cmd_word, rest);
            }
        }
        ShellAction::Continue
    }

    fn cmd_dir(&mut self, arg: &str) {
        let path = if arg.is_empty() {
            None
        } else {
            match self.resolve_qualified(arg) {
                Some(p) => Some(p),
                None => {
                    self.println("Invalid drive");
                    return;
                }
            }
        };
        match self.sys.dir(path.as_deref()) {
            Ok(entries) => {
                if entries.is_empty() {
                    self.println("No files");
                } else {
                    for e in entries {
                        if e.is_dir {
                            self.println(&format!("{:<15}<DIR>", e.name));
                        } else {
                            self.println(&format!("{:<15}{}", e.name, e.size));
                        }
                    }
                }
            }
            Err(()) => self.println("File not found"),
        }
    }

    fn cmd_cd(&mut self, arg: &str) {
        if arg.is_empty() {
            // Bare CD prints the current directory, DOS-style.
            let cwd = self.sys.getcwd();
            self.println(&format!(
                "{}:{}",
                self.sys.current_drive(),
                cwd.replace('/', "\\")
            ));
            return;
        }
        let path = match self.resolve_qualified(arg) {
            Some(p) => p,
            None => {
                self.println("Invalid drive");
                return;
            }
        };
        match self.sys.chdir(&path) {
            Ok(()) => {}
            Err(()) => self.println("Invalid directory"),
        }
    }

    fn cmd_md(&mut self, arg: &str) {
        if arg.is_empty() {
            self.println("Cannot create directory");
            return;
        }
        let path = match self.resolve_qualified(arg) {
            Some(p) => p,
            None => {
                self.println("Invalid drive");
                return;
            }
        };
        if self.sys.mkdir(&path).is_err() {
            self.println("Cannot create directory");
        }
    }

    fn cmd_rd(&mut self, arg: &str) {
        if arg.is_empty() {
            self.println("Cannot remove directory");
            return;
        }
        let path = match self.resolve_qualified(arg) {
            Some(p) => p,
            None => {
                self.println("Invalid drive");
                return;
            }
        };
        if self.sys.rmdir(&path).is_err() {
            self.println("Cannot remove directory");
        }
    }

    fn cmd_type(&mut self, arg: &str) {
        if arg.is_empty() {
            self.println("File not found");
            return;
        }
        let path = match self.resolve_qualified(arg) {
            Some(p) => p,
            None => {
                self.println("Invalid drive");
                return;
            }
        };
        match self.sys.read_file(&path) {
            Some(data) => {
                for &b in &data {
                    self.sys.print_char(b);
                }
                self.sys.print_str("\r\n");
            }
            None => self.println("File not found"),
        }
    }

    fn cmd_del(&mut self, arg: &str) {
        if arg.is_empty() {
            self.println("File not found");
            return;
        }
        let path = match self.resolve_qualified(arg) {
            Some(p) => p,
            None => {
                self.println("Invalid drive");
                return;
            }
        };
        if self.sys.delete(&path).is_err() {
            self.println("File not found");
        }
    }

    fn cmd_ren(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let old = parts.next();
        let new = parts.next();
        match (old, new) {
            (Some(old), Some(new)) => {
                let old_path = match self.resolve_qualified(old) {
                    Some(p) => p,
                    None => {
                        self.println("Invalid drive");
                        return;
                    }
                };
                let new_path = match self.resolve_qualified(new) {
                    Some(p) => p,
                    None => {
                        self.println("Invalid drive");
                        return;
                    }
                };
                if self.sys.rename(&old_path, &new_path).is_err() {
                    self.println("Cannot rename file");
                }
            }
            _ => self.println("Cannot rename file"),
        }
    }

    fn cmd_copy(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let src = parts.next();
        let dst = parts.next();
        match (src, dst) {
            (Some(src), Some(dst)) => {
                let src_path = match self.resolve_qualified(src) {
                    Some(p) => p,
                    None => {
                        self.println("Invalid drive");
                        return;
                    }
                };
                let dst_path = match self.resolve_qualified(dst) {
                    Some(p) => p,
                    None => {
                        self.println("Invalid drive");
                        return;
                    }
                };
                if self.sys.copy(&src_path, &dst_path).is_err() {
                    self.println("File not found");
                }
            }
            _ => self.println("File not found"),
        }
    }

    fn cmd_task(&mut self) {
        self.println("ID  NAME  STATE  TICKS");
        for t in self.sys.tasks() {
            self.println(&format!(
                "{:<4}{:<8}{:<9}{}",
                t.id,
                t.name,
                task_state_str(t.state),
                t.ticks
            ));
        }
    }

    fn cmd_mem(&mut self) {
        let info = self.sys.memory_info();
        self.println(&info);
    }

    fn cmd_run(&mut self, arg: &str) {
        if arg.is_empty() {
            self.println("Bad command or file name");
            return;
        }
        let (prog, args) = match arg.find(|c: char| c.is_whitespace()) {
            Some(idx) => (&arg[..idx], arg[idx..].trim()),
            None => (arg, ""),
        };
        match self.sys.spawn_program(prog, args) {
            Ok(id) => self.println(&format!("Started {prog} as task {id}")),
            Err(ProgramError::NotFound) => self.println("Bad command or file name"),
            Err(ProgramError::AlreadyRunning) => self.println("Program already running"),
            Err(ProgramError::NoTaskSlot) => self.println("No free task slot"),
            Err(ProgramError::LoadFailed) => self.println("Program failed to load"),
        }
    }

    fn cmd_kill(&mut self, arg: &str) {
        let id: u32 = match arg.trim().parse() {
            Ok(id) => id,
            Err(_) => {
                self.println("No such task");
                return;
            }
        };
        if self.sys.kill_task(id) {
            self.println(&format!("Task {id} stopped"));
        } else {
            self.println("No such task");
        }
    }

    fn cmd_help(&mut self) {
        self.println("DIR [path]     - List directory contents");
        self.println("CD [path]      - Change or show the current directory");
        self.println("MD path        - Create a directory");
        self.println("RD path        - Remove a directory");
        self.println("TYPE path      - Display a text file");
        self.println("DEL path       - Delete a file");
        self.println("REN old new    - Rename a file");
        self.println("COPY src dst   - Copy a file");
        self.println("CLS            - Clear the screen");
        self.println("TASK           - List running tasks");
        self.println("MEM            - Show memory and reclamation counters");
        self.println("RUN prog args  - Run a program in the background");
        self.println("KILL id        - Stop a background task");
        self.println("HELP           - Show this help");
        self.println("VER            - Show the CCPM64 version");
        self.println("C: UA: UB:     - Switch current drive (UA:/UB: are USB sticks)");
        self.println("BYE            - Exit the shell");
        self.println("EXIT           - Exit the shell");
    }

    /// Bare-word invocation: run a program in the foreground, first as
    /// given, then with `.BIN` appended.
    fn cmd_run_program(&mut self, name: &str, args: &str) {
        match self.sys.run_program(name, args) {
            Ok(()) => {}
            Err(ProgramError::NotFound) => {
                // Second chance with a `.BIN` suffix (unless already there).
                let with_bin = if name.to_ascii_uppercase().ends_with(".BIN") {
                    None
                } else {
                    Some(format!("{name}.BIN"))
                };
                match with_bin {
                    Some(candidate) => match self.sys.run_program(&candidate, args) {
                        Ok(()) => {}
                        Err(ProgramError::NotFound) => {
                            self.println("Bad command or file name")
                        }
                        Err(ProgramError::AlreadyRunning) => {
                            self.println("Program already running")
                        }
                        Err(ProgramError::NoTaskSlot) => {
                            self.println("No free task slot")
                        }
                        Err(ProgramError::LoadFailed) => {
                            self.println("Program failed to load")
                        }
                    },
                    None => self.println("Bad command or file name"),
                }
            }
            Err(ProgramError::AlreadyRunning) => self.println("Program already running"),
            Err(ProgramError::NoTaskSlot) => self.println("No free task slot"),
            Err(ProgramError::LoadFailed) => self.println("Program failed to load"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use std::sync::{Arc, Mutex};

    // ------------------------------------------------------------------
    // FakeSystem: in-memory file tree, cwd, task list, recorded runs.
    // ------------------------------------------------------------------

    #[derive(Debug, Clone)]
    enum Node {
        Dir(BTreeMap<String, Node>),
        File(Vec<u8>),
    }

    impl Node {
        fn as_dir_mut(&mut self) -> Option<&mut BTreeMap<String, Node>> {
            match self {
                Node::Dir(m) => Some(m),
                Node::File(_) => None,
            }
        }
        fn as_dir(&self) -> Option<&BTreeMap<String, Node>> {
            match self {
                Node::Dir(m) => Some(m),
                Node::File(_) => None,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RunRecord {
        name: String,
        args: String,
        background: bool,
    }

    #[derive(Debug, Clone)]
    struct FakeState {
        root: Node, // drive C:
        ua_root: Node, // drive UA: (USB stick)
        cwd: String, // current directory of drive C:
        ua_cwd: String, // current directory of drive UA:
        drive: String, // current drive ("C" or "UA")
        output: String,
        cleared: bool,
        exited: bool,
        lines: Vec<String>, // queued input lines for read_line
        line_idx: usize,
        tasks: Vec<TaskInfo>,
        next_task_id: u32,
        runs: Vec<RunRecord>,
        known_programs: Vec<String>, // uppercased names, e.g. "HELLO.BIN"
    }

    #[derive(Clone)]
    struct FakeSystem {
        state: Arc<Mutex<FakeState>>,
    }

    fn split_path(path: &str) -> Vec<&str> {
        path.split('/').filter(|p| !p.is_empty()).collect()
    }

    impl FakeSystem {
        fn new() -> Self {
            let mut root = BTreeMap::new();
            let mut docs = BTreeMap::new();
            docs.insert(
                "NOTES.TXT".to_string(),
                Node::File(b"hello docs\r\n".to_vec()),
            );
            root.insert("DOCS".to_string(), Node::Dir(docs));
            root.insert(
                "README.TXT".to_string(),
                Node::File(b"hello world".to_vec()),
            );
            root.insert("AUTOEXEC.BAT".to_string(), Node::File(b"@echo off\r\n".to_vec()));
            let mut ua_root = BTreeMap::new();
            ua_root.insert(
                "STICK.TXT".to_string(),
                Node::File(b"usb stick\r\n".to_vec()),
            );
            FakeSystem {
                state: Arc::new(Mutex::new(FakeState {
                    root: Node::Dir(root),
                    ua_root: Node::Dir(ua_root),
                    cwd: String::from("/"),
                    ua_cwd: String::from("/"),
                    drive: String::from("C"),
                    output: String::new(),
                    cleared: false,
                    exited: false,
                    lines: Vec::new(),
                    line_idx: 0,
                    tasks: vec![TaskInfo {
                        id: 1,
                        name: String::from("SHELL"),
                        state: TaskState::Running,
                        ticks: 42,
                    }],
                    next_task_id: 2,
                    runs: Vec::new(),
                    known_programs: vec![
                        String::from("HELLO.BIN"),
                        String::from("EDIT.BIN"),
                    ],
                })),
            }
        }

        fn output(&self) -> String {
            self.state.lock().unwrap().output.clone()
        }

        /// Current directory of the current drive.
        fn getcwd(&self) -> String {
            let st = self.state.lock().unwrap();
            match st.drive.as_str() {
                "UA" => st.ua_cwd.clone(),
                _ => st.cwd.clone(),
            }
        }

        fn current_drive(&self) -> String {
            self.state.lock().unwrap().drive.clone()
        }

        fn queue_lines(&self, lines: &[&str]) {
            let mut st = self.state.lock().unwrap();
            st.lines = lines.iter().map(|s| s.to_string()).collect();
            st.line_idx = 0;
        }

        fn exited(&self) -> bool {
            self.state.lock().unwrap().exited
        }

        fn was_cleared(&self) -> bool {
            self.state.lock().unwrap().cleared
        }

        fn runs(&self) -> Vec<RunRecord> {
            self.state.lock().unwrap().runs.clone()
        }

        fn lookup<'a>(node: &'a Node, parts: &[&str]) -> Option<&'a Node> {
            let mut cur = node;
            for p in parts {
                cur = cur.as_dir()?.get(*p)?;
            }
            Some(cur)
        }

        fn lookup_mut<'a>(node: &'a mut Node, parts: &[&str]) -> Option<&'a mut Node> {
            let mut cur = node;
            for p in parts {
                cur = cur.as_dir_mut()?.get_mut(*p)?;
            }
            Some(cur)
        }

        /// Parent dir node + leaf name for an absolute path.
        fn parent_mut<'a>(
            node: &'a mut Node,
            parts: &[&'a str],
        ) -> Option<(&'a mut BTreeMap<String, Node>, &'a str)> {
            if parts.is_empty() {
                return None;
            }
            let (parent_parts, leaf) = parts.split_at(parts.len() - 1);
            let parent = Self::lookup_mut(node, parent_parts)?;
            Some((parent.as_dir_mut()?, leaf[0]))
        }

        /// Root node of a drive ("C" or "UA"), or None for an
        /// unknown drive.
        fn root_for<'a>(st: &'a FakeState, drive: &str) -> Option<&'a Node> {
            match drive {
                "C" => Some(&st.root),
                "UA" => Some(&st.ua_root),
                _ => None,
            }
        }

        fn root_for_mut<'a>(st: &'a mut FakeState, drive: &str) -> Option<&'a mut Node> {
            match drive {
                "C" => Some(&mut st.root),
                "UA" => Some(&mut st.ua_root),
                _ => None,
            }
        }

        /// Current directory of a drive, or None for an unknown drive.
        fn cwd_for(st: &FakeState, drive: &str) -> Option<String> {
            match drive {
                "C" => Some(st.cwd.clone()),
                "UA" => Some(st.ua_cwd.clone()),
                _ => None,
            }
        }

        /// Set the current directory of a drive (already-resolved
        /// absolute path). Returns false for an unknown drive.
        fn set_cwd(st: &mut FakeState, drive: &str, path: &str) -> bool {
            match drive {
                "C" => {
                    st.cwd = path.to_string();
                    true
                }
                "UA" => {
                    st.ua_cwd = path.to_string();
                    true
                }
                _ => false,
            }
        }

        /// Split a drive-qualified path into (drive, path-part).
        /// Unqualified paths default to the current drive.
        fn drive_parts<'a>(st: &FakeState, path: &'a str) -> (String, &'a str) {
            let (drive, rest) = split_drive(path);
            (drive.unwrap_or_else(|| st.drive.clone()), rest)
        }
    }

    impl System for FakeSystem {
        fn print_str(&mut self, s: &str) {
            self.state.lock().unwrap().output.push_str(s);
        }

        fn print_char(&mut self, ch: u8) {
            self.state.lock().unwrap().output.push(ch as char);
        }

        fn read_line(&mut self, buf: &mut [u8]) -> usize {
            let mut st = self.state.lock().unwrap();
            if st.line_idx >= st.lines.len() {
                return 0;
            }
            let line = st.lines[st.line_idx].clone();
            st.line_idx += 1;
            let bytes = line.as_bytes();
            let n = bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            n
        }

        fn clear_screen(&mut self) {
            let mut st = self.state.lock().unwrap();
            st.cleared = true;
            st.output.clear();
        }

        fn dir(&mut self, path: Option<&str>) -> Result<Vec<DirEntryInfo>, ()> {
            let st = self.state.lock().unwrap();
            let (drive, target) = match path {
                Some(p) => {
                    let (d, rest) = Self::drive_parts(&st, p);
                    (d, rest.to_string())
                }
                None => {
                    let d = st.drive.clone();
                    let cwd = Self::cwd_for(&st, &d).ok_or(())?;
                    (d, cwd)
                }
            };
            let root = Self::root_for(&st, &drive).ok_or(())?;
            let node = Self::lookup(root, &split_path(&target)).ok_or(())?;
            let map = node.as_dir().ok_or(())?;
            let mut out = Vec::new();
            for (name, child) in map {
                match child {
                    Node::Dir(_) => out.push(DirEntryInfo {
                        name: name.clone(),
                        is_dir: true,
                        size: 0,
                    }),
                    Node::File(data) => out.push(DirEntryInfo {
                        name: name.clone(),
                        is_dir: false,
                        size: data.len() as u64,
                    }),
                }
            }
            Ok(out)
        }

        fn mkdir(&mut self, path: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let parts = split_path(rest);
            let root = Self::root_for_mut(&mut st, &drive).ok_or(())?;
            let (parent, leaf) = Self::parent_mut(root, &parts).ok_or(())?;
            if parent.contains_key(leaf) {
                return Err(());
            }
            parent.insert(leaf.to_string(), Node::Dir(BTreeMap::new()));
            Ok(())
        }

        fn rmdir(&mut self, path: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let parts = split_path(rest);
            let root = Self::root_for_mut(&mut st, &drive).ok_or(())?;
            let (parent, leaf) = Self::parent_mut(root, &parts).ok_or(())?;
            match parent.get(leaf) {
                Some(Node::Dir(m)) if m.is_empty() => {
                    parent.remove(leaf);
                    Ok(())
                }
                _ => Err(()),
            }
        }

        fn chdir(&mut self, path: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let target = if rest.is_empty() {
                String::from("/")
            } else {
                normalize_absolute(rest)
            };
            // Look up first (borrow ends before mutating cwd/drive).
            let is_dir = {
                let root = Self::root_for(&st, &drive).ok_or(())?;
                let node = Self::lookup(root, &split_path(&target)).ok_or(())?;
                node.as_dir().is_some()
            };
            if !is_dir {
                return Err(());
            }
            Self::set_cwd(&mut st, &drive, &target);
            st.drive = drive;
            Ok(())
        }

        fn getcwd(&self) -> String {
            let st = self.state.lock().unwrap();
            Self::cwd_for(&st, &st.drive.clone()).unwrap_or_else(|| String::from("/"))
        }

        fn current_drive(&self) -> String {
            self.state.lock().unwrap().drive.clone()
        }

        fn getcwd_for(&self, drive: &str) -> Option<String> {
            let st = self.state.lock().unwrap();
            Self::cwd_for(&st, drive)
        }

        fn delete(&mut self, path: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let parts = split_path(rest);
            let root = Self::root_for_mut(&mut st, &drive).ok_or(())?;
            let (parent, leaf) = Self::parent_mut(root, &parts).ok_or(())?;
            match parent.get(leaf) {
                Some(Node::File(_)) => {
                    parent.remove(leaf);
                    Ok(())
                }
                _ => Err(()),
            }
        }

        fn rename(&mut self, old: &str, new: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (old_drive, old_rest) = Self::drive_parts(&st, old);
            let (new_drive, new_rest) = Self::drive_parts(&st, new);
            if old_drive != new_drive {
                // Cross-drive rename is not supported (like DOS).
                return Err(());
            }
            let old_parts = split_path(old_rest);
            let new_parts = split_path(new_rest);
            // Remove the node first, releasing the parent borrow before
            // looking up the destination parent.
            let node = {
                let root = Self::root_for_mut(&mut st, &old_drive).ok_or(())?;
                let (parent, leaf) = Self::parent_mut(root, &old_parts).ok_or(())?;
                parent.remove(leaf).ok_or(())?
            };
            let (new_parent, new_leaf) = {
                let root = Self::root_for_mut(&mut st, &new_drive).ok_or(())?;
                Self::parent_mut(root, &new_parts).ok_or(())?
            };
            if new_parent.contains_key(new_leaf) {
                // Roll back: put the node back where it was.
                let root = Self::root_for_mut(&mut st, &old_drive).ok_or(())?;
                let (parent2, _) = Self::parent_mut(root, &old_parts).ok_or(())?;
                parent2.insert(old_parts[old_parts.len() - 1].to_string(), node);
                return Err(());
            }
            new_parent.insert(new_leaf.to_string(), node);
            Ok(())
        }

        fn copy(&mut self, src: &str, dst: &str) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (src_drive, src_rest) = Self::drive_parts(&st, src);
            let (dst_drive, dst_rest) = Self::drive_parts(&st, dst);
            let data = {
                let root = Self::root_for(&st, &src_drive).ok_or(())?;
                match Self::lookup(root, &split_path(src_rest)) {
                    Some(Node::File(d)) => d.clone(),
                    _ => return Err(()),
                }
            };
            let dst_parts = split_path(dst_rest);
            let root = Self::root_for_mut(&mut st, &dst_drive).ok_or(())?;
            let (parent, leaf) = Self::parent_mut(root, &dst_parts).ok_or(())?;
            parent.insert(leaf.to_string(), Node::File(data));
            Ok(())
        }

        fn read_file(&mut self, path: &str) -> Option<Vec<u8>> {
            let st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let root = Self::root_for(&st, &drive)?;
            match Self::lookup(root, &split_path(rest)) {
                Some(Node::File(d)) => Some(d.clone()),
                _ => None,
            }
        }

        fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), ()> {
            let mut st = self.state.lock().unwrap();
            let (drive, rest) = Self::drive_parts(&st, path);
            let parts = split_path(rest);
            let root = Self::root_for_mut(&mut st, &drive).ok_or(())?;
            let (parent, leaf) = Self::parent_mut(root, &parts).ok_or(())?;
            parent.insert(leaf.to_string(), Node::File(data.to_vec()));
            Ok(())
        }

        fn run_program(&mut self, name: &str, args: &str) -> Result<(), ProgramError> {
            let mut st = self.state.lock().unwrap();
            let upper = name.to_ascii_uppercase();
            if !st.known_programs.iter().any(|p| *p == upper) {
                return Err(ProgramError::NotFound);
            }
            st.runs.push(RunRecord {
                name: name.to_string(),
                args: args.to_string(),
                background: false,
            });
            Ok(())
        }

        fn spawn_program(&mut self, name: &str, args: &str) -> Result<u32, ProgramError> {
            let mut st = self.state.lock().unwrap();
            let upper = name.to_ascii_uppercase();
            if !st.known_programs.iter().any(|p| *p == upper) {
                return Err(ProgramError::NotFound);
            }
            if st
                .tasks
                .iter()
                .any(|t| t.name.to_ascii_uppercase() == upper && t.state != TaskState::Dead)
            {
                return Err(ProgramError::AlreadyRunning);
            }
            let id = st.next_task_id;
            st.next_task_id += 1;
            st.tasks.push(TaskInfo {
                id,
                name: upper,
                state: TaskState::Ready,
                ticks: 0,
            });
            st.runs.push(RunRecord {
                name: name.to_string(),
                args: args.to_string(),
                background: true,
            });
            Ok(id)
        }

        fn tasks(&self) -> Vec<TaskInfo> {
            self.state.lock().unwrap().tasks.clone()
        }

        fn kill_task(&mut self, id: u32) -> bool {
            let mut st = self.state.lock().unwrap();
            if let Some(pos) = st.tasks.iter().position(|t| t.id == id) {
                st.tasks.remove(pos);
                true
            } else {
                false
            }
        }

        fn exit(&mut self) {
            self.state.lock().unwrap().exited = true;
        }
    }

    fn shell() -> (Shell<FakeSystem>, FakeSystem) {
        let fake = FakeSystem::new();
        let sh = Shell::new(fake.clone());
        (sh, fake)
    }

    // ---------------- resolve_path ----------------

    #[test]
    fn resolve_relative() {
        assert_eq!(resolve_path("/", "docs"), "/DOCS");
        assert_eq!(resolve_path("/DOCS", "notes.txt"), "/DOCS/NOTES.TXT");
    }

    #[test]
    fn resolve_dotdot() {
        assert_eq!(resolve_path("/DOCS/SUB", ".."), "/DOCS");
        assert_eq!(resolve_path("/DOCS/SUB", "../.."), "/");
        assert_eq!(resolve_path("/DOCS", "../README.TXT"), "/README.TXT");
        // `..` at root stays at root.
        assert_eq!(resolve_path("/", ".."), "/");
        assert_eq!(resolve_path("/", "../.."), "/");
    }

    #[test]
    fn resolve_absolute() {
        assert_eq!(resolve_path("/DOCS", "/README.TXT"), "/README.TXT");
        assert_eq!(resolve_path("/DOCS", "/"), "/");
        assert_eq!(resolve_path("/", "/docs/sub"), "/DOCS/SUB");
    }

    #[test]
    fn resolve_backslashes() {
        assert_eq!(resolve_path("/", "docs\\notes.txt"), "/DOCS/NOTES.TXT");
        assert_eq!(resolve_path("/DOCS", "\\README.TXT"), "/README.TXT");
        assert_eq!(resolve_path("/", "C:\\DOCS\\NOTES.TXT"), "/DOCS/NOTES.TXT");
        assert_eq!(resolve_path("/DOCS", "C:NOTES.TXT"), "/DOCS/NOTES.TXT");
    }

    #[test]
    fn resolve_dot_and_duplicates() {
        assert_eq!(resolve_path("/DOCS", "./NOTES.TXT"), "/DOCS/NOTES.TXT");
        assert_eq!(resolve_path("/", "docs//notes.txt"), "/DOCS/NOTES.TXT");
        assert_eq!(resolve_path("/DOCS", ".\\."), "/DOCS");
    }

    // ---------------- drive letters (UA:/UB:) ----------------

    #[test]
    fn split_drive_prefixes() {
        assert_eq!(split_drive("C:/FOO"), (Some("C".to_string()), "/FOO"));
        assert_eq!(split_drive("UA:/FOO"), (Some("UA".to_string()), "/FOO"));
        assert_eq!(split_drive("ub:bar.txt"), (Some("UB".to_string()), "bar.txt"));
        assert_eq!(split_drive("C:"), (Some("C".to_string()), ""));
        assert_eq!(split_drive("UA:"), (Some("UA".to_string()), ""));
        assert_eq!(split_drive("/FOO"), (None, "/FOO"));
        assert_eq!(split_drive("README.TXT"), (None, "README.TXT"));
        assert_eq!(split_drive("DOCS"), (None, "DOCS"));
        assert_eq!(split_drive("C"), (None, "C"));
        assert_eq!(split_drive(""), (None, ""));
    }

    #[test]
    fn dir_ua_lists_usb_stick() {
        let (mut sh, fake) = shell();
        sh.execute("DIR UA:");
        let out = fake.output();
        assert!(out.contains("STICK.TXT"), "UA: listing missing: {out}");
        assert!(!out.contains("README.TXT"), "C: file leaked into UA:: {out}");
    }

    #[test]
    fn type_ua_path() {
        let (mut sh, fake) = shell();
        sh.execute("TYPE UA:/STICK.TXT");
        let out = fake.output();
        assert!(out.contains("usb stick"), "UA: file content missing: {out}");
    }

    #[test]
    fn type_ua_drive_relative() {
        let (mut sh, fake) = shell();
        sh.execute("TYPE UA:STICK.TXT");
        let out = fake.output();
        assert!(out.contains("usb stick"), "drive-relative UA: path failed: {out}");
    }

    #[test]
    fn copy_c_to_ua_then_dir() {
        let (mut sh, fake) = shell();
        sh.execute("COPY README.TXT UA:/HELLO.TXT");
        sh.execute("DIR UA:");
        let out = fake.output();
        assert!(out.contains("HELLO.TXT"), "copied file missing on UA:: {out}");
        assert!(out.contains("STICK.TXT"), "UA: listing missing: {out}");
    }

    #[test]
    fn cd_ua_switches_drive_and_back() {
        let (mut sh, fake) = shell();
        sh.execute("CD UA:");
        assert_eq!(fake.current_drive(), "UA");
        sh.execute("CD");
        let out = fake.output();
        assert!(out.contains("UA:\\"), "bare CD did not show UA: drive: {out}");
        sh.execute("C:");
        assert_eq!(fake.current_drive(), "C");
        assert_eq!(fake.getcwd(), "/");
    }

    #[test]
    fn bare_drive_command_switches_drive() {
        let (mut sh, fake) = shell();
        sh.execute("UA:");
        assert_eq!(fake.current_drive(), "UA");
    }

    #[test]
    fn dir_unknown_drive_is_invalid() {
        let (mut sh, fake) = shell();
        sh.execute("DIR UB:");
        let out = fake.output();
        assert!(out.contains("Invalid drive"), "expected Invalid drive: {out}");
    }

    #[test]
    fn md_on_ua_then_dir() {
        let (mut sh, fake) = shell();
        sh.execute("MD UA:/NEWDIR");
        sh.execute("DIR UA:");
        let out = fake.output();
        assert!(out.contains("NEWDIR"), "new dir missing on UA:: {out}");
        assert!(out.contains("<DIR>"), "dir not marked <DIR>: {out}");
    }

    #[test]
    fn prompt_shows_current_drive() {
        // run() never returns, so drive it on a thread like
        // run_loop_prompts_reads_and_exits does.
        let fake = FakeSystem::new();
        fake.queue_lines(&["CD UA:", "BYE"]);
        let fake2 = fake.clone();
        let handle = std::thread::spawn(move || {
            let mut sh = Shell::new(fake2);
            sh.run();
        });
        let mut waited = 0;
        while !fake.exited() && waited < 5_000 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 10;
        }
        assert!(fake.exited(), "run() did not exit on BYE");
        let out = fake.output();
        assert!(out.contains("UA:\\>"), "prompt did not switch to UA:: {out}");
        drop(handle);
    }

    #[test]
    fn resolve_empty_input() {
        assert_eq!(resolve_path("/DOCS", ""), "/DOCS");
        assert_eq!(resolve_path("/", ""), "/");
        assert_eq!(resolve_path("/DOCS", "   "), "/DOCS");
    }

    #[test]
    fn resolve_root_and_case() {
        assert_eq!(resolve_path("/docs", ""), "/DOCS");
        assert_eq!(resolve_path("/DOCS", "readme.txt"), "/DOCS/README.TXT");
    }

    // ---------------- DIR ----------------

    #[test]
    fn dir_lists_files_and_dirs() {
        let (mut sh, fake) = shell();
        sh.execute("DIR");
        let out = fake.output();
        assert!(out.contains("DOCS"), "dir entry missing: {out}");
        assert!(out.contains("<DIR>"), "dir marker missing: {out}");
        assert!(out.contains("README.TXT"), "file missing: {out}");
        assert!(out.contains("11"), "file size missing: {out}"); // "hello world" is 11 bytes
        assert!(out.contains("AUTOEXEC.BAT"), "file missing: {out}");
    }

    #[test]
    fn dir_with_path_argument() {
        let (mut sh, fake) = shell();
        sh.execute("DIR DOCS");
        let out = fake.output();
        assert!(out.contains("NOTES.TXT"), "subdir listing missing: {out}");
        assert!(!out.contains("README.TXT"), "root file leaked into subdir: {out}");
    }

    #[test]
    fn dir_missing_path() {
        let (mut sh, fake) = shell();
        sh.execute("DIR NOPE");
        assert!(fake.output().contains("File not found"));
    }

    #[test]
    fn dir_empty_directory() {
        let (mut sh, fake) = shell();
        sh.execute("MD EMPTY");
        sh.execute("DIR EMPTY");
        assert!(fake.output().contains("No files"));
    }

    #[test]
    fn dir_case_insensitive_command() {
        let (mut sh, fake) = shell();
        sh.execute("dir docs");
        assert!(fake.output().contains("NOTES.TXT"));
    }

    // ---------------- CD ----------------

    #[test]
    fn cd_changes_cwd() {
        let (mut sh, fake) = shell();
        sh.execute("CD DOCS");
        assert_eq!(fake.getcwd(), "/DOCS");
        assert!(fake.output().is_empty(), "CD should print nothing on success");
    }

    #[test]
    fn cd_dotdot_and_root() {
        let (mut sh, fake) = shell();
        sh.execute("CD DOCS");
        sh.execute("CD ..");
        assert_eq!(fake.getcwd(), "/");
        sh.execute("CD DOCS");
        sh.execute("CD \\");
        assert_eq!(fake.getcwd(), "/");
    }

    #[test]
    fn cd_bare_prints_cwd() {
        let (mut sh, fake) = shell();
        sh.execute("CD DOCS");
        sh.execute("CD");
        let out = fake.output();
        assert!(out.contains("C:\\DOCS"), "bare CD should print cwd: {out}");
    }

    #[test]
    fn cd_invalid() {
        let (mut sh, fake) = shell();
        sh.execute("CD NOPE");
        assert!(fake.output().contains("Invalid directory"));
        assert_eq!(fake.getcwd(), "/");
    }

    // ---------------- MD / RD ----------------

    #[test]
    fn md_creates_and_rd_removes() {
        let (mut sh, fake) = shell();
        sh.execute("MD NEWDIR");
        sh.execute("DIR");
        assert!(fake.output().contains("NEWDIR"));
        sh.execute("RD NEWDIR");
        let entries = sh.sys.dir(None).unwrap();
        assert!(!entries.iter().any(|e| e.name == "NEWDIR"));
    }

    #[test]
    fn md_existing_fails() {
        let (mut sh, fake) = shell();
        sh.execute("MD DOCS");
        assert!(fake.output().contains("Cannot create directory"));
    }

    #[test]
    fn rd_nonexistent_fails() {
        let (mut sh, fake) = shell();
        sh.execute("RD NOPE");
        assert!(fake.output().contains("Cannot remove directory"));
    }

    #[test]
    fn rd_nonempty_fails() {
        let (mut sh, fake) = shell();
        sh.execute("RD DOCS");
        assert!(fake.output().contains("Cannot remove directory"));
    }

    // ---------------- TYPE / DEL / REN / COPY ----------------

    #[test]
    fn type_prints_content() {
        let (mut sh, fake) = shell();
        sh.execute("TYPE README.TXT");
        let out = fake.output();
        assert!(out.contains("hello world"), "TYPE output missing content: {out}");
    }

    #[test]
    fn type_missing_file() {
        let (mut sh, fake) = shell();
        sh.execute("TYPE NOPE.TXT");
        assert!(fake.output().contains("File not found"));
    }

    #[test]
    fn del_removes_file() {
        let (mut sh, fake) = shell();
        sh.execute("DEL README.TXT");
        sh.execute("DIR");
        assert!(!fake.output().contains("README.TXT"));
    }

    #[test]
    fn del_missing_file() {
        let (mut sh, fake) = shell();
        sh.execute("DEL NOPE.TXT");
        assert!(fake.output().contains("File not found"));
    }

    #[test]
    fn ren_renames_file() {
        let (mut sh, fake) = shell();
        sh.execute("REN README.TXT HELLO.TXT");
        sh.execute("DIR");
        let out = fake.output();
        assert!(out.contains("HELLO.TXT"), "renamed file missing: {out}");
        assert!(!out.contains("README.TXT"), "old name still present: {out}");
    }

    #[test]
    fn ren_missing_file() {
        let (mut sh, fake) = shell();
        sh.execute("REN NOPE.TXT HELLO.TXT");
        assert!(fake.output().contains("Cannot rename file"));
    }

    #[test]
    fn copy_copies_file() {
        let (mut sh, fake) = shell();
        sh.execute("COPY README.TXT COPY.TXT");
        sh.execute("TYPE COPY.TXT");
        assert!(fake.output().contains("hello world"));
    }

    #[test]
    fn copy_missing_source() {
        let (mut sh, fake) = shell();
        sh.execute("COPY NOPE.TXT COPY.TXT");
        assert!(fake.output().contains("File not found"));
    }

    // ---------------- TASK / RUN / KILL ----------------

    #[test]
    fn task_lists_tasks() {
        let (mut sh, fake) = shell();
        sh.execute("TASK");
        let out = fake.output();
        assert!(out.contains("ID  NAME  STATE  TICKS"), "header missing: {out}");
        assert!(out.contains("SHELL"), "task name missing: {out}");
        assert!(out.contains("Running"), "task state missing: {out}");
        assert!(out.contains("42"), "task ticks missing: {out}");
    }

    #[test]
    fn mem_prints_memory_info() {
        let (mut sh, fake) = shell();
        sh.execute("MEM");
        let out = fake.output();
        assert!(out.contains("MEM frames"), "MEM output wrong: {out}");
    }

    #[test]
    fn run_spawns_and_prints_task_id() {
        let (mut sh, fake) = shell();
        sh.execute("RUN HELLO.BIN arg1");
        let out = fake.output();
        assert!(
            out.contains("Started HELLO.BIN as task 2"),
            "RUN output wrong: {out}"
        );
        assert_eq!(fake.runs().len(), 1);
        assert!(fake.runs()[0].background);
    }

    #[test]
    fn run_unknown_program() {
        let (mut sh, fake) = shell();
        sh.execute("RUN NOPE.BIN");
        assert!(fake.output().contains("Bad command or file name"));
    }

    #[test]
    fn run_already_running() {
        let (mut sh, fake) = shell();
        sh.execute("RUN HELLO.BIN");
        sh.execute("RUN HELLO.BIN");
        assert!(fake.output().contains("Program already running"));
    }

    #[test]
    fn kill_stops_task() {
        let (mut sh, fake) = shell();
        sh.execute("RUN HELLO.BIN");
        sh.execute("KILL 2");
        let out = fake.output();
        assert!(out.contains("Task 2 stopped"), "KILL output wrong: {out}");
        // The task is gone from the live task list (the transcript still
        // contains the earlier "Started HELLO.BIN" line, so check state).
        assert!(!sh
            .sys
            .tasks()
            .iter()
            .any(|t| t.name == "HELLO.BIN"));
    }

    #[test]
    fn kill_bad_id() {
        let (mut sh, fake) = shell();
        sh.execute("KILL 99");
        assert!(fake.output().contains("No such task"));
        sh.execute("KILL abc");
        assert!(fake.output().contains("No such task"));
    }

    // ---------------- HELP / VER / BYE / unknown ----------------

    #[test]
    fn help_mentions_commands() {
        let (mut sh, fake) = shell();
        sh.execute("HELP");
        let out = fake.output();
        for cmd in [
            "DIR", "CD", "MD", "RD", "TYPE", "DEL", "REN", "COPY", "CLS", "TASK", "MEM", "RUN",
            "KILL", "HELP", "VER", "BYE", "EXIT",
        ] {
            assert!(out.contains(cmd), "HELP missing {cmd}: {out}");
        }
    }

    #[test]
    fn ver_prints_exact_version() {
        let (mut sh, fake) = shell();
        sh.execute("VER");
        assert!(fake
            .output()
            .contains("CCPM64 0.1.0 -- Concurrent DOS, native 64-bit"));
    }

    #[test]
    fn bye_and_exit_return_exit() {
        let (mut sh, _) = shell();
        assert_eq!(sh.execute("BYE"), ShellAction::Exit);
        assert_eq!(sh.execute("EXIT"), ShellAction::Exit);
        assert_eq!(sh.execute("bye"), ShellAction::Exit);
        assert_eq!(sh.execute(""), ShellAction::Continue);
        assert_eq!(sh.execute("   "), ShellAction::Continue);
    }

    #[test]
    fn cls_clears_screen() {
        let (mut sh, fake) = shell();
        sh.execute("DIR");
        assert!(!fake.output().is_empty());
        sh.execute("CLS");
        assert!(fake.was_cleared());
        assert!(fake.output().is_empty());
    }

    #[test]
    fn unknown_command_prints_bad_command() {
        let (mut sh, fake) = shell();
        sh.execute("FROBNICATE");
        assert!(fake.output().contains("Bad command or file name"));
    }

    #[test]
    fn program_bin_fallback() {
        let (mut sh, fake) = shell();
        // HELLO is not known as-is, but HELLO.BIN is: the shell retries
        // with `.BIN` appended.
        sh.execute("HELLO");
        let runs = fake.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].name, "HELLO.BIN");
        assert!(!runs[0].background);
        assert!(fake.output().is_empty());
    }

    #[test]
    fn program_with_args() {
        let (mut sh, fake) = shell();
        sh.execute("HELLO.BIN foo bar");
        let runs = fake.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].name, "HELLO.BIN");
        assert_eq!(runs[0].args, "foo bar");
    }

    #[test]
    fn prompt_format() {
        let (sh, _) = shell();
        assert_eq!(sh.prompt(), "C:\\>");
        let (mut sh2, fake2) = shell();
        sh2.execute("CD DOCS");
        assert_eq!(sh2.prompt(), "C:\\DOCS>");
        let _ = fake2;
    }

    #[test]
    fn run_loop_prompts_reads_and_exits() {
        // run() never returns, so drive it on a thread: feed lines, wait
        // for the FakeSystem exit flag, then check the transcript.
        let fake = FakeSystem::new();
        fake.queue_lines(&["VER", "DIR", "BYE"]);
        let fake2 = fake.clone();
        let handle = std::thread::spawn(move || {
            let mut sh = Shell::new(fake2);
            sh.run();
        });
        // Wait (bounded) for BYE to trigger exit.
        let mut waited = 0;
        while !fake.exited() && waited < 5_000 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 10;
        }
        assert!(fake.exited(), "run() did not exit on BYE");
        let out = fake.output();
        assert!(out.contains("C:\\>"), "prompt missing: {out}");
        assert!(out.contains("CCPM64 0.1.0"), "VER output missing: {out}");
        assert!(out.contains("README.TXT"), "DIR output missing: {out}");
        // Detach the spinning thread; the test process exits normally.
        drop(handle);
    }
}
