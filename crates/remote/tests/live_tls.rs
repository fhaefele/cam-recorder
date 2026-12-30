//! Exercise the real gateway and Live page on loopback with two simulated cameras.
//!
//! On Linux put OpenSSL 3 and NSS certutil (libnss3-tools on Ubuntu) on PATH.
//! Set CAM_RECORDER_TEST_BROWSER to a Chromium executable if needed, then run
//!
//! ```text
//! cargo test --locked -p cam-recorder-remote --test live_tls -- --ignored
//! ```
//!
//! The test creates a one-day CA and trusts it only in temporary browser homes.
//! It needs neither system trust changes nor a configured recorder.

#![cfg(target_os = "linux")]

#[path = "../../playback/tests/player/chromium.rs"]
#[allow(dead_code, reason = "only the browser operations used by Live")]
mod chromium;
#[path = "../../preview/examples/simulation/mod.rs"]
mod simulation;

use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Ending, Outcome, Preview, Started};
use chromium::Chromium;
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader},
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

fn run(dir: &Path, tool: &str, args: &[&str]) {
    let output = Command::new(tool)
        .current_dir(dir)
        .env("HOME", dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot run {tool}: {e}"));
    assert!(
        output.status.success(),
        "{tool}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn certificates(dir: &Path) {
    // All keys and codes stay under this private temporary directory.
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let openssl = |args: &str| run(dir, "openssl", &args.split_whitespace().collect::<Vec<_>>());
    openssl(
        "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -days 1
        -subj /CN=Live-test-root -addext basicConstraints=critical,CA:TRUE,pathlen:0
        -addext keyUsage=critical,keyCertSign,cRLSign -out ca.pem -keyout ca.key",
    );
    openssl(
        "req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc
        -subj /CN=localhost -out server.csr -keyout server.key",
    );
    fs::write(
        dir.join("server.ext"),
        "basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1\n",
    )
    .unwrap();
    openssl(
        "x509 -req -in server.csr -CA ca.pem -CAkey ca.key -set_serial 2
        -days 1 -extfile server.ext -out server.pem",
    );
    for role in ["viewer", "operator"] {
        openssl(&format!("rand -hex -out {role} 32"));
        fs::set_permissions(dir.join(role), fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn browser(dir: &Path, name: &str, trust: bool) -> Chromium {
    let home = dir.join(name);
    fs::create_dir(&home).unwrap();
    if trust {
        // Chromium has used both locations. They share this test's NSS database.
        fs::create_dir_all(home.join(".pki/nssdb")).unwrap();
        fs::create_dir_all(home.join(".local/share")).unwrap();
        symlink("../../.pki", home.join(".local/share/pki")).unwrap();
        run(
            &home,
            "certutil",
            &["-N", "-d", "sql:.pki/nssdb", "--empty-password"],
        );
        run(
            &home,
            "certutil",
            &[
                "-A",
                "-d",
                "sql:.pki/nssdb",
                "-t",
                "C,,",
                "-n",
                "Live-test-root",
                "-i",
                "../ca.pem",
            ],
        );
    }
    Chromium::start_with(|command| {
        command
            .env("HOME", &home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .args(["--disable-background-networking", "--no-proxy-server"]);
    })
}

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn gateway(dir: &Path, local: &str) -> (Gateway, String) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("https://{address}/");
    let mut command = Command::new(env!("CARGO_BIN_EXE_cam-recorder-remote"));
    command
        .current_dir(dir)
        .args([
            "--local-port",
            local,
            "--listen",
            &address.to_string(),
            "--name",
            "127.0.0.1",
            "--certificate",
            "server.pem",
            "--key",
            "server.key",
            "--viewer-code",
            "viewer",
            "--operator-code",
            "operator",
        ])
        .stdout(Stdio::piped());
    drop(listener);
    let mut gateway = Gateway(command.spawn().unwrap());
    let stdout = gateway.0.stdout.take().unwrap();
    let (send, ready) = mpsc::channel();
    thread::spawn(move || {
        let _ = send.send(BufReader::new(stdout).lines().next());
    });
    let announced = ready.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(
        announced.expect("gateway exited").unwrap(),
        format!("Remote viewer: {url}")
    );
    (gateway, url)
}

// Observe complete binary groups on the real socket. Updating a canvas alone
// would also pass if the page fell back to ordinary HTTPS polling.
const OBSERVE: &str = r#"
window.groups = 0;
window.latest = 0;
window.WebSocket = class extends WebSocket {
  constructor(...args) {
    super(...args);
    if (this.url !== 'wss://' + location.host + '/api/stream') return;
    window.stream = this;
    this.addEventListener('message', ({data}) => {
      const length = new DataView(data).getUint32(0);
      const header = JSON.parse(new TextDecoder().decode(new Uint8Array(data, 4, length)));
      if (header.state?.is_over && header.number === null && 4 + length === data.byteLength) {
        window.finalStatus = header.state.outcome;
      }
      if (header.number > latest && header.cameras.length === 2 &&
          header.parts.reduce((n, size) => n + size, 4 + length) === data.byteLength) {
        window.latest = header.number;
        window.groups++;
      }
    });
  }
};
"#;

fn login(dir: &Path, url: &str, role: &str) -> Chromium {
    let mut tab = browser(dir, &format!("{role}-home"), true);
    tab.prepare(OBSERVE);
    tab.open(url);
    tab.wait_for("window.isSecureContext && document.querySelector('#code') !== null");
    tab.click("#code");
    let code = fs::read_to_string(dir.join(role)).unwrap();
    tab.call("Input.insertText", json!({"text":code.trim()}));
    tab.click("button[type=submit]");
    tab.wait_for(&format!(
        "document.documentElement.dataset.remote === '{role}'"
    ));
    tab.wait_for("window.groups >= 5");
    assert_eq!(
        tab.run("fetch('/api/state', {credentials: 'omit'}).then(r => r.status)"),
        401
    );
    assert_eq!(tab.run("fetch('/api/state').then(r => r.status)"), 200);
    check_images(&mut tab);
    tab
}

fn further_groups(tab: &mut Chromium) {
    let count = tab.run("window.groups").as_u64().unwrap();
    tab.wait_for(&format!("window.groups >= {}", count + 5));
    check_images(tab);
}

fn check_images(tab: &mut Chromium) {
    tab.wait_for(
        r#"(() => {
      const cards = [...document.querySelectorAll('.card:not([data-stale])')];
      return cards.length === 2 && cards.every((card, i) => {
        const image = card.querySelector('canvas');
        if (!image || image.hidden) return false;
        const pixel = image.getContext('2d').getImageData(0, 0, 1, 1).data[0];
        return Math.abs(pixel - [40, 170][i]) <= 2;
      });
    })()"#,
    );
}

#[test]
#[ignore = "needs Chromium, OpenSSL 3 and NSS certutil"]
fn two_trusted_browsers_receive_live_groups_and_reconnect() {
    let work = tempfile::tempdir().unwrap();
    let dir = work.path();
    certificates(dir);
    let settings = simulation::settings(
        &[(1, 64, 48, 0), (2, 64, 48, 0)],
        PixelFormat::Mono8,
        60,
        "port = 0",
    );
    let recordings = dir.join("recordings");
    fs::create_dir(&recordings).unwrap();
    let Started {
        preview,
        mut feed,
        reporter: _reporter,
    } = Preview::start(&settings, &recordings).unwrap_or_else(|e| panic!("{}", e.message));
    let local = preview
        .url()
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .unwrap();
    let (_gateway, url) = gateway(dir, local);

    // Check that the browser really enforces certificate verification.
    let mut fresh = browser(dir, "untrusted", false);
    let navigation = fresh.call("Page.navigate", json!({"url":url}));
    assert_eq!(navigation["errorText"], "net::ERR_CERT_AUTHORITY_INVALID");
    drop(fresh);

    thread::scope(|scope| {
        let (stop, ending) = mpsc::channel::<()>();
        scope.spawn(move || {
            let source = simulation::Cameras::new(&settings, 4);
            while ending.recv_timeout(Duration::from_millis(17)) == Err(RecvTimeoutError::Timeout) {
                let images = source
                    .group(|camera, _, _| {
                        if camera == CameraName::Camera1 {
                            40
                        } else {
                            170
                        }
                    })
                    .unwrap();
                feed.offer(&images);
            }
        });
        let mut viewer = login(dir, &url, "viewer");
        let mut operator = login(dir, &url, "operator");
        further_groups(&mut viewer);
        viewer.run("window.previous = stream; stream.close(); 0");
        further_groups(&mut operator);
        viewer.wait_for("stream !== previous && stream.readyState === WebSocket.OPEN");
        further_groups(&mut viewer);
        // The last update may be the only copy of the recording outcome.
        // A new HTTP request after shutdown cannot recover it.
        assert!(preview.stop(Some(Outcome {
            ending: Ending::PublicationFailed("test destination unavailable".into()),
            summary: Default::default(),
        })));
        drop(stop);
        for page in [&mut viewer, &mut operator] {
            page.wait_for("window.finalStatus?.is_failure === true");
            page.wait_for(
                "document.querySelector('#status[data-problem]')?.textContent.includes('Publication failed') &&
                 document.querySelector('#status').textContent.includes('test destination unavailable')",
            );
        }
    });
}
