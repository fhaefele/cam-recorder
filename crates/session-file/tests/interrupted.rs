//! A save that is killed or runs out of space leaves a complete file.
//!
//! This is a program of its own, because the limit for the size of files holds for the
//! whole process.

mod support;

use std::{
    env, fs,
    io::Read as _,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use cam_recorder_model::CameraName::Camera2;
use cam_recorder_session_file::{SaveProblem, SessionFile};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use support::applied;

const SESSION: &str = include_str!("data/session.toml");

const ENDLESS: &str = "SAVE_ENDLESSLY";

/// Saves two gains in turn until the process is killed.
fn save_endlessly(path: &Path) -> ! {
    let mut file = SessionFile::read(path).unwrap();
    println!("ready");
    for gain in [1.5, 2.5].into_iter().cycle() {
        let applied = applied(file.session(), |values| {
            values.cameras.get_mut(&Camera2).unwrap().gain_db = gain;
        });
        file = file.save(&applied, SystemTime::now()).unwrap().file;
    }
    unreachable!()
}

#[test]
fn an_interrupted_save_leaves_a_complete_file() {
    if let Some(path) = env::var_os(ENDLESS) {
        save_endlessly(Path::new(&path));
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session.toml");
    fs::write(&path, SESSION).unwrap();
    for round in 0..40 {
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "an_interrupted_save_leaves_a_complete_file",
                "--nocapture",
            ])
            .env(ENDLESS, &path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = child.stdout.take().unwrap();
        let mut seen = String::new();
        while !seen.contains("ready") {
            let mut byte = [0];
            assert_eq!(output.read(&mut byte).unwrap(), 1, "{seen}");
            seen.push(byte[0].into());
        }
        std::thread::sleep(Duration::from_micros(700 * round));
        child.kill().unwrap();
        child.wait().unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.ends_with("post_trigger_frames = \"85 frames\"\n"),
            "{content}"
        );
        let session = SessionFile::read(&path).unwrap().session().tuned_values();
        assert!([0.0, 1.5, 2.5].contains(&session.cameras[&Camera2].gain_db));
    }
    // What stays behind has the name in the documentation and disturbs no later save.
    let left: Vec<String> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "session.toml")
        .collect();
    for name in &left {
        let random = name.strip_prefix(".session.toml.").unwrap();
        assert_eq!(random.strip_suffix(".tmp").unwrap().len(), 6, "{name}");
    }
    let file = SessionFile::read(&path).unwrap();
    let applied = applied(file.session(), |values| values.frame_rate_hz = 50.0);
    file.save(&applied, SystemTime::now()).unwrap();
    assert_eq!(
        fs::read_dir(directory.path()).unwrap().count(),
        left.len() + 1
    );
    full_disk();
}

fn full_disk() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("session.toml");
    fs::write(&path, SESSION).unwrap();
    let file = SessionFile::read(&path).unwrap();
    let applied = applied(file.session(), |values| values.frame_rate_hz = 50.0);

    // SAFETY: The program has no handler for this signal and starts no thread here.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    let before = getrlimit(Resource::Fsize);
    let limit = Rlimit {
        current: Some(SESSION.len() as u64 / 2),
        maximum: before.maximum,
    };
    setrlimit(Resource::Fsize, limit).unwrap();
    let result = file.save(&applied, SystemTime::now());
    setrlimit(Resource::Fsize, before).unwrap();

    let error = result.unwrap_err();
    assert!(!error.to_string().contains(".session.toml."), "{error}");
    let problem = error.problem;
    assert!(matches!(problem, SaveProblem::Write(_)), "{problem:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), SESSION);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    file.save(&applied, SystemTime::now()).unwrap();
}
