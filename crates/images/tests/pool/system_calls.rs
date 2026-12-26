//! Lets system calls of this thread fail that no test could make fail otherwise.

use std::io;

/// Which calls get another answer than usual.
pub struct Rule {
    pub call: libc::c_long,
    /// Limits the rule to calls with this third argument.
    pub third: Option<libc::c_int>,
    pub answer: Answer,
}

#[derive(Clone, Copy)]
pub enum Answer {
    Usual,
    OutOfMemory,
    /// The process ends with SIGSYS.
    End,
}

/// Applies the first rule that fits, for the rest of the life of this thread.
pub fn answer_calls(rules: &[Rule], others: Answer) {
    const NUMBER: u32 = 0;
    const THIRD_ARGUMENT: u32 = 32;
    let step = |code: u32, k, jf| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let load = |offset| step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0);
    let unless_equal =
        |value, skipped| step(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, value, skipped);
    let answer = |answer| {
        let value = match answer {
            Answer::Usual => libc::SECCOMP_RET_ALLOW,
            Answer::OutOfMemory => libc::SECCOMP_RET_ERRNO | libc::ENOMEM as u32,
            Answer::End => libc::SECCOMP_RET_KILL_PROCESS,
        };
        step(libc::BPF_RET | libc::BPF_K, value, 0)
    };
    let mut program = Vec::new();
    for rule in rules {
        program.push(load(NUMBER));
        match rule.third {
            Some(third) => program.extend([
                unless_equal(rule.call as u32, 3),
                load(THIRD_ARGUMENT),
                unless_equal(third as u32, 1),
            ]),
            None => program.push(unless_equal(rule.call as u32, 1)),
        }
        program.push(answer(rule.answer));
    }
    program.push(answer(others));
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: The kernel copies the program, which is valid during the call. It
    // only changes the answers to system calls.
    let done = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    };
    assert!(done, "{}", io::Error::last_os_error());
}

pub fn refuse(call: libc::c_long) {
    let rule = Rule {
        call,
        third: None,
        answer: Answer::OutOfMemory,
    };
    answer_calls(&[rule], Answer::Usual);
}
