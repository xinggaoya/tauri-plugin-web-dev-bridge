//! 描述文件：浏览器侧发现桥的**唯一**入口。
//!
//! 桥可能监听在系统随机分配的端口上，浏览器没法靠约定端口找到它，
//! 因此 Rust 侧把 `{ port, pid, url, token, app, startedAt }` 写进一个
//! 临时文件，vite 中间件把它转发给浏览器。
//!
//! 描述文件里有**令牌**，所以：
//!
//! - Unix 下权限必须是 `0600`（只有本人可读）；
//! - 写入必须**原子**（先写同目录临时文件再 `rename`），
//!   否则浏览器可能读到半截 JSON；
//! - 应用退出时删除。

use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::BridgeConfig;

/// 描述文件路径的环境变量覆盖名（Rust 侧与 vite 插件都读它）。
pub(crate) const DESCRIPTOR_PATH_ENV: &str = "WEB_DEV_BRIDGE_DESCRIPTOR";

/// 描述文件内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Descriptor {
    /// 桥实际监听的端口。
    pub port: u16,
    /// 宿主应用进程号。
    pub pid: u32,
    /// 桥的基地址。
    pub url: String,
    /// 鉴权令牌（64 位小写十六进制）。
    pub token: String,
    /// 宿主应用标识（`app.config().identifier`）。
    pub app: String,
    /// 插件初始化时刻（Unix 毫秒，近似进程启动）。
    pub started_at: u64,
}

/// 描述文件路径。
///
/// 优先级：环境变量 `WEB_DEV_BRIDGE_DESCRIPTOR` > 显式配置 > 系统临时目录。
/// 前端（vite 插件）用同样的优先级，两边必须读到**同一份**文件。
pub(crate) fn descriptor_path(config: &BridgeConfig) -> PathBuf {
    resolve_descriptor_path(
        config.descriptor_path.as_deref(),
        std::env::var_os(DESCRIPTOR_PATH_ENV).as_deref(),
    )
}

/// 描述文件路径（纯函数版本，便于单测）。
pub(crate) fn resolve_descriptor_path(explicit: Option<&Path>, env: Option<&OsStr>) -> PathBuf {
    if let Some(env) = env {
        if !env.is_empty() {
            return PathBuf::from(env);
        }
    }
    match explicit {
        Some(path) => path.to_path_buf(),
        None => std::env::temp_dir().join(crate::DESCRIPTOR_FILE_NAME),
    }
}

/// 原子写入描述文件（返回可读的错误信息）。
///
/// **仅供测试使用**：生产路径请用 [`write_atomic`]。
/// `Result<(), String>` 会把 `io::ErrorKind::PermissionDenied` 之类的关键信息抹成
/// 一个普通字符串，而 `BridgeError::Descriptor.source` 需要保留**真实的**
/// `std::io::Error`（`{ path, source }` 得名副其实）。
#[cfg(test)]
pub(crate) fn write(path: &Path, descriptor: &Descriptor) -> Result<(), String> {
    write_atomic(path, descriptor).map_err(|error| error.to_string())
}

/// 原子写入描述文件（保留底层 IO 错误）。
///
/// 步骤：写同目录的临时文件 → `rename` 覆盖目标。
/// `rename` 在同一文件系统内是原子的，浏览器要么读到旧内容，要么读到新内容，
/// 永远不会读到半截 JSON。
pub(crate) fn write_atomic(path: &Path, descriptor: &Descriptor) -> Result<(), std::io::Error> {
    let content = serde_json::to_vec_pretty(descriptor)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let temp_path = temp_path_for(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 描述文件里有令牌：只有本人可读。
        options.mode(0o600);
    }
    {
        let mut file = options.open(&temp_path)?;
        file.write_all(&content)?;
        file.flush()?;
    }

    match std::fs::rename(&temp_path, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            // 覆盖失败时别把临时文件留在磁盘上。
            let _ = std::fs::remove_file(&temp_path);
            Err(error)
        }
    }
}

/// 临时文件路径（`<path>.tmp-<pid>-<nanos>`）。
fn temp_path_for(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp-{}-{nanos}", std::process::id()));
    PathBuf::from(name)
}

