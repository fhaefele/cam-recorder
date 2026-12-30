//! Resolve one run, without following paths from its settings or event log.
use cam_recorder_playback::Directory;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(super) struct Inputs {
    pub config: PathBuf,
    pub sources: Vec<PathBuf>,
    pub runtime: Option<PathBuf>,
}

pub(super) fn resolve(
    session: Option<&Path>,
    config: Option<&Path>,
    sources: &[PathBuf],
    runtime: Option<&Path>,
    explicit_triggers: bool,
) -> Result<Inputs, String> {
    let Some(run) = session else {
        return Ok(Inputs {
            config: config
                .ok_or("provide --session DIR or --config PATH")?
                .to_owned(),
            sources: sources.to_vec(),
            runtime: runtime.map(Path::to_owned),
        });
    };
    if !run.is_dir() {
        return Err(format!("expected a run directory at {}", run.display()));
    }
    let config = match config {
        Some(path) => path.to_owned(),
        None => discovered(run.join("effective-session.toml"), "--config")?,
    };
    let runtime = match runtime {
        Some(path) => Some(path.to_owned()),
        None if explicit_triggers => None,
        None => Some(discovered(
            run.join("runtime.jsonl"),
            "--triggers-ms or --runtime",
        )?),
    };
    let sources = if sources.is_empty() {
        let recordings = Directory {
            path: run.to_owned(),
            recursive: false,
        }
        .finished_files()?;
        if recordings.is_empty() {
            return Err(format!(
                "no finished recordings in {}, select a single run or supply --source",
                run.display()
            ));
        }
        recordings
            .into_iter()
            .map(|path| discovered(path, "--source"))
            .collect::<Result<_, _>>()?
    } else {
        sources.to_vec()
    };
    Ok(Inputs {
        config,
        sources,
        runtime,
    })
}

// A directory is a convenience for selecting inputs, never a request to
// follow links to recordings elsewhere or to wait for a pipe.
fn discovered(path: PathBuf, option: &str) -> Result<PathBuf, String> {
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(path),
        result => {
            let why = result.err().map_or_else(
                || "expected a regular file".to_owned(),
                |error| error.to_string(),
            );
            Err(format!(
                "{}: {why}, supply {option} explicitly",
                path.display()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_run_in_playback_order_without_unfinished_or_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        for name in [
            "runtime.jsonl",
            "effective-session.toml",
            "a.incomplete.h5",
            "take10.h5",
            "take2.h5",
        ] {
            fs::write(run.join(name), "").unwrap();
        }
        fs::create_dir(run.join("other")).unwrap();
        fs::write(run.join("other/a.h5"), "").unwrap();
        let inputs = resolve(Some(run), None, &[], None, false).unwrap();
        assert_eq!(
            inputs.sources,
            [run.join("take2.h5"), run.join("take10.h5")]
        );
        assert_eq!(inputs.config, run.join("effective-session.toml"));
        assert_eq!(inputs.runtime, Some(run.join("runtime.jsonl")));
        std::os::unix::fs::symlink(run.join("take2.h5"), run.join("alias.h5")).unwrap();
        assert!(resolve(Some(run), None, &[], None, false).is_err());
    }

    #[test]
    fn no_implicit_synthetic_frames_or_schedule_for_a_missing_input() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let config = Some(Path::new("other.toml"));
        let selected = [PathBuf::from("b.h5"), PathBuf::from("a.h5")];
        assert!(resolve(Some(run), config, &[], None, true).is_err());
        assert!(resolve(Some(run), config, &selected, None, false).is_err());
        let inputs = resolve(Some(run), config, &selected, None, true).unwrap();
        assert_eq!(inputs.sources, selected);
        assert!(inputs.runtime.is_none());
        assert!(resolve(None, None, &[], None, false).is_err());
        assert!(
            resolve(None, config, &[], None, false)
                .unwrap()
                .sources
                .is_empty()
        );
    }
}
