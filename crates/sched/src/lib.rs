//! Preemptive round-robin scheduler for CCPM64.
//!
//! Design (single CPU, ring 0):
//!
//! * One timer interrupt (PIT IRQ0, vector 0x20, 100 Hz) drives
//!   preemption. The timer handler is a naked assembly function: it
//!   pushes all general-purpose registers, sends the PIC EOI, calls
//!   [`timer_tick`] and [`schedule_from_irq`], then pops the registers
//!   and returns with `iretq`. If the scheduler switches tasks, the
//!   switch happens *inside* the handler (via [`switch_context`]),
//!   and the new task resumes inside its own handler invocation —
//!   popping its own saved registers and returning through its own
//!   interrupt frame. See the module docs on `switch_context`.
//! * Tasks are [`Task`]s with their own 64 KiB stacks (heap
//!   allocations). A task is either a kernel function
//!   ([`TaskStart::Fn`]) or a user program
//!   ([`TaskStart::Program`]) — the program's trampoline (a function
//!   pointer supplied by the kernel) jumps to the flat binary.
//! * Context is just the stack pointer: [`switch_context`] saves the
//!   callee-saved registers on the stack, stores RSP into the old
//!   task's context, loads the new task's RSP, pops its callee-saved
//!   registers, and returns into it. A fresh task's stack is
//!   fabricated to look like it was just switched out of: six zeroed
//!   callee-saved registers and a return address pointing at
//!   [`task_trampoline`].
//! * All scheduler state lives in one [`spin::Mutex`]. Every access
//!   from task context runs with interrupts disabled (see
//!   [`without_interrupts`]), and the timer handler runs with IF
//!   already clear — so the handler can never interrupt a lock
//!   holder, and the lock can never deadlock. The context switch
//!   itself happens *after* dropping the lock: the scheduler takes
//!   raw pointers to the two tasks' saved RSP slots while holding
//!   the lock, drops it, then switches. With interrupts disabled and
//!   a single CPU, nothing else can touch those slots meanwhile.
//! * Sleeping tasks are `Blocked` with a `wake_tick`; the scheduler
//!   wakes them when the tick count reaches it. An idle task (which
//!   just halts) always exists so the scheduler always has somewhere
//!   to switch to.
//! * CPU fault handlers (divide error, invalid opcode, general
//!   protection, page fault) print a one-line message straight to
//!   the COM1 UART (raw port I/O, no locks) and halt. They exist so
//!   a fault is diagnosable instead of a silent triple fault.

#![no_std]
#![feature(abi_x86_interrupt)]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
use x86_64::instructions::{hlt, interrupts, port::Port};
use x86_64::structures::idt::{
    InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
};
use x86_64::VirtAddr;

/// Timer IRQ number (PIT channel 0).
pub const TIMER_IRQ: u8 = 0;
/// Timer interrupt vector (PIC remapped to 0x20).
pub const TIMER_VECTOR: u8 = 0x20;
/// Scheduler tick rate (Hz). The kernel programs the PIT to this.
pub const TICK_HZ: u32 = 100;
/// Maximum number of tasks (including the idle task and the shell).
pub const MAX_TASKS: usize = 8;
/// Per-task stack size (64 KiB).
pub const TASK_STACK_SIZE: usize = 64 * 1024;

/// Task states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Blocked,
    Dead,
}

/// How a task starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStart {
    /// A kernel function. Runs once; when it returns, the task exits.
    Fn(fn()),
    /// A user program. `trampoline` is the kernel function that
    /// jumps to the flat binary (it never returns); `entry` is the
    /// program's entry address, `api_entry` the kernel API entry
    /// (passed in RBX). The program runs on the task's own stack:
    /// the trampoline asks the scheduler for the current task's
    /// stack top (see [`current_stack_top`]). The trampoline is a
    /// naked `extern "C"` function (naked requires a non-Rust ABI),
    /// so its pointer type is `unsafe extern "C" fn`.
    Program {
        trampoline: unsafe extern "C" fn(u64, u64, u64) -> !,
        entry: u64,
        api_entry: u64,
    },
}

/// A snapshot of a task for the TASK command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: u32,
    pub name: String,
    pub state: TaskState,
    pub ticks: u64,
}

