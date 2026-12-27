//! A web server that answers like GitHub.

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    thread,
};

use super::*;

type Answers = Arc<Mutex<BTreeMap<String, (u16, Vec<u8>)>>>;

pub(super) struct Server {
    pub address: String,
    answers: Answers,
    asked: Arc<Mutex<Vec<String>>>,
}

pub(super) const REPOSITORY: &str = "/repos/fhaefele/cam-recorder";

impl Server {
    /// It ends with the process of the tests.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let answers = Answers::default();
        let asked = Arc::new(Mutex::new(Vec::new()));
        thread::spawn({
            let (answers, asked) = (answers.clone(), asked.clone());
            move || {
                for stream in listener.incoming() {
                    answer(stream.unwrap(), &answers, &asked);
                }
            }
        });
        Self {
            address,
            answers,
            asked,
        }
    }

    /// Sets the answer to a path of the repository. Until then it is unknown.
    pub fn set(&self, path: &str, status: u16, content: impl Into<Vec<u8>>) {
        let path = format!("{REPOSITORY}/{path}");
        let answer = (status, content.into());
        self.answers.lock().unwrap().insert(path, answer);
    }

    /// The paths that were asked for since the last call.
    pub fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

/// Without the numbers of the pages, which no test depends on.
fn path_of(request: &str) -> String {
    let path = request.split(' ').nth(1).unwrap();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let commit = query
        .split('&')
        .find_map(|part| part.strip_prefix("head_sha="));
    match commit {
        Some(commit) => format!("{path}?{commit}"),
        None => path.to_owned(),
    }
}

fn answer(mut stream: TcpStream, answers: &Answers, asked: &Mutex<Vec<String>>) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let path = path_of(&lines.next().unwrap().unwrap());
    while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
    let known = answers.lock().unwrap().get(&path).cloned();
    asked.lock().unwrap().push(path);
    let (status, content) = known.unwrap_or((404, b"{}".to_vec()));
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content.len()
    );
    // The other side may have given up.
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&content);
}
