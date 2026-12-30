//! Controls a Chromium without a window through its debugging pipe.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

/// The path of a browser, if it is not one of the usual names.
const VARIABLE: &str = "CAM_RECORDER_TEST_BROWSER";
const NAMES: [&str; 4] = [
    "google-chrome",
    "chromium",
    "chromium-browser",
    "chrome-headless-shell",
];
const PATIENCE: Duration = Duration::from_secs(20);

/// One window of a browser that ends with the test.
pub struct Chromium {
    process: Child,
    commands: ChildStdin,
    messages: Receiver<Value>,
    session: Option<String>,
    last_id: u64,
    _profile: tempfile::TempDir,
}

impl Chromium {
    pub fn start() -> Self {
        Self::start_with(|_| {})
    }

    /// Keep a test browser's environment private to its own process.
    pub fn start_with(configure: impl FnOnce(&mut Command)) -> Self {
        let profile = tempfile::tempdir().unwrap();
        // The browser expects the pipes as files 3 and 4.
        let script = r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null 2>&1"#;
        let mut browser = Command::new("sh");
        browser
            .args(["-c", script])
            .arg(find_browser())
            .args(["--headless", "--remote-debugging-pipe", "--no-first-run"])
            // Only pages of this test are opened, and not every system allows it.
            .arg("--no-sandbox")
            .arg(format!("--user-data-dir={}", profile.path().display()));
        configure(&mut browser);
        let mut process = browser
            .arg("about:blank")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let commands = process.stdin.take().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (send, messages) = channel();
        thread::spawn(move || {
            for message in output.split(0).map_while(Result::ok) {
                let message = serde_json::from_slice(&message).unwrap();
                if send.send(message).is_err() {
                    return;
                }
            }
        });
        let mut browser = Self {
            process,
            commands,
            messages,
            session: None,
            last_id: 0,
            _profile: profile,
        };
        let page = browser.call("Target.createTarget", json!({ "url": "about:blank" }));
        let page = json!({ "targetId": page["targetId"], "flatten": true });
        let session = browser.call("Target.attachToTarget", page);
        browser.session = Some(session["sessionId"].as_str().unwrap().into());
        browser.call("Page.enable", json!({}));
        browser.call("Runtime.enable", json!({}));
        browser.resize(1200, 800);
        browser
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.resize_scaled(width, height, 1.0);
    }

    /// `scale` pixels of the screen for one of the page, as after zooming.
    pub fn resize_scaled(&mut self, width: u32, height: u32, scale: f64) {
        let size = json!({
            "width": width, "height": height, "deviceScaleFactor": scale, "mobile": false,
        });
        self.call("Emulation.setDeviceMetricsOverride", size);
    }

    /// Runs a script in every page before the scripts of the page itself.
    pub fn prepare(&mut self, script: &str) {
        let source = json!({ "source": script });
        self.call("Page.addScriptToEvaluateOnNewDocument", source);
    }

    /// Returns when the page has started.
    pub fn open(&mut self, url: &str) {
        self.call("Page.navigate", json!({ "url": url }));
        self.wait_for("document.readyState === 'complete' && !document.querySelector('#startup')");
    }

    pub fn reload(&mut self) {
        self.run("window.isOld = true");
        self.call("Page.reload", json!({}));
        self.wait_for("!window.isOld && document.body && !document.querySelector('#startup')");
    }

    /// The value of an expression, after it was awaited.
    pub fn run(&mut self, expression: &str) -> Value {
        let result = self.evaluate(expression);
        assert!(
            result["exceptionDetails"].is_null(),
            "{expression}: {result}"
        );
        result["result"]["value"].clone()
    }

    fn evaluate(&mut self, expression: &str) -> Value {
        let source = json!({
            "expression": expression, "awaitPromise": true, "returnByValue": true,
        });
        self.call("Runtime.evaluate", source)
    }

    #[track_caller]
    pub fn wait_for(&mut self, condition: &str) {
        let start = Instant::now();
        // A page that is just being replaced can fail.
        while self.evaluate(condition)["result"]["value"] != true {
            if start.elapsed() > PATIENCE {
                let text = self.run("document.body.innerText");
                panic!("waited in vain for {condition}\n{text}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Clicks with the mouse, so only on something that can be seen.
    pub fn click(&mut self, selector: &str) {
        let place = self.run(&format!(
            "(() => {{ const element = document.querySelector({selector:?}); \
             const box = element.getBoundingClientRect(); \
             const [x, y] = [box.x + box.width / 2, box.y + box.height / 2]; \
             return [x, y, element.contains(document.elementFromPoint(x, y))]; }})()"
        ));
        assert_eq!(place[2], true, "{selector} is covered");
        self.mouse("mousePressed", &place);
        self.mouse("mouseReleased", &place);
    }

    pub fn drag(&mut self, from: [f64; 2], to: [f64; 2]) {
        self.mouse("mousePressed", &json!(from));
        self.mouse("mouseMoved", &json!(to));
        self.mouse("mouseReleased", &json!(to));
    }

    fn mouse(&mut self, kind: &str, place: &Value) {
        let event = json!({
            "type": kind, "x": place[0], "y": place[1],
            "button": "left", "buttons": 1, "clickCount": 1,
        });
        self.call("Input.dispatchMouseEvent", event);
    }

    pub fn press(&mut self, key: &str) {
        self.press_with(key, false);
    }

    pub fn press_with(&mut self, key: &str, shift: bool) {
        let (code, number) = match key {
            " " => ("Space", 32),
            "Enter" => ("Enter", 13),
            "Escape" => ("Escape", 27),
            "ArrowLeft" => ("ArrowLeft", 37),
            "ArrowRight" => ("ArrowRight", 39),
            "a" => ("KeyA", 65),
            "d" => ("KeyD", 68),
            "s" => ("KeyS", 83),
            "w" => ("KeyW", 87),
            _ => panic!("the number of {key} is not known here"),
        };
        for kind in ["keyDown", "keyUp"] {
            let mut event = json!({
                "type": kind, "key": key, "code": code,
                "windowsVirtualKeyCode": number, "modifiers": u8::from(shift) * 8,
            });
            if key == " " && kind == "keyDown" {
                event["text"] = " ".into();
            }
            self.call("Input.dispatchKeyEvent", event);
        }
    }

    pub(super) fn call(&mut self, method: &str, parameters: Value) -> Value {
        self.last_id += 1;
        let mut command = json!({ "id": self.last_id, "method": method, "params": parameters });
        if let Some(session) = &self.session {
            command["sessionId"] = session.as_str().into();
        }
        write!(self.commands, "{command}\0").unwrap();
        self.commands.flush().unwrap();
        loop {
            let message = self.messages.recv_timeout(PATIENCE);
            let mut message = message.unwrap_or_else(|_| panic!("no answer to {method}"));
            let is_failure = message["method"] == "Runtime.exceptionThrown";
            assert!(!is_failure, "a script of the page failed: {message}");
            if message["id"] == self.last_id {
                assert!(message["error"].is_null(), "{method}: {message}");
                return message["result"].take();
            }
        }
    }
}

impl Drop for Chromium {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn find_browser() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os(VARIABLE) {
        return path.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let candidates =
        std::env::split_paths(&path).flat_map(|directory| NAMES.map(|name| directory.join(name)));
    let found = candidates.into_iter().find(|candidate| candidate.is_file());
    found.unwrap_or_else(|| panic!("no Chromium found, name one in {VARIABLE}"))
}
