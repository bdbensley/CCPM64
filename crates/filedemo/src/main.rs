//! FILEDEMO — CCPM64 file API demo.
//!
//! Creates the subdirectory `/DEMO`, writes `/DEMO/NOTES.TXT`,
//! reads it back and prints it, then exits. Run it in the
//! foreground (`FILEDEMO`) or in the background (`RUN FILEDEMO`).

#![no_std]
#![no_main]

use ccpm64_sys::*;

#[no_mangle]
pub extern "C" fn main() -> i32 {
    print_str("FILEDEMO: creating /DEMO\r\n");
    if !mkdir("/DEMO") {
        print_str("FILEDEMO: mkdir /DEMO failed (may already exist)\r\n");
    }
    print_str("FILEDEMO: writing /DEMO/NOTES.TXT\r\n");
    match File::open("/DEMO/NOTES.TXT", OpenMode::Write) {
        Some(mut f) => {
            let _ = f.write(b"Hello from FILEDEMO!\r\n");
            let _ = f.write(b"This file lives in a subdirectory.\r\n");
            f.close();
        }
        None => {
            print_str("FILEDEMO: open for write failed\r\n");
            return 1;
        }
    }
    print_str("FILEDEMO: reading it back\r\n");
    match File::open("/DEMO/NOTES.TXT", OpenMode::Read) {
        Some(mut f) => {
            let mut buf = [0u8; 128];
            loop {
                match f.read(&mut buf) {
                    Some(0) | None => break,
                    Some(n) => {
                        for &b in &buf[..n] {
                            print_char(b);
                        }
                    }
                }
            }
            f.close();
        }
        None => {
            print_str("FILEDEMO: open for read failed\r\n");
            return 1;
        }
    }
    print_str("FILEDEMO: done\r\n");
    0
}
