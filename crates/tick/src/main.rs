//! TICK — CCPM64 background-task demo.
//!
//! Prints `TICK n` once a second (100 timer ticks), forever, using
//! the sleep API. It is meant to be started with `RUN TICK`: while
//! it runs, the shell stays responsive, proving the scheduler
//! preempts it. Stop it with `KILL <id>` (see TASK for the id).

#![no_std]
#![no_main]

use ccpm64_sys::*;

/// Print an unsigned decimal number (no allocation).
fn print_u64(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if v == 0 {
        print_char(b'0');
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    for &b in &buf[i..] {
        print_char(b);
    }
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut n: u64 = 0;
    loop {
        n += 1;
        print_str("TICK ");
        print_u64(n);
        print_str("\r\n");
        sleep(100); // 100 ticks = 1 second
    }
}
