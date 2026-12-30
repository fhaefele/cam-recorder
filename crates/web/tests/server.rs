use cam_recorder_web::{Method, Request, Response, Server};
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
    let answer = answer_with(gate, held);
    thread::spawn(move || server.serve(answer));
    port
}

fn answer_with(
    gate: &Arc<Gate>,
    held: &Arc<()>,
) -> impl Fn(&Request) -> Response + Send + Sync + 'static {
    let (gate, held) = (Arc::clone(gate), Arc::clone(held));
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
    }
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

fn instance(port: u16) -> String {
    let response = answer(get(port, "/api/instance"));
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(head.contains("Content-Type: application/json\r\n"));
    assert!(!head.contains("X-Cam-Instance:"));
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let id = value["instance"].as_str().unwrap();
    assert!(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(value, serde_json::json!({ "instance": id }));
    id.into()
}

#[test]
fn only_requests_for_this_instance_reach_the_routes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server = Server::bind(0).unwrap();
    let port = server.port();
    let calls = Arc::new(AtomicUsize::new(0));
    let handled = Arc::clone(&calls);
    thread::spawn(move || {
        server.serve(move |request| {
            handled.fetch_add(1, Ordering::SeqCst);
            Response::json(&request.body.len())
        })
    });
    let current = instance(port);
    assert_eq!(instance(port), current);
    let other = instance(start(&Arc::default(), &Arc::default()));
    assert_ne!(other, current);

    let send_to = |route: &str, headers: &str, body: &str| {
        let request = format!("{route} HTTP/1.1\r\nHost: localhost:9000\r\n{headers}\r\n{body}");
        answer(send(port, &request))
    };
    let tuning = "POST /remote/api/tuning";
    let json = "Content-Type: application/json\r\nContent-Length: 2\r\n";
    let stale = format!("X-Cam-Instance: {other}\r\n");
    let bound = format!("X-Cam-Instance: {current}\r\n");
    for response in [
        send_to("GET /remote/", &stale, ""),
        send_to("GET /remote/api/instance", &stale, ""),
        send_to(tuning, &format!("{stale}{json}"), "{}"),
    ] {
        assert!(response.starts_with("HTTP/1.1 410 Gone\r\n"), "{response}");
        assert!(!response.contains("X-Cam-Instance:"));
    }
    let untagged = send_to(tuning, json, "{}");
    assert!(untagged.starts_with("HTTP/1.1 400 "));
    let direct = send_to("POST /api/tuning", &format!("{bound}{json}"), "{}");
    assert!(direct.starts_with("HTTP/1.1 400 "));
    let repeated = send_to(tuning, &format!("{bound}{bound}{json}"), "{}");
    assert!(repeated.starts_with("HTTP/1.1 400 "));
    assert!(!repeated.contains("X-Cam-Instance:"));
    assert!(send_to("POST /api/instance", "", "").starts_with("HTTP/1.1 405 "));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    for response in [
        send_to("GET /remote/api/instance", &bound, ""),
        send_to("GET /remote/", &bound, ""),
        send_to(tuning, &format!("{bound}{json}"), "{}"),
    ] {
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert_eq!(response.matches(&bound).count(), 1);
    }
    let direct = send_to("POST /api/tuning", json, "{}");
    assert!(direct.ends_with("\r\n\r\n2"));
    assert!(!direct.contains("X-Cam-Instance:"));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[cfg(unix)]
#[test]
fn a_live_connection_checks_the_route_and_instance_again_on_every_request() {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let server = Server::bind(0).unwrap();
    let port = server.port();
    let calls = Arc::new(AtomicUsize::new(0));
    let handled = calls.clone();
    let running = server
        .start(move |_| {
            handled.fetch_add(1, Ordering::SeqCst);
            Response::json(&true)
        })
        .unwrap();
    let id = instance(port);
    let live = format!(
        "GET /remote/api/live?client=a HTTP/1.1\r\nHost: localhost:{port}\r\n\
         X-Cam-Instance: {id}\r\nConnection: keep-alive\r\n\r\n"
    );

    for (second, status) in [
        (live.replace(&id, "different"), 410),
        (live.replace("/api/live", "/api/frame"), 400),
        (live.replace("HTTP/1.1", "HTTP/1.0"), 400),
        (
            live.replace("keep-alive", "keep-alive\r\nCookie: unused"),
            400,
        ),
        (
            format!("GET /api/live HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"),
            400,
        ),
        (
            format!(
                "POST /remote/api/tuning HTTP/1.1\r\nHost: localhost:{port}\r\n\
            X-Cam-Instance: {id}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
            400,
        ),
    ] {
        let mut reader = BufReader::new(send(port, &live));
        let mut header = String::new();
        while !header.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut header).unwrap(), 0);
        }
        assert!(header.starts_with("HTTP/1.1 200 "));
        assert!(header.contains("Connection: keep-alive\r\n"));
        assert!(header.contains(&format!("X-Cam-Instance: {id}\r\n")));
        let mut body = [0; 4];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"true");
        let mut stream = reader.into_inner();
        stream.write_all(second.as_bytes()).unwrap();
        let reply = answer(stream);
        assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
        assert!(reply.contains("Connection: close\r\n"));
        assert_eq!(calls.swap(0, Ordering::SeqCst), 1);
    }
    assert!(running.stop(Duration::from_secs(1)));
}

