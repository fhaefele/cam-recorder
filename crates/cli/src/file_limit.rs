/// Makes a write fail if it goes beyond the limit of the process for the size of a file, as it
/// does on a full disk. Without this, the kernel ends the process with `SIGXFSZ`.
///
/// For the start of a program, whatever it does. It stays so until the process ends. If this
/// fails, only that limit is worse, so nobody has to know.
#[cfg(unix)]
pub fn refuse_too_large_files() {
    use std::{ffi::c_int, mem, ptr};

    extern "C" fn nothing(_signal: c_int) {}

    // SAFETY: Zeros are a valid `sigaction`, all pointers are valid for their call, and a
    // handler that does nothing is safe in any thread at any time.
    unsafe {
        let mut before: libc::sigaction = mem::zeroed();
        let is_known = libc::sigaction(libc::SIGXFSZ, ptr::null(), &mut before) == 0;
        // Whoever ignores or handles it gets the same error. Child processes would inherit an
        // ignored signal, but not a handler.
        if is_known && before.sa_sigaction == libc::SIG_DFL {
            let mut action: libc::sigaction = mem::zeroed();
            action.sa_sigaction = nothing as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGXFSZ, &action, ptr::null_mut());
        }
    }
}

/// There is no such limit.
#[cfg(not(unix))]
pub fn refuse_too_large_files() {}
