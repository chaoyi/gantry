//! Gantry holds the Docker socket, so a web page on another site must not
//! drive it. Browsers attach `Origin` to every POST and WebSocket handshake;
//! CORS keeps other sites from reading GET responses but stops neither of
//! those. A request with an `Origin` must therefore name this server.
//! Clients without one (curl, the test runner) are not browsers and pass.

use axum::extract::Request;
use axum::http::header::{HOST, ORIGIN, UPGRADE};
use axum::http::uri::Authority;
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::error::ApiError;

pub async fn same_origin(request: Request, next: Next) -> Response {
    if changes_state(&request) && !origin_allowed(&request) {
        return ApiError::new(StatusCode::FORBIDDEN, "cross-origin request refused")
            .into_response();
    }
    next.run(request).await
}

/// Anything but a plain read, and any WebSocket upgrade.
fn changes_state(request: &Request) -> bool {
    !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) || request.headers().contains_key(UPGRADE)
}

fn origin_allowed(request: &Request) -> bool {
    let Some(origin) = request.headers().get(ORIGIN) else {
        return true;
    };
    let host = match request.headers().get(HOST) {
        Some(host) => host.to_str().ok(),
        None => request.uri().authority().map(Authority::as_str),
    };
    match (origin.to_str(), host) {
        (Ok(origin), Some(host)) => same_authority(origin, host),
        _ => false,
    }
}

/// Whether `origin` (`scheme://host[:port]`) names the `host[:port]` the
/// request was sent to. An omitted port is the scheme's default; an opaque
/// origin such as `null` matches nothing.
fn same_authority(origin: &str, host: &str) -> bool {
    let Ok(origin) = origin.parse::<Uri>() else {
        return false;
    };
    let default_port = match origin.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return false,
    };
    let (Some(origin), Ok(host)) = (origin.authority(), host.parse::<Authority>()) else {
        return false;
    };
    origin.host().eq_ignore_ascii_case(host.host())
        && origin.port_u16().unwrap_or(default_port) == host.port_u16().unwrap_or(default_port)
}

#[cfg(test)]
mod tests {
    use super::same_authority;

    #[test]
    fn matches_the_request_host() {
        assert!(same_authority("http://localhost:9090", "localhost:9090"));
        assert!(same_authority("http://LocalHost:9090", "localhost:9090"));
        assert!(same_authority("http://gantry", "gantry:80"));
        assert!(same_authority("https://gantry.example", "gantry.example"));
        assert!(same_authority("http://[::1]:9090", "[::1]:9090"));
    }

    #[test]
    fn refuses_other_sites() {
        assert!(!same_authority("http://evil.example", "localhost:9090"));
        assert!(!same_authority("http://localhost:8080", "localhost:9090"));
        assert!(!same_authority("https://localhost", "localhost:80"));
        assert!(!same_authority("null", "localhost:9090"));
        assert!(!same_authority("file://", "localhost:9090"));
        assert!(!same_authority("http://localhost:9090", ""));
    }
}