/// One task.
pub struct Task {
    pub id: u32,
    pub name: String,
    pub state: TaskState,
    /// Timer ticks this task has run.
    pub ticks: u64,
    /// Tick at which a Blocked task becomes Ready.
    pub wake_tick: u64,
    /// Owned 64 KiB stack (empty only while the task is being built).
    pub stack: Vec<u8>,
    /// Saved stack pointer (points at the callee-saved registers
    /// saved by `switch_context`).
    pub ctx_rsp: u64,
    pub start: TaskStart,
}

pub struct Scheduler {
    tasks: [Option<Task>; MAX_TASKS],
    /// Index of the currently running task.
    current: usize,
    /// Index of the idle task (always Ready).
    idle_idx: usize,
    next_id: u32,
    /// Global tick count (since the timer started).
    ticks: u64,
    /// Tasks ever spawned (for the MEM command).
    total_spawned: u64,
    /// Dead tasks ever reaped — stack and name dropped, slot freed.
    total_reaped: u64,
}

/// Scheduler counters, surfaced by the shell's MEM command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerStats {
    /// Tasks not Dead (Ready/Running/Blocked).
    pub live_tasks: usize,
    /// Dead tasks whose stacks have not been reaped yet. Normally
    /// 0 outside the brief window between a task exiting and the
    /// next reap (spawn, kill, idle loop, TASK/MEM).
    pub dead_unreaped: usize,
    pub total_spawned: u64,
    pub total_reaped: u64,
}

impl Scheduler {
    const fn new() -> Self {
        Self {
            tasks: [None, None, None, None, None, None, None, None],
            current: 0,
            idle_idx: 0,
            next_id: 1,
            ticks: 0,
            total_spawned: 0,
            total_reaped: 0,
        }
    }

    /// Find a free slot (empty only). Dead slots are returned to
    /// empty by [`Scheduler::extract_dead_tasks`] first, so a new
    /// task never overwrites a dead task's stack under the lock.
    fn free_slot(&mut self) -> Option<usize> {
        self.tasks.iter().position(|t| t.is_none())
    }

    /// Take every Dead task out of the table, except the currently
    /// running task (its stack is in use until the switch away
    /// completes) and the idle task (which must always exist).
    /// Returns the extracted tasks and how many there were; the
    /// caller drops them *after* releasing the scheduler lock,
    /// which frees their 64 KiB stacks and name strings back to
    /// the heap.
    fn extract_dead_tasks(&mut self) -> ([Option<Task>; MAX_TASKS], usize) {
        let mut dead: [Option<Task>; MAX_TASKS] = [None, None, None, None, None, None, None, None];
        let mut count = 0;
        for i in 0..MAX_TASKS {
            if i == self.current || i == self.idle_idx {
                continue;
            }
            if matches!(&self.tasks[i], Some(t) if t.state == TaskState::Dead) {
                dead[count] = self.tasks[i].take();
                count += 1;
            }
        }
        self.total_reaped += count as u64;
        (dead, count)
    }
}

static SCHED: Mutex<Scheduler> = Mutex::new(Scheduler::new());

/// The IDT. Built once by [`init_idt`] (a plain `static mut` would
/// need `InterruptDescriptorTable::new()` to be const, which it is
/// not in x86_64 0.15).
static mut IDT: Option<InterruptDescriptorTable> = None;

/// Global tick count.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Errors from [`spawn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    NoSlot,
}

/// Run `f` with interrupts disabled, restoring the previous IF
/// afterwards. All scheduler operations from task context go through
/// this (or run inside the timer handler, where IF is already 0).
pub fn without_interrupts<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let were_enabled = interrupts::are_enabled();
    interrupts::disable();
    let r = f();
    if were_enabled {
        interrupts::enable();
    }
    r
}

/// Reap dead tasks: remove them from the table and drop them,
/// freeing their stacks and name strings back to the heap.
/// Returns how many were reaped.
///
/// Task context only — never call from the timer handler: dropping
/// a task takes the heap allocator lock, and the handler must stay
/// allocation-free. Safe points are `spawn`, `kill`, the idle
/// loop, and the shell's TASK/MEM commands (via the kernel). The
/// currently running task and the idle task are never reaped, so a
/// task that exits itself is reaped by the next safe point after
/// the switch away from it.
pub fn reap_dead_tasks() -> usize {
    let (dead, count) = without_interrupts(|| {
        let mut s = SCHED.lock();
        s.extract_dead_tasks()
    });
    // Drop outside the scheduler lock (and with interrupts
    // restored): freeing 64 KiB stacks takes the heap lock, which
    // must not be held across the scheduler lock.
    drop(dead);
    count
}

