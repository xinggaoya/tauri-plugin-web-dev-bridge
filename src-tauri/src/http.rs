//! 纯 HTTP 解析与响应格式化（**无 IO**）。
//!
//! 之所以自己手写而不引入 web 框架：这个服务只在本机 dev 场景使用，
//! 协议面极小（四个路由 + CORS 预检），少一个依赖就少一份升级与审计负担。
//!
//! 本模块只做纯函数，把协议细节（请求行、头、体边界、CORS 响应头）
//! 全部钉在单元测试里；`server.rs` 只负责 IO 与路由。

/// 请求头上限（64 KiB）。
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;

/// 请求体上限（8 MiB）。
pub(crate) const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// 跨域预检允许的请求头。
///
/// 浏览器侧的 shim 会带 `Content-Type: application/json` 与 `X-Bridge-Token`，
/// 两者都不是 CORS 简单请求头，因此必须显式允许，否则每次调用都会先发一次预检。
pub(crate) const ALLOW_HEADERS: &str = "Content-Type, X-Bridge-Token";

/// 跨域允许的方法。
pub(crate) const ALLOW_METHODS: &str = "GET, POST, OPTIONS";

/// 解析出来的 HTTP 请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpRequest {
    /// 请求方法（大写）。
    pub method: String,
    /// 请求路径（不含查询串）。
    pub path: String,
    /// 查询串（不含 `?`）。
    pub query: String,
    /// HTTP 版本（如 `HTTP/1.1`）。
    ///
    /// HTTP/1.0 没有持久连接：服务端必须回 `Connection: close` 并关掉连接。
    pub version: String,
    /// 请求头（保持原始大小写，允许重名）。
    pub headers: Vec<(String, String)>,
    /// 请求体。
    pub body: Vec<u8>,
}

/// 请求解析失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HttpError {
    /// 缓冲区里还没有完整的请求，需要继续读。
    Incomplete,
    /// 请求头超过上限。
    HeaderTooLarge,
    /// 请求体超过上限。
    BodyTooLarge,
    /// 请求语法错误。
    Malformed(String),
    /// 缺少 `Content-Length`，或使用了不支持的传输编码。
    LengthRequired,
}

/// 解析一个完整的 HTTP 请求。
///
/// `buffer` 必须已经包含**完整的头**与**已到齐的体**；
/// 否则返回 [`HttpError::Incomplete`]，由调用方继续读。
///
/// 服务端用的是 [`split_request`]（它额外给出占用字节数，支持 keep-alive），
/// 这个函数是同一套语义的简单入口。
#[allow(dead_code)]
pub(crate) fn parse_request(buffer: &[u8]) -> Result<HttpRequest, HttpError> {
    split_request(buffer).map(|(request, _)| request)
}

/// 解析一个完整的 HTTP 请求，并返回它在 `buffer` 里占用的字节数。
///
/// 返回占用字节数是为了支持 keep-alive：同一连接上的下一个请求
/// 可能已经在缓冲区里了，不能把它丢掉。
pub(crate) fn split_request(buffer: &[u8]) -> Result<(HttpRequest, usize), HttpError> {
    let Some(header_end) = find_header_end(buffer) else {
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpError::HeaderTooLarge);
        }
        return Err(HttpError::Incomplete);
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(HttpError::HeaderTooLarge);
    }

    let head = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| HttpError::Malformed("请求头不是合法的 UTF-8".to_string()))?;

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if method.is_empty() || target.is_empty() || !version.starts_with("HTTP/") {
        return Err(HttpError::Malformed(format!("非法请求行: {request_line}")));
    }
    let method = method.to_ascii_uppercase();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target.to_string(), String::new()),
    };

    let version = version.to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(HttpError::Malformed(format!("非法请求头: {line}")));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(HttpError::Malformed("请求头缺少键名".to_string()));
        }
        headers.push((key.to_string(), value.trim().to_string()));
    }

    // chunked 请求体不支持：它没有 `Content-Length`，无法确定边界。
    if headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
    }) {
        return Err(HttpError::LengthRequired);
    }

    // 重名的 `Content-Length` 一律拒绝（**哪怕两个值相同**）：
    // 不同实现可能取第一个也可能取最后一个，请求边界因此变得有歧义（请求走私）。
    let content_lengths: Vec<&str> = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.as_str())
        .collect();
    if content_lengths.len() > 1 {
        return Err(HttpError::Malformed(
            "重复的 Content-Length 请求头".to_string(),
        ));
    }

    let content_length = match content_lengths.first() {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| HttpError::Malformed(format!("非法 Content-Length: {raw}")))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(HttpError::BodyTooLarge);
    }

    let body_start = header_end + 4;
    if content_length > 0 {
        if buffer.len() < body_start + content_length {
            return Err(HttpError::Incomplete);
        }
    } else if method == "POST" && buffer.len() > body_start {
        // 没有 `Content-Length` 却带了请求体：无法判断请求在哪里结束。
        return Err(HttpError::LengthRequired);
    }

    let body = buffer[body_start..body_start + content_length].to_vec();
    Ok((
        HttpRequest {
            method,
            path,
            query,
            version,
            headers,
            body,
        },
        body_start + content_length,
    ))
}

