use cam_recorder_web::{Method, Response, Server};
use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const LARGE_BYTES: usize = 40 << 20;

/// Blocks requests for `/wait` until it is opened, and counts large answers that
/// are not finished.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
}

fn start(gate: &Arc<Gate>, held: &Arc<()>) -> u16 {
    let server = Server::bind(0).unwrap();
    let port = server.port();
    assert_eq!(server.url(), format!("http://127.0.0.1:{port}/"));
    let (gate, held) = (Arc::clone(gate), Arc::clone(held));
    thread::spawn(move || {
        server.serve(
            move |request| match (request.method, request.path.as_str()) {
                (Method::Get, "/wait") => {
                    let mut open = gate.open.lock().unwrap();
                    while !*open {
                        open = gate.opened.wait(open).unwrap();
                    }
                    Response::new("text/plain", vec![b"done".to_vec().into()])
                }
                (Method::Get, "/large") => {
                    let body = vec![vec![7; LARGE_BYTES].into()];
                    Response::new("application/octet-stream", body).holding(Arc::clone(&held))
                }
                (Method::Get, "/panic") => panic!("expected by a test"),
                (Method::Post, _) => Response::json(&request.query.get("a")),
                _ => Response::error(404, "nothing here"),
            },
        )
    });
    port
}

fn send(port: u16, request: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let timeout = Some(Duration::from_secs(20));
    stream.set_read_timeout(timeout).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream
}

fn answer(mut stream: TcpStream) -> String {
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    text
}

fn get(port: u16, path: &str) -> TcpStream {
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n");
    send(port, &request)
}

#[test]
fn answers_carry_their_status_length_and_protection() {
    let port = start(&Arc::default(), &Arc::default());
    let text = answer(send(
        port,
        "POST /x?a=%C3%A5 HTTP/1.1\r\nHost: 127.0.0.1:1\r\nOrigin: http://localhost:1\r\n\r\n",
    ));
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.contains("Content-Length: 4\r\n"));
    assert!(text.contains("frame-ancestors 'none'"));
    assert!(text.contains("nosniff"));
    assert!(text.ends_with("\r\n\r\n\"å\""));

    let text = answer(get(port, "/other"));
    assert!(text.starts_with("HTTP/1.1 404 "));
    assert!(text.ends_with("{\"error\":\"nothing here\"}"));

    assert!(answer(get(port, "/panic")).starts_with("HTTP/1.1 500 "));

    let text = answer(send(
        port,
        "GET /large HTTP/1.1\r\nHost: example.org\r\n\r\n",
    ));
    assert!(text.starts_with("HTTP/1.1 403 "));
}

#[test]
fn a_refused_body_does_not_swallow_the_answer() {
    let port = start(&Arc::default(), &Arc::default());
    let mut request =
        format!("POST / HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Length: 30000\r\n\r\n");
    request.push_str(&"x".repeat(30_000));
    assert!(answer(send(port, &request)).starts_with("HTTP/1.1 413 "));
}

#[test]
fn too_many_connections_are_refused_and_the_others_go_on() {
    let gate = Arc::new(Gate::default());
    let port = start(&gate, &Arc::default());
    let waiting: Vec<_> = (0..32).map(|_| get(port, "/wait")).collect();
    // Connections are accepted in their order, so this one is the 33rd.
    let refused = answer(TcpStream::connect(("127.0.0.1", port)).unwrap());
    assert!(refused.starts_with("HTTP/1.1 503 "), "{refused}");

    *gate.open.lock().unwrap() = true;
    gate.opened.notify_all();
    for stream in waiting {
        assert!(answer(stream).ends_with("done"));
    }
    let end = Instant::now() + Duration::from_secs(10);
    while !answer(get(port, "/other")).starts_with("HTTP/1.1 404 ") {
        assert!(Instant::now() < end, "no connection became free");
    }
}

#[test]
fn a_browser_that_stops_reading_or_leaves_frees_what_its_answer_holds() {
    let held = Arc::new(());
    let port = start(&Arc::default(), &held);
    let stalled = get(port, "/large");
    let mut slow = get(port, "/large");
    thread::spawn(move || {
        while slow.read(&mut [0; 4096]).is_ok_and(|count| count > 0) {
            thread::sleep(Duration::from_millis(20));
        }
    });
    let left = get(port, "/large");
    let wait_for = |count: usize, what: &str| {
        let end = Instant::now() + Duration::from_secs(30);
        while Arc::strong_count(&held) != count {
            assert!(Instant::now() < end, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    // This test, the server and the answers.
    wait_for(5, "all answers are on their way");
    drop(left);
    wait_for(4, "the browser left");
    // Meanwhile others are served.
    assert!(answer(get(port, "/other")).starts_with("HTTP/1.1 404 "));
    wait_for(2, "browsers that do not read, or hardly");
    drop(stalled);

    let mut whole = Vec::new();
    get(port, "/large").read_to_end(&mut whole).unwrap();
    let body = whole.iter().rev().take_while(|&&byte| byte == 7).count();
    assert_eq!(body, LARGE_BYTES);
}

#[test]
fn a_request_that_never_ends_loses_its_connection() {
    let port = start(&Arc::default(), &Arc::default());
    let mut stream = send(port, "GET / HTTP/1.1\r\n");
    let start = Instant::now();
    let mut written = Ok(());
    while written.is_ok() && start.elapsed() < Duration::from_secs(15) {
        thread::sleep(Duration::from_millis(300));
        written = stream.write_all(b"A");
    }
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// The end arrives together with the byte that is too much.
#[test]
fn a_long_request_is_refused_wherever_it_is_split() {
    let port = start(&Arc::default(), &Arc::default());
    let value = "a".repeat(16 << 10);
    let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nA: {value}\r\n\r\n");
    for split in [100, 16 << 10, request.len() - 1] {
        let (first, rest) = request.split_at(split);
        let mut stream = send(port, first);
        thread::sleep(Duration::from_millis(50));
        // The answer can be on its way already.
        let _ = stream.write_all(rest.as_bytes());
        let answer = answer(stream);
        assert!(answer.starts_with("HTTP/1.1 431 "), "{split}: {answer}");
    }
}