/// Current scheduler counters.
pub fn stats() -> SchedulerStats {
    without_interrupts(|| {
        let s = SCHED.lock();
        let mut live = 0;
        let mut dead = 0;
        for t in s.tasks.iter().flatten() {
            if t.state == TaskState::Dead {
                dead += 1;
            } else {
                live += 1;
            }
        }
        SchedulerStats {
            live_tasks: live,
            dead_unreaped: dead,
            total_spawned: s.total_spawned,
            total_reaped: s.total_reaped,
        }
    })
}

/// Create a task. Allocates its 64 KiB stack and fabricates its
/// initial context (return address = [`task_trampoline`]).
/// Returns the task id, or [`SpawnError::NoSlot`].
pub fn spawn(start: TaskStart, name: &str) -> Result<u32, SpawnError> {
    // Free dead tasks' stacks before allocating a new one, so a
    // spawn after several exits reuses heap memory instead of
    // growing into fresh heap.
    reap_dead_tasks();
    // Allocate the stack first (outside the scheduler lock).
    let mut stack = alloc::vec![0u8; TASK_STACK_SIZE];
    let stack_top = stack.as_ptr() as u64 + TASK_STACK_SIZE as u64;
    // Fabricate the initial context: six zeroed callee-saved
    // registers, then the return address. switch_context pops the
    // registers and `ret`s into task_trampoline.
    let ctx_rsp = stack_top - 7 * 8;
    unsafe {
        let base = ctx_rsp as *mut u64;
        for i in 0..6 {
            base.add(i).write(0);
        }
        base.add(6).write(task_trampoline as *const () as u64);
    }
    without_interrupts(|| {
        let mut s = SCHED.lock();
        let slot = s.free_slot().ok_or(SpawnError::NoSlot)?;
        let id = s.next_id;
        s.next_id += 1;
        s.total_spawned += 1;
        s.tasks[slot] = Some(Task {
            id,
            name: name.to_string(),
            state: TaskState::Ready,
            ticks: 0,
            wake_tick: 0,
            stack: core::mem::take(&mut stack),
            ctx_rsp,
            start,
        });
        Ok(id)
    })
}

/// Mark task `id` as Dead and reap it (freeing its stack).
/// Returns false if there is no such task, it is already dead, it
/// is the currently running task (a task cannot kill itself this
/// way — use [`exit_current_task`]), or it is the idle task
/// (which must always exist for the scheduler to fall back to).
pub fn kill(id: u32) -> bool {
    let marked = without_interrupts(|| {
        let mut s = SCHED.lock();
        let cur = s.current;
        let idle = s.idle_idx;
        for (i, t) in s.tasks.iter_mut().enumerate() {
            if let Some(t) = t {
                if t.id == id {
                    if i == cur || i == idle || t.state == TaskState::Dead {
                        return false;
                    }
                    t.state = TaskState::Dead;
                    return true;
                }
            }
        }
        false
    });
    if marked {
        // The killed task is not running (single CPU, and it is
        // not the current task), so its stack can be freed now.
        reap_dead_tasks();
    }
    marked
}

/// Snapshot of all live tasks (for the TASK command).
pub fn task_list() -> Vec<TaskInfo> {
    without_interrupts(|| {
        let s = SCHED.lock();
        s.tasks
            .iter()
            .flatten()
            .filter(|t| t.state != TaskState::Dead)
            .map(|t| TaskInfo {
                id: t.id,
                name: t.name.clone(),
                state: t.state,
                ticks: t.ticks,
            })
            .collect()
    })
}

/// True if task `id` is dead or does not exist.
pub fn is_dead(id: u32) -> bool {
    without_interrupts(|| {
        let s = SCHED.lock();
        !s.tasks
            .iter()
            .flatten()
            .any(|t| t.id == id && t.state != TaskState::Dead)
    })
}

/// Id of the currently running task (0 if the scheduler has not
/// started yet).
pub fn current_id() -> u32 {
    without_interrupts(|| {
        let s = SCHED.lock();
        s.tasks[s.current].as_ref().map(|t| t.id).unwrap_or(0)
    })
}