/// 找到请求头的结束位置（`\r\n\r\n` 的起始下标）。
pub(crate) fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 取请求头（大小写不敏感）；重名时取**第一个**。
pub(crate) fn header<'a>(request: &'a HttpRequest, name: &str) -> Option<&'a str> {
    header_values(request, name).into_iter().next()
}

/// 收集所有同名请求头（大小写不敏感）。
///
/// 重名的 `Host` 是 DNS rebinding 的常见载体，服务端必须逐个检查。
pub(crate) fn header_values<'a>(request: &'a HttpRequest, name: &str) -> Vec<&'a str> {
    request
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect()
}

/// 跨域相关配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CorsConfig {
    /// 允许的来源（`*` 表示不限制）。
    pub allow_origin: String,
    /// 预检允许的请求头。
    pub allow_headers: &'static str,
}

impl CorsConfig {
    /// 用配置的 `allow_origin` 构造。
    pub(crate) fn new(allow_origin: impl Into<String>) -> Self {
        Self {
            allow_origin: allow_origin.into(),
            allow_headers: ALLOW_HEADERS,
        }
    }
}

/// HTTP 状态码 → 原因短语。
pub(crate) fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// 构造一个完整的响应头（含 CORS 与缓存策略）。
///
/// `Cache-Control: no-store` 与 `Vary: Origin` 是协议契约的硬性要求：
/// 前者避免浏览器把带鉴权信息的响应缓存下来，后者避免代理把某个来源的
/// 响应喂给另一个来源。
pub(crate) fn response_head(
    status: u16,
    content_type: &str,
    content_length: usize,
    cors: &CorsConfig,
    keep_alive: bool,
) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {content_length}\r\n\
         Access-Control-Allow-Origin: {origin}\r\n\
         Access-Control-Allow-Methods: {methods}\r\n\
         Access-Control-Allow-Headers: {allow_headers}\r\n\
         Vary: Origin\r\n\
         Cache-Control: no-store\r\n\
         Connection: {connection}\r\n\r\n",
        reason = status_reason(status),
        origin = cors.allow_origin,
        methods = ALLOW_METHODS,
        allow_headers = cors.allow_headers,
        connection = if keep_alive { "keep-alive" } else { "close" },
    )
}

/// 构造 CORS 预检响应头。
///
/// 必须带 `Access-Control-Max-Age`：否则浏览器会把预检结果当作不可缓存，
/// 导致**每一次** IPC 调用都先发一次 OPTIONS。
///
/// 204 **不得**带 `Content-Length`（RFC 9110 §15.3.5 / §8.6：
/// 1xx 与 204 响应没有内容体，服务器 MUST NOT 发送 `Content-Length`）。
pub(crate) fn preflight_head(cors: &CorsConfig) -> String {
    format!(
        "HTTP/1.1 204 No Content\r\n\
         Access-Control-Allow-Origin: {origin}\r\n\
         Access-Control-Allow-Methods: {methods}\r\n\
         Access-Control-Allow-Headers: {allow_headers}\r\n\
         Access-Control-Max-Age: 86400\r\n\
         Vary: Origin\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        origin = cors.allow_origin,
        methods = ALLOW_METHODS,
        allow_headers = cors.allow_headers,
    )
}

