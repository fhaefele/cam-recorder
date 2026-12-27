//! Finding and loading builds on GitHub.
//!
//! Everything but the files of the main branch can be read without an account,
//! through `curl`. For those files GitHub wants to know who asks, so they come
//! through `gh`.

use std::{
    env::consts::{ARCH, OS},
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde::{Deserialize, de::DeserializeOwned};

use crate::{
    Channel, Error,
    computer::Computer,
    manifest::{FileRecord, Manifest, is_lower_hex},
    process::{self, Failure, Finished},
};

const REPOSITORY: &str = "fhaefele/cam-recorder";
/// The checks that a commit on the main branch has to pass.
const WORKFLOW: &str = "ci.yml";
const GH_SOURCE: &str = "https://cli.github.com or name a release with update --version";
const LARGEST_FILE: u64 = 1 << 30;
const LONGEST_DOWNLOAD: Duration = Duration::from_secs(30 * 60);
const JSON: &str = "application/vnd.github+json";
/// Lets GitHub answer with nothing but the full name of a commit.
const COMMIT_NAME: &str = "application/vnd.github.sha";

/// A build that can be installed on this kind of computer.
#[derive(Clone, Debug)]
pub(crate) struct Build {
    /// Only a release says this before it is loaded.
    pub version: Option<String>,
    pub commit: String,
    /// `None` if GitHub no longer stores it.
    file: Option<Remote>,
}

#[derive(Clone, Debug)]
struct Remote {
    place: Place,
    size: u64,
    /// `sha256:` and the checksum.
    digest: String,
}

#[derive(Clone, Debug)]
enum Place {
    Address(String),
    Artifact(u64),
    /// Somebody else has loaded and checked it, and maybe unpacked it.
    Local(PathBuf),
}

impl Build {
    /// The newest build of a channel, which was loaded already.
    pub fn local(channel: Channel, manifest: &Manifest, path: &Path) -> Self {
        Self {
            version: (channel == Channel::Stable).then(|| manifest.version.clone()),
            commit: manifest.commit.clone(),
            file: Some(Remote {
                place: Place::Local(path.to_owned()),
                size: 0,
                digest: String::new(),
            }),
        }
    }

    pub fn local_path(&self) -> Option<&Path> {
        match &self.file {
            Some(Remote {
                place: Place::Local(path),
                ..
            }) => Some(path),
            _ => None,
        }
    }

    fn remote(&self) -> Result<&Remote, Error> {
        let Some(file) = &self.file else {
            return Err(online(format!(
                "GitHub does not store {} any more. Update to a newer one instead",
                self.name()
            )));
        };
        if file.size > LARGEST_FILE {
            return Err(online(format!("the file of {} is too large", self.name())));
        }
        Ok(file)
    }

    pub fn check_available(&self, computer: &Computer) -> Result<(), Error> {
        if matches!(self.remote()?.place, Place::Artifact(_)) && !computer.has_program("gh") {
            return Err(missing_program("gh", GH_SOURCE));
        }
        Ok(())
    }

    /// How people call it.
    pub fn name(&self) -> String {
        let commit = &self.commit[..12];
        match &self.version {
            Some(version) => format!("release {version} (commit {commit})"),
            None => format!("commit {commit} of the main branch"),
        }
    }
}

/// A file that a run of the checks has stored.
#[derive(Deserialize)]
struct Artifact {
    id: u64,
    name: String,
    size_in_bytes: u64,
    expired: bool,
    digest: Option<String>,
    workflow_run: RunOfFile,
}

#[derive(Deserialize)]
struct RunOfFile {
    id: u64,
}

/// How a commit relates to another one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Order {
    Newer,
    Older,
    Diverged,
    Unknown,
}

pub(crate) struct GitHub<'a> {
    pub computer: &'a Computer,
    /// For each question. Loading a file may take longer.
    pub limit: Duration,
}

