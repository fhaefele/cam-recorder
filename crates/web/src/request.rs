use crate::access;
use std::{
    io::{self, ErrorKind, Read},
    net::TcpStream,
    time::{Duration, Instant},
};

const MAX_HEAD_BYTES: usize = 16 << 10;
const MAX_TARGET_BYTES: usize = 4096;
const MAX_HEADERS: usize = 64;
// Live edits use up to five control fields and five view fields.
const MAX_FIELDS: usize = 10;
/// For the whole request, so that one byte at a time does not keep a connection.
const READ_TIME: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    /// Not supported by any route.
    Other,
}

/// One HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// As sent. Nothing in it is decoded.
    pub path: String,
    pub query: Query,
    /// Only POST /api/tuning can carry JSON. The route checks its contents.
    pub body: Vec<u8>,
}

/// The decoded fields after the `?`. No name occurs twice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query(Vec<(String, String)>);

impl Query {
    pub fn get(&self, name: &str) -> Option<&str> {
        let field = self.0.iter().find(|(field, _)| field == name);
        field.map(|(_, value)| value.as_str())
    }

    fn parse(text: &str) -> Option<Self> {
        let mut query = Self::default();
        for field in text.split('&').filter(|field| !field.is_empty()) {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            let (name, value) = (decode(name)?, decode(value)?);
            if query.get(&name).is_some() || query.0.len() == MAX_FIELDS {
                return None;
            }
            query.0.push((name, value));
        }
        Some(query)
    }
}

impl<'a> FromIterator<(&'a str, &'a str)> for Query {
    fn from_iter<T: IntoIterator<Item = (&'a str, &'a str)>>(fields: T) -> Self {
        let fields = fields.into_iter();
        Self(
            fields
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }
}

fn decode(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut decoded = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            byte => byte,
        });
    }
    String::from_utf8(decoded).ok()
}

/// Why a request is not answered by its route.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// There is nobody to tell, or nobody who waits for an answer.
    Silent,
    Status(u16, &'static str),
}

const MALFORMED: Refusal = Refusal::Status(400, "malformed request");
const TOO_LONG: Refusal = Refusal::Status(431, "request is too long");

/// Transport details stay out of the application's request.
pub(crate) struct Incoming {
    pub request: Request,
    pub bound: bool,
    pub live_stream: bool,
    size: usize,
}

pub(crate) fn read(
    stream: &TcpStream,
    instance: &str,
    live_only: bool,
) -> Result<Incoming, Refusal> {
    let end = Instant::now() + READ_TIME;
    let mut head = Vec::new();
    loop {
        let mut block = [0; 4096];
        let count = read_before(stream, &mut block, end)?;
        head.extend_from_slice(&block[..count]);
        if let Some(mut incoming) = parse_for(&head, instance)? {
            // A second request must match the same narrow protocol before
            // we even wait for a body, let alone dispatch a command.
            if live_only && !incoming.live_stream {
                return Err(MALFORMED);
            }
            let body = &mut incoming.request.body;
            let mut used = body.len();
            body.resize(incoming.size, 0);
            while used < body.len() {
                used += read_before(stream, &mut body[used..], end)?;
            }
            return Ok(incoming);
        }
    }
}

fn read_before(mut stream: &TcpStream, block: &mut [u8], end: Instant) -> Result<usize, Refusal> {
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        // A timeout of zero would mean to wait without end.
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            return Err(Refusal::Silent);
        }
        match stream.read(block) {
            Ok(0) => return Err(Refusal::Silent),
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(Refusal::Silent),
        }
    }
}