/// 构造 SSE 响应头。
///
/// SSE 用 chunked 传输（长度未知），且不能被代理缓存或改写，
/// 因此 `Cache-Control` 与普通响应不同。
pub(crate) fn sse_head(cors: &CorsConfig) -> String {
    format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-transform\r\n\
         Connection: close\r\n\
         Transfer-Encoding: chunked\r\n\
         Access-Control-Allow-Origin: {origin}\r\n\
         Access-Control-Allow-Methods: {methods}\r\n\
         Access-Control-Allow-Headers: {allow_headers}\r\n\
         Vary: Origin\r\n\r\n",
        origin = cors.allow_origin,
        methods = ALLOW_METHODS,
        allow_headers = cors.allow_headers,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        find_header_end, header, header_values, parse_request, preflight_head, response_head,
        sse_head, CorsConfig, HttpError, MAX_BODY_BYTES, MAX_HEADER_BYTES,
    };

    fn cors() -> CorsConfig {
        CorsConfig::new("*")
    }

    #[test]
    fn parses_request_line_headers_and_body() {
        let raw = "POST /invoke HTTP/1.1\r\n\
                   Host: 127.0.0.1:6222\r\n\
                   Content-Type: application/json\r\n\
                   Content-Length: 14\r\n\r\n\
                   {\"cmd\":\"ping\"}";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/invoke");
        assert_eq!(request.query, "");
        assert_eq!(request.body, b"{\"cmd\":\"ping\"}");
        assert_eq!(header(&request, "content-type"), Some("application/json"));
        assert_eq!(header(&request, "Host"), Some("127.0.0.1:6222"));
    }

    #[test]
    fn splits_query_string_from_path() {
        let raw = "GET /events?client=abc&since=7 HTTP/1.1\r\nHost: x\r\n\r\n";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.path, "/events");
        assert_eq!(request.query, "client=abc&since=7");
    }

    #[test]
    fn keeps_the_request_version() {
        let raw = "GET /health HTTP/1.0\r\nHost: x\r\n\r\n";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.version, "HTTP/1.0");

        let raw = "GET /health HTTP/1.1\r\nHost: x\r\n\r\n";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.version, "HTTP/1.1");
    }

    #[test]
    fn keeps_duplicate_headers_and_lookup_is_case_insensitive() {
        let raw = "GET /health HTTP/1.1\r\nX-Test: one\r\nx-test: two\r\n\r\n";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.headers.len(), 2);
        assert_eq!(header(&request, "X-TEST"), Some("one"));
        let values: Vec<&str> = header_values(&request, "x-test");
        assert_eq!(values, vec!["one", "two"]);
    }

    #[test]
    fn accepts_body_exactly_matching_content_length() {
        let raw = "POST /invoke HTTP/1.1\r\nContent-Length: 2\r\n\r\nab";
        let request = parse_request(raw.as_bytes()).expect("解析成功");
        assert_eq!(request.body, b"ab");
    }

    #[test]
    fn rejects_oversized_header_block() {
        let filler = "x".repeat(MAX_HEADER_BYTES + 16);
        let raw = format!("GET /health HTTP/1.1\r\nX-Filler: {filler}\r\n\r\n");
        assert_eq!(
            parse_request(raw.as_bytes()),
            Err(HttpError::HeaderTooLarge)
        );
    }

    #[test]
    fn rejects_content_length_over_body_limit() {
        let raw = format!(
            "POST /invoke HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert_eq!(parse_request(raw.as_bytes()), Err(HttpError::BodyTooLarge));
    }

    #[test]
    fn requires_content_length_when_post_carries_body() {
        let raw = "POST /invoke HTTP/1.1\r\nHost: x\r\n\r\n{\"cmd\":\"ping\"}";
        assert_eq!(
            parse_request(raw.as_bytes()),
            Err(HttpError::LengthRequired)
        );
    }

    #[test]
    fn rejects_duplicate_content_length() {
        // 两个值相同也拒绝：不同实现取第一个还是最后一个会有歧义。
        let raw = "POST /invoke HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nab";
        assert!(matches!(
            parse_request(raw.as_bytes()),
            Err(HttpError::Malformed(_))
        ));

        let raw = "POST /invoke HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 3\r\n\r\nab";
        assert!(matches!(
            parse_request(raw.as_bytes()),
            Err(HttpError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_chunked_transfer_encoding() {
        let raw = "POST /invoke HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        assert_eq!(
            parse_request(raw.as_bytes()),
            Err(HttpError::LengthRequired)
        );
    }

    #[test]
    fn reports_incomplete_when_body_is_missing() {
        let raw = "POST /invoke HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc";
        assert_eq!(parse_request(raw.as_bytes()), Err(HttpError::Incomplete));
    }

    #[test]
    fn reports_malformed_request_line() {
        let raw = "NOT-HTTP\r\n\r\n";
        assert!(matches!(
            parse_request(raw.as_bytes()),
            Err(HttpError::Malformed(_))
        ));
    }

    #[test]
    fn finds_header_end() {
        assert_eq!(find_header_end(b"a\r\n\r\nb"), Some(1));
        assert_eq!(find_header_end(b"abc"), None);
    }

    #[test]
    fn response_head_contains_contract_headers() {
        let head = response_head(200, "application/json; charset=utf-8", 12, &cors(), true);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: application/json; charset=utf-8\r\n"));
        assert!(head.contains("Content-Length: 12\r\n"));
        assert!(head.contains("Access-Control-Allow-Origin: *\r\n"));
        assert!(head.contains("Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n"));
        assert!(head.contains("Access-Control-Allow-Headers: Content-Type, X-Bridge-Token\r\n"));
        assert!(head.contains("Vary: Origin\r\n"));
        assert!(head.contains("Cache-Control: no-store\r\n"));
        assert!(head.contains("Connection: keep-alive\r\n"));
    }

    #[test]
    fn response_head_can_close_the_connection() {
        let head = response_head(400, "application/json; charset=utf-8", 2, &cors(), false);
        assert!(head.contains("Connection: close\r\n"));
        assert!(!head.contains("Connection: keep-alive\r\n"));
    }

    #[test]
    fn preflight_head_carries_max_age_and_no_store() {
        let head = preflight_head(&cors());
        assert!(head.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert!(head.contains("Access-Control-Max-Age: 86400\r\n"));
        assert!(head.contains("Access-Control-Allow-Headers: Content-Type, X-Bridge-Token\r\n"));
        assert!(head.contains("Vary: Origin\r\n"));
        assert!(head.contains("Cache-Control: no-store\r\n"));
    }

    #[test]
    fn preflight_head_omits_content_length() {
        // RFC 9110 §15.3.5：204 响应没有内容体，MUST NOT 带 Content-Length。
        let head = preflight_head(&cors());
        assert!(!head.contains("Content-Length"));
        // 其余响应仍然带 Content-Length。
        let head = response_head(200, "application/json; charset=utf-8", 2, &cors(), true);
        assert!(head.contains("Content-Length: 2\r\n"));
    }

    #[test]
    fn sse_head_declares_event_stream() {
        let head = sse_head(&cors());
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: text/event-stream; charset=utf-8\r\n"));
        assert!(head.contains("Cache-Control: no-cache, no-transform\r\n"));
        assert!(head.contains("Connection: close\r\n"));
        assert!(head.contains("Transfer-Encoding: chunked\r\n"));
        assert!(head.contains("Access-Control-Allow-Headers: Content-Type, X-Bridge-Token\r\n"));
    }

    #[test]
    fn status_reason_covers_contract_codes() {
        assert_eq!(super::status_reason(200), "OK");
        assert_eq!(super::status_reason(400), "Bad Request");
        assert_eq!(super::status_reason(401), "Unauthorized");
        assert_eq!(super::status_reason(403), "Forbidden");
        assert_eq!(super::status_reason(404), "Not Found");
        assert_eq!(super::status_reason(405), "Method Not Allowed");
        assert_eq!(super::status_reason(409), "Conflict");
        assert_eq!(super::status_reason(413), "Payload Too Large");
        assert_eq!(super::status_reason(503), "Service Unavailable");
    }
}