/// Top of the currently running task's stack (one past its last
/// byte). Program tasks run on their task stack; the trampoline
/// uses this as the program's initial RSP.
pub fn current_stack_top() -> u64 {
    without_interrupts(|| {
        let s = SCHED.lock();
        let t = s.tasks[s.current]
            .as_ref()
            .expect("current task missing");
        t.stack.as_ptr() as u64 + t.stack.len() as u64
    })
}

/// Current tick count.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Block the current task for `ticks` timer ticks, then make it
/// Ready again. A sleep of 0 just yields.
pub fn sleep(ticks: u64) {
    if ticks == 0 {
        yield_now();
        return;
    }
    without_interrupts(|| {
        let mut s = SCHED.lock();
        let now = s.ticks;
        let cur = s.current;
        if let Some(t) = &mut s.tasks[cur] {
            t.state = TaskState::Blocked;
            t.wake_tick = now + ticks;
        }
        drop(s);
        schedule();
    });
}

/// Voluntarily give up the CPU (round-robin to the next Ready task).
pub fn yield_now() {
    without_interrupts(|| schedule());
}

/// Exit the current task. Marks it Dead and switches away; never
/// returns. The stack cannot be freed here (this code is running
/// on it); it is reaped by the next task-context safe point —
/// `spawn`, `kill`, the idle loop, or the shell's TASK/MEM — once
/// another task is running. See [`reap_dead_tasks`].
pub fn exit_current_task() -> ! {
    interrupts::disable();
    {
        let mut s = SCHED.lock();
        let cur = s.current;
        if let Some(t) = &mut s.tasks[cur] {
            t.state = TaskState::Dead;
        }
    }
    schedule();
    // Unreachable in practice (the idle task always exists), but if
    // schedule() ever returns, wait for the next timer tick to carry
    // us away.
    interrupts::enable();
    loop {
        hlt();
    }
}

/// The idle task: halt until the next interrupt. It is always Ready,
/// so the scheduler always has somewhere to switch to. (Declared to
/// return `()` — the loop never exits — so it fits `TaskStart::Fn`.)
fn idle_task() {
    loop {
        // Reap any task that exited itself (its stack could not be
        // freed on its own exit path). The idle task is a safe
        // reaper: it is never the dead task, and reaping here means
        // stacks come back within a tick of an exit even if nobody
        // spawns or kills anything afterwards.
        reap_dead_tasks();
        // `hlt` with interrupts enabled: the PIT wakes us every tick.
        // (enable_and_hlt would also work; plain hlt is enough here
        // because IF is set when a task runs.)
        hlt();
    }
}

/// Create the idle task and the shell task, then switch from the boot
/// stack to the shell task. Never returns.
pub fn start(shell_entry: fn()) -> ! {
    let idle = spawn(TaskStart::Fn(idle_task), "IDLE").expect("spawn IDLE failed");
    let shell = spawn(TaskStart::Fn(shell_entry), "SHELL").expect("spawn SHELL failed");
    let _ = idle;
    interrupts::disable();
    let shell_rsp = {
        let mut s = SCHED.lock();
        // Find the shell task's slot and make it current.
        let idx = s
            .tasks
            .iter()
            .position(|t| matches!(t, Some(t) if t.id == shell))
            .expect("SHELL task missing");
        s.idle_idx = s
            .tasks
            .iter()
            .position(|t| matches!(t, Some(t) if t.id == idle))
            .expect("IDLE task missing");
        s.current = idx;
        if let Some(t) = &mut s.tasks[idx] {
            t.state = TaskState::Running;
        }
        s.tasks[idx].as_ref().unwrap().ctx_rsp
    };
    static mut BOOT_RSP: u64 = 0;
    unsafe {
        switch_context(core::ptr::addr_of_mut!(BOOT_RSP), shell_rsp);
    }
    // Never reached: we never switch back to the boot stack.
    loop {
        hlt();
    }
}

/// Timer tick: advance the global tick count and charge the tick to
/// the currently running task. Called from the timer handler (IF=0).
fn timer_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    let mut s = SCHED.lock();
    s.ticks += 1;
    let cur = s.current;
    if let Some(t) = &mut s.tasks[cur] {
        t.ticks += 1;
    }
}

