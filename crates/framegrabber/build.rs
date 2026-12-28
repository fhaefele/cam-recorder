//! Keeps the version of the linked SDK for `--version`. A link to its directory can point to
//! another version by the time that the program runs.

use std::{env, path::Path};

#[path = "src/sdk_version.rs"]
mod sdk_version;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/sdk_version.rs");
    println!("cargo::rerun-if-env-changed=BASLER_FG_SDK_DIR");
    if env::var_os("CARGO_FEATURE_SDK").is_some()
        && let Some(directory) = env::var_os("BASLER_FG_SDK_DIR")
    {
        let version =
            sdk_version::sdk_version(Path::new(&directory)).unwrap_or_else(|| "unknown".into());
        println!("cargo::rustc-env=CAM_RECORDER_LINKED_SDK={version}");
    }
}
