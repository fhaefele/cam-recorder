use super::*;
use axum::body::Body;

const HOST: &str = "recorder.example:8443";
const ORIGIN: &str = "https://recorder.example:8443";

fn gateway() -> Access {
    Access::new(HOST.into(), "a".repeat(64), Some("b".repeat(64))).unwrap()
}

fn request(method: Method, path: &str, cookie: &str) -> Request {
    let mut request = Request::new(Body::empty());
    *request.uri_mut() = path.parse().unwrap();
    let headers = request.headers_mut();
    headers.insert(header::HOST, HOST.parse().unwrap());
    if method == Method::POST || path == STREAM {
        headers.insert(header::ORIGIN, ORIGIN.parse().unwrap());
    }
    if !cookie.is_empty() {
        headers.insert(header::COOKIE, cookie.parse().unwrap());
    }
    *request.method_mut() = method;
    request
}

fn submit(path: &str, code: &str) -> Request {
    let mut request = request(Method::POST, path, "");
    request
        .headers_mut()
        .insert(header::CONTENT_TYPE, FORM.parse().unwrap());
    *request.body_mut() = Body::from(format!("code={code}"));
    request
}

async fn signed_in(access: &Access, code: &str, page: &str) -> String {
    let path = if page == "/" {
        "/login"
    } else {
        "/login/player"
    };
    let mut login = submit(path, code);
    login
        .headers_mut()
        .insert(header::HOST, access.authority.parse().unwrap());
    login.headers_mut().insert(
        header::ORIGIN,
        format!("https://{}", access.authority).parse().unwrap(),
    );
    let response = access.authorize(&mut login).await.unwrap_err();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let headers = response.headers();
    assert_eq!(headers[header::LOCATION], page);
    let cookie = &headers[header::SET_COOKIE];
    assert!(cookie.is_sensitive());
    let cookie = cookie.to_str().unwrap();
    assert!(cookie.starts_with("__Host-cam-recorder-"));
    assert!(cookie.ends_with("; Path=/; Secure; HttpOnly; SameSite=Strict"));
    assert!(!cookie.contains(code));
    cookie.split_once(';').unwrap().0.to_owned()
}

#[tokio::test]
async fn live_and_player_on_the_same_host_keep_separate_logins() {
    let live = gateway();
    let player = Access::new("recorder.example".into(), "c".repeat(64), None).unwrap();
    let operator = signed_in(&live, &"b".repeat(64), "/").await;
    let viewer = signed_in(&player, &"c".repeat(64), "/").await;
    assert!(operator.starts_with("__Host-cam-recorder-8443="));
    assert!(viewer.starts_with("__Host-cam-recorder-443="));
    let both = format!("{operator}; {viewer}");
    for (access, role) in [(&live, Role::Operator), (&player, Role::Viewer)] {
        let mut visit = request(Method::GET, "/", &both);
        visit
            .headers_mut()
            .insert(header::HOST, access.authority.parse().unwrap());
        assert_eq!(access.authorize(&mut visit).await.unwrap(), role);
        assert!(!visit.headers().contains_key(header::COOKIE));
    }
}

