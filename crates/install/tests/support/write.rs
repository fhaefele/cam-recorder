//! Writing a program that a test starts right after that.

use std::{fs, path::Path};

/// Writes a program or script, or replaces its content.
///
/// Another process does it. A process that another thread of the tests is starting has
/// for a moment a copy of every file that is open here. If the program was open for
/// writing, the system would refuse to start it: "Text file busy".
#[cfg(unix)]
pub fn write_program(path: &Path, content: impl AsRef<[u8]>) {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat >\"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = writer.stdin.take().unwrap();
    input.write_all(content.as_ref()).unwrap();
    drop(input);
    assert!(writer.wait().unwrap().success(), "{}", path.display());
    assert_eq!(fs::read(path).unwrap(), content.as_ref());
}

#[cfg(not(unix))]
pub fn write_program(path: &Path, content: impl AsRef<[u8]>) {
    fs::write(path, content).unwrap();
}