impl GitHub<'_> {
    /// The release with this version, or the newest one.
    pub fn release(&self, version: Option<&str>) -> Result<Build, Error> {
        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
            assets: Vec<Asset>,
        }
        #[derive(Deserialize)]
        struct Asset {
            name: String,
            size: u64,
            digest: Option<String>,
            browser_download_url: String,
        }
        let path = match version {
            Some(version) => format!("releases/tags/v{version}"),
            None => "releases/latest".to_owned(),
        };
        let Some(release) = self.json::<Release>(&path)? else {
            return Err(online(match version {
                Some(version) => format!("there is no release {version}"),
                None => "no release was published yet. --channel main installs the newest state \
                         of the main branch"
                    .to_owned(),
            }));
        };
        let tag = release.tag_name;
        if let Some(version) = version
            && tag != format!("v{version}")
        {
            return Err(online(format!(
                "GitHub gave release {tag} instead of v{version}"
            )));
        }
        let commit = self
            .commit(&tag)?
            .ok_or_else(|| online(format!("GitHub does not know the commit of {tag}")))?;
        let name = file_name();
        let file = release.assets.into_iter().find(|asset| asset.name == name);
        let file = file.ok_or_else(|| online(format!("release {tag} has no {name}")))?;
        Ok(Build {
            version: Some(tag.trim_start_matches('v').to_owned()),
            commit,
            file: Some(Remote {
                place: Place::Address(file.browser_download_url),
                size: file.size,
                digest: file.digest.unwrap_or_default(),
            }),
        })
    }

    /// The newest build of the main branch that passed all checks and is still
    /// stored, or that of one commit. `installed` is returned also if it is not
    /// stored any more, because nothing newer is available then.
    pub fn main_build(
        &self,
        commit: Option<&str>,
        installed: Option<&str>,
    ) -> Result<Build, Error> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        #[derive(Deserialize)]
        struct Run {
            id: u64,
            head_sha: String,
            head_branch: Option<String>,
            event: String,
            conclusion: Option<String>,
        }
        let only = commit.map_or(String::new(), |commit| format!("&head_sha={commit}"));
        let path = format!(
            "actions/workflows/{WORKFLOW}/runs?branch=main&event=push&status=success&per_page=100{only}"
        );
        let mut runs = self
            .json::<Runs>(&path)?
            .map_or(Vec::new(), |found| found.workflow_runs);
        // Asked for above, but a wrong build must never slip through.
        runs.retain(|run| {
            run.head_branch.as_deref() == Some("main")
                && run.event == "push"
                && run.conclusion.as_deref() == Some("success")
                && is_commit(&run.head_sha)
                && commit.is_none_or(|commit| commit == run.head_sha)
        });
        // One question for all of them, because GitHub answers only a few in an
        // hour. An old build may not be among the newest files.
        let mut files = match (commit, runs.first()) {
            (_, None) => Vec::new(),
            (Some(_), Some(run)) => self.artifacts(&format!("runs/{}/artifacts?", run.id))?,
            (None, Some(_)) => self.artifacts("artifacts?")?,
        };
        for run in runs {
            let file = files.iter().position(|file| file.workflow_run.id == run.id);
            let file = file.map(|index| files.swap_remove(index));
            let is_installed = installed.is_some_and(|own| run.head_sha.starts_with(own));
            if file.is_some() || is_installed {
                return Ok(Build {
                    version: None,
                    commit: run.head_sha,
                    file: file.map(|file| Remote {
                        place: Place::Artifact(file.id),
                        size: file.size_in_bytes,
                        digest: file.digest.unwrap_or_default(),
                    }),
                });
            }
        }
        Err(online(match commit {
            Some(commit) => format!(
                "GitHub has no build of commit {} any more. Update to a newer one instead",
                &commit[..12]
            ),
            None => "GitHub stores no build of the main branch that passed all checks, so the \
                     channel main has nothing to install at the moment. --channel stable installs \
                     a release"
                .to_owned(),
        }))
    }

    /// The archives for this kind of computer that are still stored.
    fn artifacts(&self, place: &str) -> Result<Vec<Artifact>, Error> {
        #[derive(Deserialize)]
        struct Artifacts {
            artifacts: Vec<Artifact>,
        }
        let name = file_name();
        let path = format!("actions/{place}name={name}&per_page=100");
        let found = self.json::<Artifacts>(&path)?;
        let mut files = found.map_or(Vec::new(), |found| found.artifacts);
        files.retain(|file| file.name == name && !file.expired);
        Ok(files)
    }

    /// The full name of the commit that a tag or a short name leads to.
    pub fn commit(&self, name: &str) -> Result<Option<String>, Error> {
        let found = self.ask(&format!("commits/{name}"), COMMIT_NAME)?;
        Ok(found.filter(|commit| is_commit(commit)))
    }

    /// How `new` relates to `old`, which can be short.
    pub fn order(&self, new: &str, old: &str) -> Result<Order, Error> {
        #[derive(Deserialize)]
        struct Comparison {
            status: String,
        }
        let path = format!("compare/{old}...{new}?per_page=1");
        let found = self.json::<Comparison>(&path)?;
        Ok(match found.as_ref().map(|found| found.status.as_str()) {
            Some("ahead") => Order::Newer,
            Some("behind") => Order::Older,
            Some("diverged") => Order::Diverged,
            _ => Order::Unknown,
        })
    }

    /// Loads the archive of a build and compares it with its checksum.
    pub fn load(&self, build: &Build, path: &Path) -> Result<(), Error> {
        let file = build.remote()?;
        match &file.place {
            Place::Address(address) => self.load_address(address, path)?,
            Place::Artifact(id) => self.load_artifact(*id, path)?,
            Place::Local(_) => return Ok(()),
        }
        let found = FileRecord::of(path).map_err(|error| Error::disk("read", path, error))?;
        if file.digest == format!("sha256:{}", found.sha256) {
            Ok(())
        } else {
            Err(online(format!(
                "the file of {} does not have the checksum that GitHub names. Try again",
                build.name()
            )))
        }
    }

    /// Loads the source of a commit as an archive.
    pub fn load_source(&self, commit: &str, path: &Path) -> Result<(), Error> {
        let address = format!("{}/repos/{REPOSITORY}/tarball/{commit}", self.computer.api);
        self.load_address(&address, path)
    }

    fn load_address(&self, address: &str, path: &Path) -> Result<(), Error> {
        let mut curl = self.curl(address, JSON);
        curl.arg("--output")
            .arg(path)
            .args([
                "--retry",
                "2",
                "--speed-limit",
                "1000",
                "--speed-time",
                "60",
            ])
            .args(["--max-filesize", &LARGEST_FILE.to_string()]);
        match self.answer(&mut curl, LONGEST_DOWNLOAD)? {
            Some(_) => Ok(()),
            None => Err(online(format!("{address} does not exist"))),
        }
    }

    fn load_artifact(&self, id: u64, path: &Path) -> Result<(), Error> {
        let file = File::create(path).map_err(|error| Error::disk("create", path, error))?;
        let mut gh = self.computer.command("gh");
        gh.arg("api")
            .arg(format!("repos/{REPOSITORY}/actions/artifacts/{id}/zip"))
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_HOST", "github.com");
        let ended = process::run_into(&mut gh, Stdio::from(file), LONGEST_DOWNLOAD)
            .map_err(|failure| no_program("gh", GH_SOURCE, &failure))?;
        // What gh says if it does not know who asks.
        const NOT_LOGGED_IN: i32 = 4;
        match ended.status.code() {
            Some(0) => Ok(()),
            Some(NOT_LOGGED_IN) => Err(online(
                "builds of the main branch are only given to GitHub users. Log in with \
                 `gh auth login` and try again",
            )),
            _ => Err(online(format!(
                "gh could not load the build: {}",
                last_line(&ended.errors)
            ))),
        }
    }

    fn json<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>, Error> {
        let Some(text) = self.ask(path, JSON)? else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| online(format!("GitHub gave an unexpected answer: {error}")))
    }

    /// `None` if GitHub does not know what is asked for.
    fn ask(&self, path: &str, accept: &str) -> Result<Option<String>, Error> {
        let address = format!("{}/repos/{REPOSITORY}/{path}", self.computer.api);
        self.answer(&mut self.curl(&address, accept), self.limit)
    }

    fn curl(&self, address: &str, accept: &str) -> Command {
        // Only an address for tests or of a mirror in the own network is not
        // encrypted.
        let protocols = if self.computer.api.starts_with("https://") {
            "=https"
        } else {
            "=http,https"
        };
        let mut curl = self.computer.command("curl");
        curl.args(["--silent", "--show-error", "--location"])
            .args(["--proto", protocols, "--proto-redir", protocols])
            .args(["--connect-timeout", "10", "--write-out", "\n%{http_code}"])
            .args(["--user-agent", "cam-recorder-install"])
            .args(["--header", &format!("Accept: {accept}")])
            .arg(address);
        curl
    }

    fn answer(&self, curl: &mut Command, limit: Duration) -> Result<Option<String>, Error> {
        let ended = process::run(curl, limit)
            .map_err(|failure| no_program("curl", "your distribution", &failure))?;
        let Finished {
            status,
            output,
            errors,
        } = ended;
        if !status.success() {
            return Err(online(format!(
                "GitHub cannot be reached: {}",
                last_line(&errors)
            )));
        }
        let (text, code) = output.rsplit_once('\n').unwrap_or(("", &output));
        match code {
            "200" => Ok(Some(text.to_owned())),
            "404" | "422" => Ok(None),
            "403" | "429" => Err(online(
                "GitHub answers no more questions from this network for now. Try again in an hour",
            )),
            _ => Err(online(format!("GitHub answered with the error {code}"))),
        }
    }
}

/// The name of the archive for this kind of computer, in a release as well as
/// among the results of the checks.
fn file_name() -> String {
    format!("cam-recorder-{OS}-{ARCH}.tar.gz")
}

fn is_commit(name: &str) -> bool {
    name.len() == 40 && is_lower_hex(name)
}

fn online(problem: impl Into<String>) -> Error {
    Error::Online(problem.into())
}

fn missing_program(name: &str, source: &str) -> Error {
    online(format!(
        "the program {name} is needed. Install it from {source}"
    ))
}

fn no_program(name: &str, source: &str, failure: &Failure) -> Error {
    online(match failure {
        Failure::Late => "GitHub did not answer in time".to_owned(),
        Failure::Start(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return missing_program(name, source);
        }
        Failure::Start(error) => format!("{name} does not start: {error}"),
    })
}

fn last_line(text: &str) -> &str {
    text.trim().lines().last().unwrap_or("it gave no reason")
}