/// Pick the next task and switch to it. Caller must have interrupts
/// disabled (true in the timer handler and in `without_interrupts`).
/// Takes the two tasks' saved-RSP pointers while holding the lock,
/// drops the lock, then switches — nothing else can touch those
/// slots meanwhile (single CPU, IF=0).
fn schedule() {
    let (old_rsp, new_rsp, switch) = {
        let mut s = SCHED.lock();
        // Wake sleeping tasks whose time has come.
        let now = s.ticks;
        for t in s.tasks.iter_mut().flatten() {
            if t.state == TaskState::Blocked && t.wake_tick <= now {
                t.state = TaskState::Ready;
            }
        }
        let cur = s.current;
        // Round-robin: the next Ready task after the current one.
        let mut next: Option<usize> = None;
        for i in 1..=MAX_TASKS {
            let idx = (cur + i) % MAX_TASKS;
            if let Some(t) = &s.tasks[idx] {
                if t.state == TaskState::Ready {
                    next = Some(idx);
                    break;
                }
            }
        }
        // Fall back to the idle task (always Ready).
        let next = next.unwrap_or(s.idle_idx);
        if next == cur {
            return;
        }
        if let Some(t) = &mut s.tasks[cur] {
            if t.state == TaskState::Running {
                t.state = TaskState::Ready;
            }
        }
        if let Some(t) = &mut s.tasks[next] {
            t.state = TaskState::Running;
        }
        s.current = next;
        let old_rsp = &mut s.tasks[cur].as_mut().unwrap().ctx_rsp as *mut u64;
        let new_rsp = s.tasks[next].as_ref().unwrap().ctx_rsp;
        (old_rsp, new_rsp, true)
    };
    if switch {
        unsafe {
            switch_context(old_rsp, new_rsp);
        }
    }
}

/// Called from the timer handler (naked asm) after the tick. Kept as
/// a separate symbol so the handler can `call` it; never inlined.
#[inline(never)]
#[no_mangle]
pub extern "C" fn schedule_from_irq() {
    schedule();
}

/// The timer interrupt handler (naked). On entry the CPU has pushed
/// the interrupt frame (RIP, CS, RFLAGS) on the interrupted task's
/// stack. We push all GPRs, send the PIC EOI, run the tick and the
/// scheduler, then pop the GPRs and `iretq`. If the scheduler
/// switches tasks, execution continues in the *new* task inside its
/// own handler invocation: the switch lands just after the `call
/// schedule` below, so the new task pops its own saved registers
/// and returns through its own interrupt frame. A task that has
/// never run has no frame — its fabricated context returns into
/// `task_trampoline` instead, and the handler epilogue is skipped
/// for it (correct: there is nothing to return to).
#[unsafe(naked)]
pub unsafe extern "C" fn timer_handler() {
    core::arch::naked_asm!(
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // EOI to the master PIC (IRQ0 is on the master).
        "mov al, 0x20",
        "out 0x20, al",
        "call {tick}",
        "call {schedule}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rbp",
        "pop rbx",
        "pop rdx",
        "pop rcx",
        "pop rax",
        "iretq",
        tick = sym timer_tick,
        schedule = sym schedule_from_irq,
    );
}

/// Switch from one task's context to another's. Naked: pushes the
/// callee-saved registers, stores RSP into `*old_rsp`, loads RSP
/// from `new_rsp`, pops the new task's callee-saved registers, and
/// returns into it. `old_rsp`/`new_rsp` are pointers to the tasks'
/// saved-RSP slots (see `schedule`).
#[unsafe(naked)]
pub unsafe extern "C" fn switch_context(old_rsp: *mut u64, new_rsp: u64) {
    core::arch::naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    );
}

/// Entry point for a freshly scheduled task. Reads the current
/// task's start info and dispatches: a kernel function runs and
/// then exits; a program's trampoline jumps to the flat binary
/// (never returns). Never returns itself.
///
/// Interrupts are enabled first: a fresh task inherits the IF of
/// the context that switched to it (IF=0 when switching from the
/// timer handler or from `start()`), and without this the timer
/// would never fire again after the first fresh task ran.
fn task_trampoline() -> ! {
    interrupts::enable();
    let start = without_interrupts(|| {
        let s = SCHED.lock();
        s.tasks[s.current]
            .as_ref()
            .expect("current task missing")
            .start
    });
    match start {
        TaskStart::Fn(f) => {
            f();
        }
        TaskStart::Program {
            trampoline,
            entry,
            api_entry,
        } => {
            // The trampoline is naked asm: it sets the stack and
            // jumps to the program entry, never returning.
            unsafe {
                trampoline(entry, current_stack_top(), api_entry);
            }
        }
    }
    exit_current_task();
}

