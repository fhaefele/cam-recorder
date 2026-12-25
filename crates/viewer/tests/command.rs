use std::process::Command;

fn viewer(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cam-recorder-viewer"))
        .args(args)
        .output()
        .expect("start cam-recorder-viewer")
}

#[test]
fn version_names_the_command_and_release() {
    let output = viewer(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!("cam-recorder-viewer ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[test]
fn unknown_options_are_a_usage_error() {
    let output = viewer(&["--no-such-option"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}
