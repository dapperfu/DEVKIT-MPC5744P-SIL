//! Windows consoles. The program is a console program, so that scripts wait
//! for it and see its messages and exit code.

use std::os::windows::process::CommandExt;
use std::process::Command;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
    fn FreeConsole() -> i32;
}

/// Closes the console if Windows opened it for this program alone, as it does
/// on a start from the Start menu or Explorer. A terminal's console stays.
pub fn close_own_console() {
    let mut list = [0u32; 2];
    // SAFETY: `list` has room for the count that is passed.
    unsafe {
        if GetConsoleProcessList(list.as_mut_ptr(), 2) == 1 {
            FreeConsole();
        }
    }
}

/// Keeps a console program from opening a console window.
pub fn quiet(cmd: &mut Command) -> &mut Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}