#[tokio::test]
async fn landing_pages_use_a_local_form_and_keep_the_destination() {
    let access = gateway();
    for (page, action) in [("/", "/login"), ("/player", "/login/player")] {
        let mut open = request(Method::GET, page, "");
        let response = access.authorize(&mut open).await.unwrap_err();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::REFERRER_POLICY], "same-origin");
        assert!(
            headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("form-action 'self'")
        );
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert!(html.contains(&format!(r#"method="post" action="{action}""#)));
        assert!(!html.contains("<script"));
        let cookie = signed_in(&access, &"a".repeat(64), page).await;
        let mut visit = request(Method::GET, page, &cookie);
        assert_eq!(access.authorize(&mut visit).await.unwrap(), Role::Viewer);
        assert!(!visit.headers().contains_key(header::COOKIE));
    }
}

#[tokio::test]
async fn logins_are_private_and_bound_to_one_gateway_run() {
    let code = "a".repeat(64);
    assert!(Access::new(HOST.into(), code.clone(), Some(code.clone())).is_err());
    for bad in ["a".repeat(63), "A".repeat(64), "z".repeat(64)] {
        assert!(Access::new(HOST.into(), bad, None).is_err());
    }
    let access = Access::new(HOST.into(), code.clone(), None).unwrap();
    for mut rejected in [
        submit("/login", &"b".repeat(64)),
        submit("/login", &format!("{code}&code={code}")),
        submit("/login?code=example", &code),
    ] {
        let response = access.authorize(&mut rejected).await.unwrap_err();
        assert!(response.status().is_client_error());
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    let cookie = signed_in(&access, &code, "/").await;
    assert_ne!(cookie, signed_in(&access, &code, "/").await);
    let mut state = request(Method::GET, "/api/state", &cookie);
    assert_eq!(
        gateway().authorize(&mut state).await.unwrap_err().status(),
        StatusCode::UNAUTHORIZED
    );
    let mut duplicate = request(Method::GET, "/api/state", &format!("{cookie}; {cookie}"));
    assert_eq!(
        access.authorize(&mut duplicate).await.unwrap_err().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn only_the_operator_can_request_changes_and_neither_role_changes_player_selection() {
    let access = gateway();
    for (code, role) in [("a", Role::Viewer), ("b", Role::Operator)] {
        let cookie = signed_in(&access, &code.repeat(64), "/").await;
        let asset = "/assets/0123456789abcdef0123456789abcdef/live/main.js";
        let mut unsigned = request(Method::GET, asset, "");
        assert_eq!(
            access.authorize(&mut unsigned).await.unwrap_err().status(),
            StatusCode::UNAUTHORIZED
        );
        let mut post = request(Method::POST, asset, &cookie);
        assert!(access.authorize(&mut post).await.is_err());
        for path in [
            asset,
            "/api/state",
            "/api/live?client=test",
            STREAM,
            "/api/collection",
            "/api/recording",
            "/api/publication",
            "/api/frame",
            "/live/main.js",
            "/player/main.js",
            "/shared/view.js",
        ] {
            let mut get = request(Method::GET, path, &cookie);
            assert_eq!(access.authorize(&mut get).await.unwrap(), role);
        }
        for path in [
            "/api/display",
            "/api/bandwidth",
            "/api/focus",
            "/api/viewport",
            "/api/tuning",
        ] {
            let mut post = request(Method::POST, path, &cookie);
            assert_eq!(
                access.authorize(&mut post).await.is_ok(),
                role == Role::Operator
            );
        }
        for path in ["/api/tuning", "/api/tuning/tuned-session.toml"] {
            let mut get = request(Method::GET, path, &cookie);
            assert_eq!(
                access.authorize(&mut get).await.is_ok(),
                role == Role::Operator
            );
        }
        for path in [
            "/api/selection",
            "/api/new",
            "/live/new.js",
            "/assets/0123456789abcdef0123456789abcdef/player",
            "/assets/0123456789abcdef0123456789abcdef/api/live",
            "/assets/0123456789abcdef0123456789abcdef/live/new.js",
        ] {
            for method in [Method::GET, Method::POST] {
                let mut other = request(method, path, &cookie);
                assert!(access.authorize(&mut other).await.is_err());
            }
        }
    }
}

#[tokio::test]
async fn require_one_configured_host_and_same_origin_including_sign_in_and_streaming() {
    let access = gateway();
    let cookie = signed_in(&access, &"b".repeat(64), "/").await;
    for mut protected in [
        submit("/login", &"a".repeat(64)),
        request(Method::POST, "/api/tuning", &cookie),
        request(Method::GET, STREAM, &cookie),
    ] {
        protected.headers_mut().remove(header::ORIGIN);
        assert_eq!(
            access.authorize(&mut protected).await.unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
    }
    let mut visit = request(Method::GET, "/api/state", &cookie);
    for origin in [
        "null",
        "http://recorder.example:8443",
        "https://recorder.example",
        "https://other.example:8443",
        "https://recorder.example:8443:443",
    ] {
        visit
            .headers_mut()
            .insert(header::ORIGIN, origin.parse().unwrap());
        assert!(!access.same_origin(&visit));
    }
    visit
        .headers_mut()
        .append(header::ORIGIN, ORIGIN.parse().unwrap());
    assert!(!access.same_origin(&visit));
    visit.headers_mut().remove(header::ORIGIN);
    visit
        .headers_mut()
        .insert("sec-fetch-site", "same-site".parse().unwrap());
    assert!(!access.same_origin(&visit));
    visit.headers_mut().remove("sec-fetch-site");
    visit
        .headers_mut()
        .append(header::HOST, HOST.parse().unwrap());
    assert!(!access.same_origin(&visit));
    visit
        .headers_mut()
        .insert(header::HOST, "other.example:8443".parse().unwrap());
    assert!(!access.same_origin(&visit));
}

#[tokio::test]
async fn default_https_port_may_be_omitted_and_viewers_see_unavailable_settings() {
    let access = Access::new("recorder.example:443".into(), "c".repeat(64), None).unwrap();
    let mut visit = request(Method::GET, "/api/tuning", "");
    let headers = visit.headers_mut();
    headers.insert(header::HOST, "recorder.example".parse().unwrap());
    headers.insert(header::ORIGIN, "https://recorder.example".parse().unwrap());
    let cookie = access.viewer.issue(&access.cookie_prefix).unwrap();
    let pair = cookie.to_str().unwrap().split_once(';').unwrap().0;
    headers.insert(header::COOKIE, pair.parse().unwrap());
    let response = access.authorize(&mut visit).await.unwrap_err();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // The Settings panel reads the error as JSON before checking the status.
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
}