/// The complete head, any body bytes already read and the expected body size.
fn parse_for(head: &[u8], instance: &str) -> Result<Option<Incoming>, Refusal> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers);
    let status = parsed.parse(head).map_err(|error| match error {
        httparse::Error::TooManyHeaders => TOO_LONG,
        _ => MALFORMED,
    })?;
    // Older servers ignore the instance header. A separate path keeps
    // forwarded commands out of their routes if one reuses this port.
    let target = parsed.path.unwrap_or_default();
    let forwarded = target
        .strip_prefix("/remote")
        .filter(|path| path.starts_with('/'));
    let target = forwarded.unwrap_or(target);
    if target.len() > MAX_TARGET_BYTES {
        return Err(Refusal::Status(414, "address is too long"));
    }
    let length = match status {
        httparse::Status::Complete(length) => length,
        httparse::Status::Partial => head.len(),
    };
    if length > MAX_HEAD_BYTES {
        return Err(TOO_LONG);
    }
    if status.is_partial() {
        return Ok(None);
    }
    let header = |name: &str| -> Result<Option<&str>, Refusal> {
        let mut values = parsed.headers.iter();
        let mut values = values
            .by_ref()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let value = values.next().map(|header| header.value);
        if values.next().is_some() {
            return Err(MALFORMED);
        }
        let text = value.map(|value| std::str::from_utf8(value).map_err(|_| MALFORMED));
        text.transpose()
    };
    let host = header("host")?.ok_or(MALFORMED)?;
    // A cross-site GET can arrive without Origin. A person who follows a link in a chat or in
    // a terminal of the browser comes from another site too, but opens a page of ours.
    let is =
        |value: Option<&str>, name| value.is_some_and(|value| value.eq_ignore_ascii_case(name));
    let opens_page = parsed.method == Some("GET")
        && is(header("sec-fetch-dest")?, "document")
        && !target.starts_with("/api/");
    // Another port on this machine is same-site, but a different origin.
    let site = header("sec-fetch-site")?;
    let foreign = is(site, "cross-site") || is(site, "same-site");
    if (foreign && !opens_page) || !access::is_allowed(host, header("origin")?) {
        return Err(Refusal::Status(
            403,
            "only pages from this machine may use the viewer",
        ));
    }
    let expected = header("x-cam-instance")?;
    if expected.is_some_and(|expected| expected != instance) {
        return Err(Refusal::Status(410, "the viewer instance changed"));
    }
    if expected.is_some() != forwarded.is_some() {
        return Err(MALFORMED);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let size = header("content-length")?.unwrap_or("0");
    let refused = Refusal::Status(413, "request body not allowed");
    if header("transfer-encoding")?.is_some() {
        return Err(refused);
    }
    let (body, size) = if parsed.method == Some("POST") && target == "/api/tuning" {
        let content = header("content-type")?.ok_or(MALFORMED)?;
        if !(content.eq_ignore_ascii_case("application/json")
            || content.eq_ignore_ascii_case("application/json; charset=utf-8"))
            || header("content-encoding")?.is_some()
            || !size.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(MALFORMED);
        }
        let size = size.parse::<usize>().map_err(|_| MALFORMED)?;
        if size > 32 << 10 {
            return Err(Refusal::Status(413, "tuning command is too long"));
        }
        let body = &head[length..];
        if size == 0 || body.len() > size {
            return Err(MALFORMED);
        }
        (body.to_vec(), size)
    } else if size == "0" {
        (Vec::new(), 0)
    } else {
        return Err(refused);
    };
    // Only the stream's explicit HTTP/1.1 request may keep a worker.
    // The gateway sends no credentials, no body and no pipelined requests.
    let live_stream = expected.is_some()
        && parsed.version == Some(1)
        && parsed.method == Some("GET")
        && path == "/api/live"
        && is(header("connection")?, "keep-alive");
    if live_stream
        && (length != head.len()
            || !parsed.headers.iter().all(|h| {
                ["host", "x-cam-instance", "connection", "content-length"]
                    .iter()
                    .any(|name| h.name.eq_ignore_ascii_case(name))
            }))
    {
        return Err(MALFORMED);
    }
    Ok(Some(Incoming {
        request: Request {
            body,
            method: match parsed.method {
                Some("GET") => Method::Get,
                Some("POST") => Method::Post,
                _ => Method::Other,
            },
            path: path.to_owned(),
            query: Query::parse(query).ok_or(Refusal::Status(400, "malformed address"))?,
        },
        bound: expected.is_some(),
        live_stream,
        size,
    }))
}

