//! 桥的启动期错误。
//!
//! `start()` 之前必须已经知道「能不能启动」：插件没注册、桥已经启动过、
//! 端口绑不上、描述文件写不进去——这四种情况都必须在 `start()` 里
//! **同步**失败，否则应用会带着一个半残的桥跑起来。

use std::path::PathBuf;

/// `start()` 的失败原因。
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// 插件没有注册到 `tauri::Builder` 上。
    #[error(
        "web-dev-bridge 插件未注册：请先调用 `.plugin(tauri_plugin_web_dev_bridge::Builder::new().build())`"
    )]
    PluginNotRegistered,
    /// 同一个进程里桥已经启动过了。
    #[error("web-dev-bridge 已经启动过了（一个进程只能启动一个桥）")]
    AlreadyStarted,
    /// 监听端口绑定失败。
    #[error("绑定端口 {port} 失败：{source}")]
    Bind {
        /// 期望的端口（`0` 表示由系统分配）。
        port: u16,
        /// 底层错误。
        #[source]
        source: std::io::Error,
    },
    /// 描述文件写入失败。
    #[error("写入描述文件 {path} 失败：{source}")]
    Descriptor {
        /// 描述文件路径。
        path: PathBuf,
        /// 底层错误。
        #[source]
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::BridgeError;
    use std::io::ErrorKind;

    #[test]
    fn plugin_not_registered_message_mentions_plugin() {
        let error = BridgeError::PluginNotRegistered;
        assert!(error.to_string().contains("插件未注册"));
    }

    #[test]
    fn already_started_message_is_explicit() {
        let error = BridgeError::AlreadyStarted;
        assert!(error.to_string().contains("已经启动过"));
    }

    #[test]
    fn bind_error_keeps_port_and_source() {
        let error = BridgeError::Bind {
            port: 6222,
            source: std::io::Error::new(ErrorKind::AddrInUse, "占用"),
        };
        assert!(error.to_string().contains("6222"));
        assert!(error.to_string().contains("占用"));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn descriptor_error_keeps_path_and_source() {
        let error = BridgeError::Descriptor {
            path: "/tmp/bridge.json".into(),
            source: std::io::Error::new(ErrorKind::PermissionDenied, "拒绝"),
        };
        assert!(error.to_string().contains("/tmp/bridge.json"));
        assert!(error.to_string().contains("拒绝"));
        assert!(std::error::Error::source(&error).is_some());
    }
}
