//! Opening an address in the browser of the desktop.

use std::{
    process::{Command, Stdio},
    thread,
};

/// Tries to open the address, without waiting for the browser. The address was
/// printed, so a machine without a browser or a desktop needs no message.
pub(crate) fn open(url: &str) {
    let Some(mut command) = system::command() else {
        return;
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = command.spawn() {
        thread::spawn(move || child.wait());
    }
}

#[cfg(unix)]
mod system {
    use super::Command;
    use std::os::unix::process::CommandExt;

    pub(super) fn command() -> Option<Command> {
        let mut command = if cfg!(target_os = "macos") {
            Command::new("open")
        } else {
            // Without a desktop this would start a text browser in the terminal.
            let has_desktop = ["DISPLAY", "WAYLAND_DISPLAY"]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
            has_desktop.then(|| Command::new("xdg-open"))?
        };
        // Ctrl+C in the terminal ends the viewer, but not the browser.
        command.process_group(0);
        Some(command)
    }
}

#[cfg(windows)]
mod system {
    use super::Command;

    pub(super) fn command() -> Option<Command> {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        Some(command)
    }
}