/// Install the IDT: the timer handler at vector 0x20 plus fault
/// handlers for the common CPU exceptions. The kernel calls this
/// after remapping the PIC and before enabling interrupts.
pub unsafe fn init_idt() {
    let idt = IDT.get_or_insert_with(InterruptDescriptorTable::new);
    idt[TIMER_VECTOR].set_handler_addr(VirtAddr::new(timer_handler as *const () as u64));
    idt.divide_error.set_handler_fn(divide_error_handler);
    idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
    idt.general_protection_fault
        .set_handler_fn(general_protection_handler);
    idt.page_fault.set_handler_fn(page_fault_handler);
    unsafe {
        (&*core::ptr::addr_of!(IDT))
            .as_ref()
            .expect("IDT not built")
            .load();
    }
}

/// Write a message straight to COM1 (raw port I/O, no locks) for
/// fault reporting. The UART was initialized by the kernel's serial
/// driver before the IDT is loaded; if it was not, these writes go
/// nowhere, which is acceptable for a fault path.
fn serial_write_str(s: &str) {
    let mut data: Port<u8> = Port::new(0x3F8);
    let mut lsr: Port<u8> = Port::new(0x3FD);
    for &b in s.as_bytes() {
        // Wait for the transmitter holding register to empty.
        loop {
            let status = unsafe { lsr.read() };
            if status & 0x20 != 0 {
                break;
            }
        }
        unsafe {
            data.write(b);
        }
    }
}

/// Fault halt: report the vector on the serial port and stop.
/// (No return: a fault in ring 0 with no recovery is fatal.)
fn fault_halt(vector: u8, msg: &str) -> ! {
    // 64 bytes: "\r\n" + "CPU FAULT vector " (17) + up to 3 digits +
    // ": " + the message (longest: "general protection fault", 24)
    // + "\r\n" = 2+17+3+2+24+2 = 50. Truncate the message if it
    // somehow still does not fit, so the fault reporter can never
    // panic itself (a too-small buffer here once masked a real
    // page fault with a slice panic).
    let mut buf = [0u8; 64];
    let mut n = 0;
    buf[n] = b'\r';
    n += 1;
    buf[n] = b'\n';
    n += 1;
    let head = b"CPU FAULT vector ";
    buf[n..n + head.len()].copy_from_slice(head);
    n += head.len();
    // Decimal vector number.
    let mut v = vector;
    let mut digits = [0u8; 3];
    let mut d = 0;
    if v == 0 {
        digits[d] = b'0';
        d += 1;
    } else {
        while v > 0 {
            digits[d] = b'0' + (v % 10);
            v /= 10;
            d += 1;
        }
    }
    for i in (0..d).rev() {
        buf[n] = digits[i];
        n += 1;
    }
    buf[n] = b':';
    n += 1;
    buf[n] = b' ';
    n += 1;
    let m = msg.as_bytes();
    let m = &m[..m.len().min(buf.len().saturating_sub(n + 2))];
    buf[n..n + m.len()].copy_from_slice(m);
    n += m.len();
    buf[n] = b'\r';
    n += 1;
    buf[n] = b'\n';
    n += 1;
    serial_write_str(core::str::from_utf8(&buf[..n]).unwrap_or("CPU FAULT\r\n"));
    loop {
        hlt();
    }
}

extern "x86-interrupt" fn divide_error_handler(_frame: InterruptStackFrame) {
    fault_halt(0, "divide error")
}

extern "x86-interrupt" fn invalid_opcode_handler(_frame: InterruptStackFrame) {
    fault_halt(6, "invalid opcode")
}

extern "x86-interrupt" fn general_protection_handler(
    _frame: InterruptStackFrame,
    _error_code: u64,
) {
    fault_halt(13, "general protection fault")
}

