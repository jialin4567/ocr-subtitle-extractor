//! MCP 传输层鉴权与安全头校验。
//!
//! 严格按序执行：query 凭证拦截 → `Origin` → `Host` → `Authorization` →
//! `MCP-Protocol-Version`。所有拒绝消息均为静态通用文本，绝不回显客户端
//! 携带的 Token 或内部错误细节。

use std::net::{IpAddr, SocketAddr};

use axum::http::{header, HeaderMap, StatusCode};
use sha2::{Digest, Sha256};

use super::McpAuthSnapshot;

/// 鉴权拒绝结果；`message` 永远为静态通用文本，不携带请求内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRejection {
    pub status: StatusCode,
    pub message: &'static str,
    pub www_authenticate: bool,
}

impl AuthRejection {
    fn bad_request() -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: "bad request",
            www_authenticate: false,
        }
    }

    fn forbidden() -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: "forbidden",
            www_authenticate: false,
        }
    }

    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "unauthorized",
            www_authenticate: true,
        }
    }
}

/// 常量时间字节比较。
///
/// 先分别计算固定 32 字节 SHA-256 摘要，再对等长摘要逐字节异或累积，避免
/// 比较阶段按输入长度或前缀提前返回造成时序侧信道；空 Token 由调用方拒绝。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let a_digest = Sha256::digest(a);
    let b_digest = Sha256::digest(b);
    let mut diff: u8 = 0;
    for (left, right) in a_digest.iter().zip(b_digest.iter()) {
        diff |= std::hint::black_box(*left ^ *right);
    }
    std::hint::black_box(diff) == 0
}

/// 按当前监听地址生成默认 `Host` 白名单。
///
/// 环回绑定（`127.0.0.1` / `::1` 等）兼容三种本机 Host 写法；指定网卡 IP
/// 绑定仅允许该 IP 与端口的组合。
pub fn default_allowed_hosts(bind_addr: SocketAddr) -> Vec<String> {
    let port = bind_addr.port();
    if bind_addr.ip().is_loopback() {
        let mut hosts = vec![
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ];
        let exact = match bind_addr.ip() {
            IpAddr::V4(ip) => format!("{ip}:{port}"),
            IpAddr::V6(ip) => format!("[{ip}]:{port}"),
        };
        if !hosts.contains(&exact) {
            hosts.push(exact);
        }
        hosts
    } else {
        match bind_addr.ip() {
            IpAddr::V4(ip) => vec![format!("{ip}:{port}")],
            IpAddr::V6(ip) => vec![format!("[{ip}]:{port}")],
        }
    }
}

/// 按固定顺序校验 `/mcp` 请求的传输层安全与鉴权。
pub fn authorize_mcp_request(
    headers: &HeaderMap,
    query: Option<&str>,
    snapshot: &McpAuthSnapshot,
) -> Result<(), AuthRejection> {
    // 1. 禁止在 URL query string 中传递任何凭证（忽略大小写，并解码百分号编码）。
    if let Some(query) = query {
        if query_contains_credential(query) {
            return Err(AuthRejection::bad_request());
        }
    }

    // 2. Origin：缺省放行（非浏览器客户端）；存在则必须在白名单中（默认空拒绝）。
    if let Some(origin_value) = headers.get(header::ORIGIN) {
        let origin = origin_value
            .to_str()
            .map_err(|_| AuthRejection::forbidden())?;
        if !origin_allowed(origin, &snapshot.allowed_origins) {
            return Err(AuthRejection::forbidden());
        }
    }

    // 3. Host：必须存在且 ASCII 忽略大小写匹配白名单之一。
    let host_value = headers
        .get(header::HOST)
        .ok_or_else(AuthRejection::forbidden)?;
    let host = host_value
        .to_str()
        .map_err(|_| AuthRejection::forbidden())?;
    if !host_allowed(host, &snapshot.allowed_hosts) {
        return Err(AuthRejection::forbidden());
    }

    // 4. Authorization：必须是 Bearer <token>，Token 非空且常量时间相等。
    let authorization = headers
        .get(header::AUTHORIZATION)
        .ok_or_else(AuthRejection::unauthorized)?;
    let authorization = authorization
        .to_str()
        .map_err(|_| AuthRejection::unauthorized())?;
    let (scheme, presented) = authorization
        .trim()
        .split_once(|c: char| c.is_ascii_whitespace())
        .ok_or_else(AuthRejection::unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AuthRejection::unauthorized());
    }
    let presented = presented.trim();
    if snapshot.token.is_empty()
        || !constant_time_eq(presented.as_bytes(), snapshot.token.as_bytes())
    {
        return Err(AuthRejection::unauthorized());
    }

    // 5. MCP-Protocol-Version：缺省放行；存在时仅支持当前与上一版协议。
    if let Some(version_value) = headers.get("mcp-protocol-version") {
        let version = version_value
            .to_str()
            .map_err(|_| AuthRejection::bad_request())?;
        if version != "2025-06-18" && version != "2025-03-26" {
            return Err(AuthRejection::bad_request());
        }
    }

    Ok(())
}

