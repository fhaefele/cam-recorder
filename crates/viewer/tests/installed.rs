#![cfg(target_os = "linux")]

#[path = "../../cli/tests/support/installed.rs"]
mod installed;

#[test]
fn an_update_cannot_delete_the_version_that_runs() {
    installed::keeps_its_version(env!("CARGO_BIN_EXE_cam-recorder-viewer"));
}