/// Closing a connection with unread data can discard the answer on its way.
pub(crate) fn discard_rest(mut stream: &TcpStream) -> io::Result<()> {
    stream.shutdown(std::net::Shutdown::Write)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut block = [0; 4096];
    for _ in 0..16 {
        if stream.read(&mut block)? == 0 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(head: &[u8]) -> Result<Option<(Request, usize)>, Refusal> {
        Ok(parse_for(head, "ca12")?.map(|head| (head.request, head.size)))
    }

    fn get(target: &str, headers: &str) -> Result<Option<(Request, usize)>, Refusal> {
        let head = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:80\r\n{headers}\r\n");
        parse(head.as_bytes())
    }

    fn status(result: Result<Option<(Request, usize)>, Refusal>) -> u16 {
        match result {
            Err(Refusal::Status(status, _)) => status,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_instance_must_match_once_and_never_grants_access() {
        let valid = "X-Cam-Instance: ca12\r\n";
        let (root, _) = get("/remote/", valid).unwrap().unwrap();
        assert_eq!(root.path, "/");
        assert_eq!(status(get("/", valid)), 400);
        assert_eq!(status(get("/remote/", "")), 400);
        assert_eq!(status(get("/remote-other/", valid)), 400);
        for value in ["", "CA12", "ca12, ca12", "ca13"] {
            let header = format!("X-Cam-Instance: {value}\r\n");
            assert_eq!(status(get("/remote/api/instance", &header)), 410);
        }
        let duplicate = format!("{valid}x-cam-instance: ca12\r\n");
        assert_eq!(status(get("/remote/", &duplicate)), 400);
        let foreign = format!("{valid}Origin: http://example.org\r\n");
        assert_eq!(status(get("/remote/api/instance", &foreign)), 403);
        let foreign = format!("{valid}Sec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: document\r\n");
        assert_eq!(status(get("/remote/api/instance", &foreign)), 403);
        let head = format!("GET /remote/api/instance HTTP/1.1\r\nHost: example.org\r\n{valid}\r\n");
        assert_eq!(status(parse(head.as_bytes())), 403);
    }

    #[test]
    fn only_a_single_bound_live_get_can_start_a_stream() {
        let request = "GET /remote/api/live HTTP/1.1\r\nHost: localhost\r\n\
            X-Cam-Instance: ca12\r\nConnection: keep-alive\r\n\r\n";
        let stream = |head: &str| {
            parse_for(head.as_bytes(), "ca12")
                .unwrap()
                .unwrap()
                .live_stream
        };
        assert!(stream(request));
        assert!(!stream(&request.replace("keep-alive", "close")));
        assert!(!stream(&request.replace("/api/live", "/api/frame")));
        assert!(!stream(
            "GET /api/live HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n"
        ));
        let pipelined = request.repeat(2);
        assert!(parse_for(pipelined.as_bytes(), "ca12").is_err());
    }

    #[test]
    fn an_instance_change_refuses_tuning_before_waiting_for_the_body() {
        let head =
            b"POST /remote/api/tuning HTTP/1.1\r\nHost: localhost\r\nX-Cam-Instance: ca13\r\n\
                     Content-Type: application/json\r\nContent-Length: 32768\r\n\r\n";
        assert_eq!(status(parse(head)), 410);
    }

    #[test]
    fn the_instance_prefix_is_removed_once_before_checking_the_route_and_size() {
        let header = "X-Cam-Instance: ca12\r\n";
        let path = "/remote/a?x=";
        let value = "b".repeat(MAX_TARGET_BYTES - path.len());
        let target = format!("/remote{path}{value}");
        let (request, _) = get(&target, header).unwrap().unwrap();
        assert_eq!(request.path, "/remote/a");
        assert_eq!(request.query.get("x"), Some(value.as_str()));
        assert_eq!(status(get(&format!("{target}b"), header)), 414);

        let post = |target, size| {
            let head = format!(
                "POST {target} HTTP/1.1\r\nHost: localhost\r\n{header}\
                Content-Type: application/json\r\nContent-Length: {size}\r\n\r\n"
            );
            parse(head.as_bytes())
        };
        let (request, size) = post("/remote/api/tuning", 32768).unwrap().unwrap();
        assert_eq!(request.path, "/api/tuning");
        assert_eq!(size, 32768);
        assert_eq!(status(post("/remote/api/tuning", 32769)), 413);
        assert_eq!(status(post("/remote/remote/api/tuning", 2)), 413);
        assert_eq!(status(post("/remote/api/tuning?field=1", 2)), 413);
    }

    #[test]
    fn fields_are_decoded_and_paths_are_not() {
        let request = get("/a%2Fb?name=%7B%22x%22%3A1%7D+%C3%A5&empty&last=1", "");
        let (request, _) = request.unwrap().unwrap();
        assert_eq!(request.method, Method::Get);
        assert_eq!(request.path, "/a%2Fb");
        assert_eq!(request.query.get("name"), Some("{\"x\":1} å"));
        assert_eq!(request.query.get("empty"), Some(""));
        assert_eq!(request.query.get("other"), None);
        assert!(get("/?a&b&c&d&e&f&g&h&i&j", "").unwrap().is_some());
        for query in ["a=%4", "a=%zz", "a=%ff", "a=1&a=2", "a&b&c&d&e&f&g&h&i&j&k"] {
            assert_eq!(status(get(&format!("/?{query}"), "")), 400, "{query}");
        }
    }

    #[test]
    fn cross_site_requests_are_refused_even_without_an_origin() {
        let path = "/api/live?client=a";
        for site in ["cross-site", "Cross-Site", "same-site"] {
            let header = format!("sec-fetch-site: {site}\r\n");
            assert_eq!(status(get(path, &header)), 403);
        }
        let repeated = "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Site: cross-site\r\n";
        assert_eq!(status(get(path, repeated)), 400);
        for site in ["same-origin", "none"] {
            let header = format!("Sec-Fetch-Site: {site}\r\n");
            assert!(get(path, &header).unwrap().is_some());
        }
    }

    #[test]
    fn a_link_on_another_site_opens_a_page_and_nothing_else() {
        let from = |path, to| {
            let header = format!("Sec-Fetch-Site: cross-site\r\nSec-Fetch-Dest: {to}\r\n");
            get(path, &header)
        };
        assert!(from("/", "document").unwrap().is_some());
        assert!(from("/?open=a", "Document").unwrap().is_some());
        assert_eq!(status(from("/api/live?client=a", "document")), 403);
        for part in ["iframe", "image", "script", "empty"] {
            assert_eq!(status(from("/", part)), 403, "{part}");
        }
        let foreign = "Origin: http://example.org\r\nSec-Fetch-Dest: document\r\n";
        assert_eq!(status(get("/", foreign)), 403);
    }

    #[test]
    fn requests_that_the_server_does_not_expect_are_refused() {
        assert_eq!(status(get("/", "Host: 127.0.0.1:80\r\n")), 400);
        assert_eq!(status(get("/", "Origin: http://example.org\r\n")), 403);
        assert_eq!(status(get("/", "Content-Length: 5\r\n")), 413);
        assert_eq!(status(get("/", "Transfer-Encoding: chunked\r\n")), 413);
        assert_eq!(status(get(&"/a".repeat(3000), "")), 414);
        assert_eq!(status(get("/", &"A: b\r\n".repeat(70))), 431);
        assert_eq!(status(parse(b"GET / HTTP/1.1\r\n\r\n")), 400);
        assert_eq!(status(parse(b"\x16\x03\x01\x02\x00\x01\x00")), 400);
        assert!(get("/", "Content-Length: 0\r\n").unwrap().is_some());
        assert_eq!(parse(b"GET / HTTP/1.1\r\nHost: 127").unwrap(), None);
    }

    #[test]
    fn only_tuning_accepts_a_bounded_json_body_after_access_checks() {
        let post = |target: &str, headers: &str| {
            let text = format!("POST {target} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
            parse(text.as_bytes())
        };
        let target = "/api/tuning";
        let valid = "Content-Type: application/json\r\nContent-Length: 32768\r\n";
        let (request, size) = post(target, valid).unwrap().unwrap();
        assert_eq!((request.body, size), (vec![], 32768));
        let head = format!("POST {target} HTTP/1.1\r\nHost: localhost\r\n{valid}\r\n{{}}");
        assert_eq!(parse(head.as_bytes()).unwrap().unwrap().0.body, b"{}");
        assert_eq!(status(post("/api/live", valid)), 413);
        assert_eq!(status(get(target, valid)), 413);
        for extra in ["Origin: http://example.org", "Sec-Fetch-Site: cross-site"] {
            assert_eq!(status(post(target, &format!("{extra}\r\n{valid}"))), 403);
        }
        for extra in [
            "Content-Length: 1",
            "Content-Type: text/plain",
            "Transfer-Encoding: chunked",
            "Content-Encoding: gzip",
        ] {
            assert!(post(target, &format!("{extra}\r\n{valid}")).is_err());
        }
        for length in ["0", "+1", "-1", "1, 1", "32769", "18446744073709551616"] {
            assert!(post(target, &valid.replace("32768", length)).is_err());
        }
        assert!(post(target, &valid.replace("application/json", "text/plain")).is_err());
        assert!(post(target, "").is_err());
    }

    /// It can arrive in one piece or in many.
    #[test]
    fn the_length_of_a_request_is_limited_whether_it_is_complete_or_not() {
        let without_value = "GET / HTTP/1.1\r\nHost: 127.0.0.1:80\r\nA: \r\n\r\n";
        let value = "a".repeat(MAX_HEAD_BYTES - without_value.len());
        assert!(get("/", &format!("A: {value}\r\n")).unwrap().is_some());
        let too_long = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:80\r\nA: {value}a\r\n\r\n");
        assert_eq!(too_long.len(), MAX_HEAD_BYTES + 1);
        assert_eq!(status(parse(too_long.as_bytes())), 431);
        assert_eq!(parse(&too_long.as_bytes()[..MAX_HEAD_BYTES]).unwrap(), None);
        let longer = too_long.replace("a\r", "aaaaaaaa\r");
        assert_eq!(status(parse(&longer.as_bytes()[..MAX_HEAD_BYTES + 1])), 431);
    }
}