fn query_contains_credential(query: &str) -> bool {
    let query = query.strip_prefix('?').unwrap_or(query);
    for pair in query.split(['&', ';']) {
        if pair.is_empty() {
            continue;
        }
        let raw_key = pair.split_once('=').map_or(pair, |(key, _)| key);
        let decoded = percent_decode(raw_key);
        let key = decoded.trim();
        if key.eq_ignore_ascii_case("token")
            || key.eq_ignore_ascii_case("access_token")
            || key.eq_ignore_ascii_case("api_key")
        {
            return true;
        }
    }
    false
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                    continue;
                }
                decoded.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn origin_allowed(origin: &str, allowed_origins: &[String]) -> bool {
    let origin = origin.trim().trim_end_matches('/');
    if origin.is_empty() {
        return false;
    }
    allowed_origins.iter().any(|allowed| {
        let allowed = allowed.trim().trim_end_matches('/');
        !allowed.is_empty() && origin.eq_ignore_ascii_case(allowed)
    })
}

fn host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    allowed_hosts.iter().any(|allowed| {
        let allowed = allowed.trim();
        !allowed.is_empty() && host.eq_ignore_ascii_case(allowed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn snapshot() -> McpAuthSnapshot {
        McpAuthSnapshot::new(
            "correct-horse-battery-staple",
            super::super::McpAccessMode::ReadOnly,
            vec!["127.0.0.1:37421".into(), "localhost:37421".into()],
            vec!["https://allowed.example".into()],
        )
    }

    fn valid_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:37421"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer correct-horse-battery-staple"),
        );
        headers
    }

    #[test]
    fn constant_time_eq_matches_standard_semantics() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"token-value", b"token-value"));
        assert!(!constant_time_eq(b"token-value", b"token-valuf"));
        assert!(!constant_time_eq(b"token-value", b"token"));
        assert!(!constant_time_eq(b"token", b"token-value"));
        assert!(!constant_time_eq(b"abc", b"xbc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
    }

    #[test]
    fn default_allowed_hosts_loopback_and_interface() {
        let loopback = "127.0.0.1:40000".parse::<SocketAddr>().unwrap();
        assert_eq!(
            default_allowed_hosts(loopback),
            vec![
                "127.0.0.1:40000".to_string(),
                "localhost:40000".to_string(),
                "[::1]:40000".to_string(),
            ]
        );
        let nics = "192.168.1.20:40000".parse::<SocketAddr>().unwrap();
        assert_eq!(default_allowed_hosts(nics), vec!["192.168.1.20:40000"]);
    }

    #[test]
    fn default_allowed_hosts_includes_exact_loopback_address_and_rejects_unknown_host() {
        let bind_addr = "127.0.0.2:37421".parse::<SocketAddr>().unwrap();
        let hosts = default_allowed_hosts(bind_addr);
        assert!(
            hosts.contains(&"127.0.0.2:37421".to_string()),
            "hosts={hosts:?}"
        );

        let snapshot = McpAuthSnapshot::new(
            "correct-horse-battery-staple",
            super::super::McpAccessMode::ReadOnly,
            hosts,
            Vec::new(),
        );
        let mut headers = valid_headers();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.2:37421"));
        assert_eq!(authorize_mcp_request(&headers, None, &snapshot), Ok(()));

        headers.insert(header::HOST, HeaderValue::from_static("evil.example:37421"));
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn valid_request_passes() {
        assert_eq!(
            authorize_mcp_request(&valid_headers(), None, &snapshot()),
            Ok(())
        );
    }

    #[test]
    fn missing_or_wrong_token_is_unauthorized() {
        let snapshot = snapshot();
        let mut headers = valid_headers();
        headers.remove(header::AUTHORIZATION);
        let rejection = authorize_mcp_request(&headers, None, &snapshot).unwrap_err();
        assert_eq!(rejection.status, StatusCode::UNAUTHORIZED);
        assert!(rejection.www_authenticate);

        let mut headers = valid_headers();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        let rejection = authorize_mcp_request(&headers, None, &snapshot).unwrap_err();
        assert_eq!(rejection.status, StatusCode::UNAUTHORIZED);

        let mut headers = valid_headers();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );

        let empty = McpAuthSnapshot::new(
            "",
            super::super::McpAccessMode::ReadOnly,
            vec!["127.0.0.1:37421".into()],
            Vec::new(),
        );
        let mut headers = valid_headers();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(
            authorize_mcp_request(&headers, None, &empty)
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let mut headers = valid_headers();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer correct-horse-battery-staple"),
        );
        assert_eq!(authorize_mcp_request(&headers, None, &snapshot()), Ok(()));
    }

    #[test]
    fn query_credentials_are_rejected_case_insensitively() {
        let headers = valid_headers();
        let snapshot = snapshot();
        for query in [
            "token=x",
            "access_token=x",
            "API_KEY=x",
            "TOKEN=",
            "a=1&Token=x",
            "?token=x",
            "%74oken=x",
        ] {
            let rejection = authorize_mcp_request(&headers, Some(query), &snapshot).unwrap_err();
            assert_eq!(
                rejection.status,
                StatusCode::BAD_REQUEST,
                "query should be rejected: {query}"
            );
        }
        assert_eq!(
            authorize_mcp_request(&headers, Some("foo=bar&baz=qux"), &snapshot),
            Ok(())
        );
    }

    #[test]
    fn origin_and_host_validation() {
        let snapshot = snapshot();
        let mut headers = valid_headers();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://allowed.example"),
        );
        assert_eq!(authorize_mcp_request(&headers, None, &snapshot), Ok(()));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );

        let mut headers = valid_headers();
        headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );

        let mut headers = valid_headers();
        headers.insert(header::HOST, HeaderValue::from_static("evil.example:37421"));
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );

        let mut headers = valid_headers();
        headers.remove(header::HOST);
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn protocol_version_header_validation() {
        let snapshot = snapshot();
        for version in ["2025-06-18", "2025-03-26"] {
            let mut headers = valid_headers();
            headers.insert(
                "mcp-protocol-version",
                HeaderValue::from_str(version).unwrap(),
            );
            assert_eq!(authorize_mcp_request(&headers, None, &snapshot), Ok(()));
        }
        let mut headers = valid_headers();
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2024-11-05"),
        );
        assert_eq!(
            authorize_mcp_request(&headers, None, &snapshot)
                .unwrap_err()
                .status,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn validation_order_query_before_origin_and_auth() {
        let snapshot = snapshot();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        // 缺少 Host 与 Authorization，但 query 凭证必须最先返回 400。
        let rejection = authorize_mcp_request(&headers, Some("token=abc"), &snapshot).unwrap_err();
        assert_eq!(rejection.status, StatusCode::BAD_REQUEST);
    }
}
