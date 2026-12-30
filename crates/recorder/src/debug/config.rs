//! Build a validated, self-contained simulation TOML without resolving any
//! path from the original recording settings.

use super::Arguments;
use cam_recorder_config::{DeclaredSession, LoadedSession, MAX_DOCUMENT_BYTES};
use cam_recorder_model::CameraName;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

fn read(path: &Path) -> io::Result<Vec<u8>> {
    if !path.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular configuration file"));
    }
    let file = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular configuration file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn prepare(config: &Path, args: &Arguments) -> Result<LoadedSession, String> {
    let bytes = read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let original = DeclaredSession::parse(&bytes).map_err(|e| e.to_string())?;
    let output = std::path::absolute(&args.output).map_err(|e| e.to_string())?;
    let parent = output.parent().ok_or("expected a new output directory")?;
    let directory = parent
        .canonicalize()
        .map_err(|e| format!("{}: {e}", parent.display()))?
        .join(
            output
                .file_name()
                .ok_or("expected a new output directory")?,
        );
    let requested = original
        .with_directory(&directory)
        .map_err(|e| e.to_string())?;
    let mut tables = requested.tables();
    let hardware = tables.get_mut("hardware").expect("resolved hardware table");
    hardware.insert("board_serial", r#""synthetic-board""#.into());
    hardware.insert("frame_trigger_output_enabled", "false".into());
    for (i, name) in requested.settings().cameras.keys().enumerate() {
        let mut camera = tables.remove(name.as_str()).expect("resolved camera table");
        camera.insert("hardware_id", format!(r#""synthetic-{}""#, i + 1));
        tables.insert(CameraName::ALL[i].as_str(), camera);
    }
    let recording = tables
        .get_mut("recording")
        .expect("resolved recording table");
    recording.insert("filename", r#""simulation-<recording:04>""#.into());
    recording.insert("keyboard_enabled", "true".into());
    recording.insert("front_gpio_enabled", "false".into());
    recording.insert("acknowledgement_board_index", "0".into());
    recording.insert("auto_recovery", "false".into());
    if let Some(capacity) = args.capacity {
        recording.insert("recording_capacity", capacity.to_string());
    }
    if let Some(workers) = args.writers {
        recording.insert("writer_workers", workers.to_string());
    }
    let mut text = String::from("schema_version = 2\n");
    for (name, table) in tables {
        text += &format!("\n[{name}]\n");
        for (key, value) in table {
            text += &format!("{key} = {value}\n");
        }
    }
    let source = text.into_bytes();
    let session = DeclaredSession::parse(&source)
        .and_then(|declared| declared.with_directory(&directory))
        .map_err(|e| e.to_string())?;
    let path = directory.join("simulation.toml");
    Ok(LoadedSession {
        opened: path.clone(),
        path,
        source,
        session,
    })
}

pub(super) fn create_output(loaded: &LoadedSession) -> io::Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(loaded.session.directory())?;
    File::create_new(&loaded.path)?.write_all(&loaded.source)
}
