//! 桥的鉴权与来源校验。
//!
//! 桥只监听 `127.0.0.1`，但**本机上的任意网页**都能访问它
//! （浏览器的同源策略挡不住 `http://127.0.0.1:6222` 这种请求，
//! 只能靠 CORS 响应头限制*读取*，不能限制*发送*）。
//! 因此桥**默认**做两层校验：
//!
//! 1. `Host` 头必须是本机 + 正确端口（挡 DNS rebinding）；
//! 2. `Origin` 头必须在允许列表内（挡跨源网页）。
//!
//! 令牌是**可选的第三层加强**（`Builder::require_token(true)` 开启）：
//! 开启后除 `/health` 与 `OPTIONS` 外必须带正确的令牌（挡本机其它进程）。
//! 默认**关闭**——桥是本地开发调试工具，便利性优先。

use std::hash::{BuildHasher, Hasher};

/// 令牌的字节数（32 字节 → 64 位十六进制）。
pub(crate) const TOKEN_BYTES: usize = 32;

/// 令牌的十六进制长度。
pub(crate) const TOKEN_HEX_LEN: usize = TOKEN_BYTES * 2;

/// 生成一个随机的鉴权令牌（64 位小写十六进制）。
///
/// 令牌在每次启动时重新生成：桥重启后旧令牌立刻失效，
/// 浏览器侧缓存的描述信息也会因此失效并重新发现。
pub(crate) fn generate_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    if getrandom::fill(&mut bytes).is_err() {
        // `getrandom` 失败在受支持的平台上几乎不可能发生（内核 CSPRNG），
        // 但也不能退化成**可预测**的令牌——那等于没有鉴权。
        // 这里退回到「时间 + 进程号 + 两个由 OS 播种的随机状态」的混合值。
        fallback_entropy(&mut bytes);
    }
    let mut token = String::with_capacity(TOKEN_HEX_LEN);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    token
}

/// 熵源兜底：把多个不相关的来源混进令牌里。
fn fallback_entropy(bytes: &mut [u8; TOKEN_BYTES]) {
    use std::collections::hash_map::RandomState;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or_default();

    let mut first = RandomState::new().build_hasher();
    first.write_u64(nanos);
    first.write_u32(std::process::id());
    let mut second = RandomState::new().build_hasher();
    second.write_u64(nanos.rotate_left(17));
    second.write_usize(bytes.as_ptr() as usize);

    bytes[..8].copy_from_slice(&first.finish().to_le_bytes());
    bytes[8..16].copy_from_slice(&second.finish().to_le_bytes());
    bytes[16..24].copy_from_slice(&nanos.to_le_bytes());
    bytes[24..].copy_from_slice(&std::process::id().to_le_bytes());
}

/// 比对令牌（**常量时间**）。
///
/// 逐字节 XOR 累加，避免通过响应时间猜测令牌前缀。
/// 长度不同直接判否——令牌长度是固定的（64 位十六进制），不是秘密。
pub(crate) fn token_matches(expected: &str, provided: Option<&str>) -> bool {
    let Some(provided) = provided else {
        return false;
    };
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

/// 常量时间比较两个字节串。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = (left.len() ^ right.len()) as u32;
    let len = left.len().min(right.len());
    for index in 0..len {
        diff |= u32::from(left[index] ^ right[index]);
    }
    diff == 0
}

/// `Host` 头是否指向本桥。
///
/// 只接受 `127.0.0.1:{port}`、`localhost:{port}`、`[::1]:{port}`
/// （主机部分大小写不敏感）。缺失或不匹配一律拒绝——
///
/// 这是挡 DNS rebinding 的关键：攻击者把恶意域名解析到 `127.0.0.1`，
/// 浏览器发出的 `Host` 就是那个域名，与允许列表不符即被拒绝。
pub(crate) fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host.trim();
    let (hostname, port_text) = if let Some(rest) = host.strip_prefix('[') {
        // IPv6 字面量：`[::1]:6222`
        let Some(end) = rest.find(']') else {
            return false;
        };
        let Some(port_text) = rest[end + 1..].strip_prefix(':') else {
            return false;
        };
        (&rest[..end], port_text)
    } else {
        let Some((hostname, port_text)) = host.rsplit_once(':') else {
            return false;
        };
        (hostname, port_text)
    };

    let Ok(host_port) = port_text.parse::<u16>() else {
        return false;
    };
    if host_port != port {
        return false;
    }
    matches!(
        hostname.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// `Origin` 头是否被允许。
///
/// `allow_origin` 为 `*` 时不限制；否则带 `Origin` 且不相等就拒绝。
/// **没有** `Origin` 头（curl 等非浏览器客户端）一律放行。
pub(crate) fn origin_allowed(origin: Option<&str>, allow_origin: &str) -> bool {
    if allow_origin == "*" {
        return true;
    }
    let Some(origin) = origin else {
        return true;
    };
    origin.trim() == allow_origin
}

#[cfg(test)]
mod tests {
    use super::{generate_token, host_allowed, origin_allowed, token_matches, TOKEN_HEX_LEN};

    #[test]
    fn generated_token_is_64_lowercase_hex() {
        let token = generate_token();
        assert_eq!(token.len(), TOKEN_HEX_LEN);
        assert!(token
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn generated_tokens_differ_between_calls() {
        assert_ne!(generate_token(), generate_token());
    }

    #[test]
    fn token_matches_accepts_only_the_exact_token() {
        let token = "a".repeat(64);
        assert!(token_matches(&token, Some(&token)));
        assert!(!token_matches(&token, None));
        assert!(!token_matches(&token, Some("")));
        // 前缀 / 后缀 / 大小写差异都不算匹配。
        assert!(!token_matches(&token, Some(&token[..63])));
        assert!(!token_matches(&token, Some(&format!("{token}0"))));
        assert!(!token_matches(&token, Some(&token.to_uppercase())));
        assert!(!token_matches(&token, Some(&"b".repeat(64))));
    }

    #[test]
    fn host_allowed_accepts_loopback_hosts() {
        assert!(host_allowed(Some("127.0.0.1:6222"), 6222));
        assert!(host_allowed(Some("localhost:6222"), 6222));
        assert!(host_allowed(Some("LOCALHOST:6222"), 6222));
        assert!(host_allowed(Some("[::1]:6222"), 6222));
    }

    #[test]
    fn host_allowed_rejects_foreign_hosts() {
        assert!(!host_allowed(Some("evil.com:6222"), 6222));
        assert!(!host_allowed(Some("127.0.0.1:6223"), 6222));
        assert!(!host_allowed(None, 6222));
        assert!(!host_allowed(Some("127.0.0.1"), 6222));
        assert!(!host_allowed(Some("evil.com"), 6222));
        assert!(!host_allowed(Some("[::1]"), 6222));
    }

    #[test]
    fn origin_allowed_follows_allow_origin() {
        assert!(origin_allowed(Some("http://localhost:5173"), "*"));
        assert!(origin_allowed(None, "*"));
        assert!(origin_allowed(
            Some("http://localhost:5173"),
            "http://localhost:5173"
        ));
        assert!(origin_allowed(None, "http://localhost:5173"));
        assert!(!origin_allowed(
            Some("http://evil.com"),
            "http://localhost:5173"
        ));
    }
}