extern "x86-interrupt" fn page_fault_handler(
    _frame: InterruptStackFrame,
    _error_code: PageFaultErrorCode,
) {
    fault_halt(14, "page fault")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure round-robin choice over a state array: the same rule
    /// `schedule()` uses. (The real scheduler needs hardware to
    /// switch stacks, so the selection logic is tested standalone.)
    fn pick_next(states: &[TaskState], current: usize, idle_idx: usize) -> usize {
        let n = states.len();
        for i in 1..=n {
            let idx = (current + i) % n;
            if states[idx] == TaskState::Ready {
                return idx;
            }
        }
        idle_idx
    }

    #[test]
    fn round_robin_skips_blocked_and_dead() {
        use TaskState::*;
        let states = [Running, Ready, Blocked, Dead, Ready];
        assert_eq!(pick_next(&states, 0, 0), 1);
        assert_eq!(pick_next(&states, 1, 0), 4);
        assert_eq!(pick_next(&states, 4, 0), 1);
    }

    #[test]
    fn round_robin_falls_back_to_idle() {
        use TaskState::*;
        let states = [Running, Blocked, Dead];
        assert_eq!(pick_next(&states, 0, 0), 0);
    }

    #[test]
    fn round_robin_wraps_around() {
        use TaskState::*;
        let states = [Ready, Running, Blocked];
        assert_eq!(pick_next(&states, 1, 0), 0);
    }

    #[test]
    fn tick_hz_is_100() {
        assert_eq!(TICK_HZ, 100);
    }

    fn dummy_fn() {}

    fn dummy_task(id: u32, state: TaskState) -> Task {
        Task {
            id,
            name: alloc::format!("T{id}"),
            state,
            ticks: 0,
            wake_tick: 0,
            stack: alloc::vec![0u8; 64],
            ctx_rsp: 0,
            start: TaskStart::Fn(dummy_fn),
        }
    }

    #[test]
    fn extract_dead_tasks_reaps_only_unprotected_dead() {
        let mut s = Scheduler::new();
        s.idle_idx = 0;
        s.current = 1;
        s.tasks[0] = Some(dummy_task(1, TaskState::Dead)); // idle: protected
        s.tasks[1] = Some(dummy_task(2, TaskState::Dead)); // current: protected
        s.tasks[2] = Some(dummy_task(3, TaskState::Dead)); // reapable
        s.tasks[3] = Some(dummy_task(4, TaskState::Ready)); // alive
        s.tasks[4] = Some(dummy_task(5, TaskState::Dead)); // reapable
        let (dead, count) = s.extract_dead_tasks();
        assert_eq!(count, 2);
        assert_eq!(s.total_reaped, 2);
        assert!(s.tasks[0].is_some(), "idle task must never be reaped");
        assert!(s.tasks[1].is_some(), "current task must not be reaped");
        assert!(s.tasks[2].is_none());
        assert!(s.tasks[3].is_some());
        assert!(s.tasks[4].is_none());
        // Extracted tasks carry their stacks out for dropping.
        let ids: alloc::vec::Vec<u32> = dead.iter().flatten().map(|t| t.id).collect();
        assert_eq!(ids, alloc::vec![3, 5]);
        drop(dead);
        // A second extraction finds nothing new.
        let (_dead2, count2) = s.extract_dead_tasks();
        assert_eq!(count2, 0);
        assert_eq!(s.total_reaped, 2);
    }

    #[test]
    fn free_slot_uses_empty_slots_only() {
        let mut s = Scheduler::new();
        s.tasks[0] = Some(dummy_task(1, TaskState::Dead));
        s.tasks[1] = Some(dummy_task(2, TaskState::Ready));
        // A Dead slot is not handed out until reaped.
        assert_eq!(s.free_slot(), Some(2));
        s.tasks[2] = Some(dummy_task(3, TaskState::Dead));
        for i in 3..MAX_TASKS {
            s.tasks[i] = Some(dummy_task(10 + i as u32, TaskState::Ready));
        }
        assert_eq!(s.free_slot(), None);
        // After reaping, the dead slots become available.
        s.current = 1;
        s.idle_idx = 1;
        let (_dead, count) = s.extract_dead_tasks();
        assert_eq!(count, 2);
        assert_eq!(s.free_slot(), Some(0));
    }
}