#[test]
fn answers_carry_their_status_length_and_protection() {
    let port = start(&Arc::default(), &Arc::default());
    let text = answer(send(
        port,
        "POST /x?a=%C3%A5 HTTP/1.1\r\nHost: 127.0.0.1:1\r\nOrigin: http://127.0.0.1:1\r\n\r\n",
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

#[cfg(unix)]
#[test]
fn a_server_stops_in_time_whatever_its_connections_do() {
    let held = Arc::new(());
    let server = Server::bind(0).unwrap();
    let port = server.port();
    let running = server.start(answer_with(&Arc::default(), &held)).unwrap();
    assert!(answer(get(port, "/other")).starts_with("HTTP/1.1 404 "));
    let _silent = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _unfinished = send(port, "GET / HTTP/1.1\r\n");
    let _stalled = get(port, "/large");
    let end = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&held) < 3 {
        assert!(Instant::now() < end, "the answer is on its way");
        thread::sleep(Duration::from_millis(5));
    }

    let start = Instant::now();
    assert!(running.stop(Duration::from_millis(200)));
    assert!(start.elapsed() >= Duration::from_millis(200));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(Arc::strong_count(&held), 1, "nothing keeps the answer");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    assert!(Server::bind(port).is_ok(), "the port is free");
}

#[cfg(unix)]
#[test]
fn an_answer_on_its_way_arrives_before_the_server_stops() {
    let gate = Arc::new(Gate::default());
    let server = Server::bind(0).unwrap();
    let port = server.port();
    let running = server.start(answer_with(&gate, &Arc::default())).unwrap();
    let waiting = get(port, "/wait");
    // Connections are accepted in their order, so the first one is in work.
    answer(get(port, "/other"));
    let opening = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        *gate.open.lock().unwrap() = true;
        gate.opened.notify_all();
    });
    assert!(running.stop(Duration::from_secs(20)));
    assert!(answer(waiting).ends_with("done"));
    opening.join().unwrap();
}

#[cfg(unix)]
#[test]
fn a_request_without_an_end_does_not_hold_up_the_stop() {
    let gate = Arc::new(Gate::default());
    let server = Server::bind(0).unwrap();
    let port = server.port();
    let running = server.start(answer_with(&gate, &Arc::default())).unwrap();
    let _waiting = get(port, "/wait");
    answer(get(port, "/other"));
    let start = Instant::now();
    assert!(!running.stop(Duration::from_millis(50)));
    assert!(start.elapsed() < Duration::from_secs(2));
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

#[cfg(unix)]
#[test]
fn tuning_reads_the_exact_body_and_gives_up_on_an_incomplete_one() {
    let server = Server::bind(0).unwrap();
    let port = server.port();
    let running = server.start(|r| Response::json(&r.body.len())).unwrap();
    let head = "POST /api/tuning HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 32768\r\n\r\n{";
    let mut stream = send(port, head);
    stream.write_all(&[b' '; 32766]).unwrap();
    stream.write_all(b"}").unwrap();
    assert!(answer(stream).ends_with("\r\n\r\n32768"));
    assert!(answer(send(port, head)).is_empty());
    assert!(running.stop(Duration::from_secs(2)));
}
