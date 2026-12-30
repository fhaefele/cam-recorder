#[path = "../../cli/tests/support/shells.rs"]
mod shells;

#[test]
fn shells_complete_commands_options_values_and_paths() {
    let shells = ["bash", "zsh", "fish", "powershell"];
    shells::check(
        env!("CARGO_BIN_EXE_cam-recorder"),
        &[
            ("debug ", &["simulate"], &["record"]),
            (
                "debug simulate --",
                &["--session", "--source", "--output"],
                &["--effective-toml"],
            ),
            ("rec", &["record"], &["check"]),
            ("record --", &["--config", "--json"], &["--effective-toml"]),
            ("list --color al", &["always"], &["never"]),
            ("check --color=al", &["always"], &["never"]),
            ("", &["record", "self"], &["update"]),
            ("up", &[], &["update"]),
            ("check --config syn", &["synthetic.h5"], &[]),
            ("inspect --", &["--json", "--effective-toml"], &["--config"]),
            ("inspect syn", &["synthetic.h5", "synthetic-session"], &[]),
            (
                "self ",
                &["completion", "repair", "status", "uninstall", "update"],
                &["record", "rollback"],
            ),
            (
                "self update --",
                &["--channel", "--check", "--dry-run", "--version"],
                &["--config"],
            ),
            (
                "self update --channel ",
                &["main", "stable"],
                &["synthetic.h5"],
            ),
            ("self uninstall --", &["--dry-run", "--yes"], &["--channel"]),
            ("self completion ", &shells, &["synthetic.h5"]),
            ("help ", &["record", "self"], &["synthetic.h5", "ls"]),
            ("help --color=al", &["always"], &["never"]),
            ("help rec", &["record"], &["check", "recode"]),
            ("help self ", &["completion", "update"], &["record", "ls"]),
        ],
    );
}
