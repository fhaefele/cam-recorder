//! Which web pages may talk to the server.

/// A page of another site can send requests to this machine, and with a name of
/// its own that leads here it could even read the answers. Its requests carry
/// that name as `Host` or the site as `Origin`.
///
/// The port is not compared with the one of the server, because an SSH tunnel can
/// use another one.
pub(crate) fn is_allowed(host: &str, origin: Option<&str>) -> bool {
    let Some(address) = local_address(host) else {
        return false;
    };
    origin.is_none_or(|origin| {
        let site = origin.strip_prefix("http://");
        site.and_then(local_address) == Some(address)
    })
}

/// The name and effective port must both agree, even on loopback.
fn local_address(authority: &str) -> Option<(&'static str, u16)> {
    let names = ["127.0.0.1", "localhost", "[::1]"];
    let (name, port) = names.into_iter().find_map(|name| {
        let (start, port) = authority.split_at_checked(name.len())?;
        start.eq_ignore_ascii_case(name).then_some((name, port))
    })?;
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => Some(80),
        Some(digits) if digits.bytes().all(|byte| byte.is_ascii_digit()) => digits.parse().ok(),
        _ => None,
    }?;
    Some((name, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pages_from_this_machine_are_allowed() {
        for (host, origin) in [
            ("127.0.0.1:8765", None),
            ("localhost:9000", Some("http://localhost:9000")),
            ("LocalHost:9000", Some("http://localhost:9000")),
            ("[::1]:9000", Some("http://[::1]:9000")),
            ("127.0.0.1", Some("http://127.0.0.1:80")),
        ] {
            assert!(is_allowed(host, origin), "{host} {origin:?}");
        }
        for (host, origin) in [
            ("", None),
            ("localhost:9000", Some("http://127.0.0.1:9000")),
            ("127.0.0.1", Some("http://localhost")),
            ("example.org:8765", None),
            ("127.0.0.1.example.org", None),
            ("localhost.:80", None),
            ("127.0.0.1:", None),
            ("127.0.0.1:+80", None),
            ("127.0.0.1:99999", None),
            ("user@127.0.0.1:8765", None),
            ("127.0.0.1:8765", Some("null")),
            ("127.0.0.1:8765", Some("http://example.org:8765")),
            ("127.0.0.1:8765", Some("http://127.0.0.1:3000")),
            ("127.0.0.1:8765", Some("https://127.0.0.1:8765")),
        ] {
            assert!(!is_allowed(host, origin), "{host} {origin:?}");
        }
    }
}
