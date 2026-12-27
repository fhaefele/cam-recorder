//! The shells of the computers that record. Other systems have other versions.
#![cfg(target_os = "linux")]

#[path = "../../cli/tests/support/shells.rs"]
mod shells;

#[test]
fn shells_complete_files_commands_and_the_options_of_each() {
    let shells = ["bash", "zsh", "fish", "powershell"];
    shells::check(
        env!("CARGO_BIN_EXE_cam-recorder-viewer"),
        &[
            ("ins", &["inspect"], &["self"]),
            ("syn", &["synthetic.h5", "synthetic-session"], &["inspect"]),
            ("--", &["--directory", "--watch", "--port"], &["--json"]),
            ("--color ", &["auto", "always", "never"], &["inspect"]),
            ("--directory syn", &["synthetic-session"], &[]),
            ("--watch --dir", &["--directory"], &[]),
            ("synthetic.h5 syn", &["synthetic.h5"], &[]),
            ("synthetic.h5 --", &["--port", "--no-browser"], &["--json"]),
            ("a.h5 b.h5 --", &["--port", "--no-browser"], &["--json"]),
            ("--color=al", &["always"], &["never"]),
            ("inspect --", &["--json", "--effective-toml"], &["--watch"]),
            ("inspect syn", &["synthetic.h5"], &[]),
            (
                "self ",
                &["completion", "status", "update"],
                &["inspect", "help"],
            ),
            ("self update --channel=st", &["stable"], &["main"]),
            ("update --ch", &["--channel", "--check"], &["--watch"]),
            ("self completion ", &shells, &["synthetic.h5"]),
            ("help ", &["inspect", "self"], &["synthetic.h5", "ls"]),
            ("self completion z", &["zsh"], &["bash"]),
        ],
    );
}