/// 删除描述文件（应用退出时调用）。
pub(crate) fn remove(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => log::info!("[web-dev-bridge] 已删除描述文件: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log::debug!(
                "[web-dev-bridge] 描述文件不存在，跳过删除: {}",
                path.display()
            );
        }
        Err(error) => {
            log::warn!(
                "[web-dev-bridge] 删除描述文件失败 ({}): {error}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        descriptor_path, remove, resolve_descriptor_path, write, write_atomic, Descriptor,
    };
    use crate::BridgeConfig;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    fn sample() -> Descriptor {
        Descriptor {
            port: 6222,
            pid: 4321,
            url: "http://127.0.0.1:6222".to_string(),
            token: "a".repeat(64),
            app: "com.example.app".to_string(),
            started_at: 1_733_700_000_000,
        }
    }

    /// 每个测试用独立的临时目录，避免并行测试互相干扰。
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("web-dev-bridge-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn writes_and_reads_back_every_field() {
        let dir = temp_dir("descriptor-roundtrip");
        let path = dir.join("bridge.json");
        write(&path, &sample()).expect("写入描述文件");

        let content = std::fs::read_to_string(&path).expect("读取描述文件");
        let parsed: Descriptor = serde_json::from_str(&content).expect("解析描述文件");
        assert_eq!(parsed, sample());

        // 字段名必须是协议契约里的那套（`startedAt` 而不是 `started_at`）。
        assert!(content.contains("\"startedAt\""));
        assert!(content.contains("\"token\""));
        assert!(content.contains("\"app\""));

        remove(&path);
        assert!(!path.exists());
    }

    #[test]
    fn overwrite_keeps_content_intact() {
        let dir = temp_dir("descriptor-overwrite");
        let path = dir.join("bridge.json");
        write(&path, &sample()).expect("首次写入");

        let mut updated = sample();
        updated.port = 7000;
        updated.token = "b".repeat(64);
        write(&path, &updated).expect("覆盖写入");

        let content = std::fs::read_to_string(&path).expect("读取描述文件");
        let parsed: Descriptor = serde_json::from_str(&content).expect("解析描述文件");
        assert_eq!(parsed, updated);

        // 覆盖之后目录里不应该残留临时文件。
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("读取目录")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|candidate| candidate != &path)
            .filter(|candidate| {
                candidate
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".tmp-"))
            })
            .collect();
        assert!(leftovers.is_empty(), "残留临时文件: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("descriptor-mode");
        let path = dir.join("bridge.json");
        write(&path, &sample()).expect("写入描述文件");

        let mode = std::fs::metadata(&path)
            .expect("读取元数据")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "描述文件权限应当是 0600，实际是 {mode:o}"
        );
    }

    #[test]
    fn env_override_wins_over_explicit_path() {
        let explicit = PathBuf::from("/tmp/explicit.json");
        let env = PathBuf::from("/tmp/from-env.json");
        assert_eq!(
            resolve_descriptor_path(Some(&explicit), Some(env.as_os_str())),
            env
        );
        assert_eq!(resolve_descriptor_path(Some(&explicit), None), explicit);
        // 环境变量存在但为空串时视为未设置。
        assert_eq!(
            resolve_descriptor_path(Some(&explicit), Some(OsStr::new(""))),
            explicit
        );
        assert_eq!(
            resolve_descriptor_path(None, None),
            std::env::temp_dir().join(crate::DESCRIPTOR_FILE_NAME)
        );
    }

    #[test]
    fn descriptor_path_honours_env_override() {
        // 串行化：环境变量是进程级全局状态，并行改会互相干扰。
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());

        let previous = std::env::var_os(super::DESCRIPTOR_PATH_ENV);
        let dir = temp_dir("descriptor-env");
        let path = dir.join("from-env.json");
        std::env::set_var(super::DESCRIPTOR_PATH_ENV, &path);

        let config = BridgeConfig::default();
        assert_eq!(descriptor_path(&config), path);

        match previous {
            Some(value) => std::env::set_var(super::DESCRIPTOR_PATH_ENV, value),
            None => std::env::remove_var(super::DESCRIPTOR_PATH_ENV),
        }
    }

    #[test]
    fn write_atomic_reports_a_real_os_error() {
        let dir = temp_dir("descriptor-io-error");
        // 目标路径的父级是一个**普通文件** → 建目录必然失败。
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").expect("写入阻塞文件");

        let error = write_atomic(&blocker.join("bridge.json"), &sample())
            .expect_err("父级不是目录时必须写失败");
        // 必须是**真实的** OS 错误（`raw_os_error` 有值），
        // 而不是被字符串包起来的 `io::Error::other(reason)`（它没有 OS 错误码）。
        // `BridgeError::Descriptor.source` 要保留的就是这种错误。
        assert!(
            error.raw_os_error().is_some(),
            "错误应当保留真实的 OS 错误码，实际是 {error:?}"
        );
    }

    #[test]
    fn remove_is_idempotent() {
        let dir = temp_dir("descriptor-remove");
        let path = dir.join("bridge.json");
        write(&path, &sample()).expect("写入描述文件");
        remove(&path);
        assert!(!path.exists());
        // 再删一次也不应该出错。
        remove(&path);
        assert!(!path.exists());
    }
}
