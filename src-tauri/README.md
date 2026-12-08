# tauri-plugin-web-dev-bridge（Rust crate）

把运行中的 Tauri v2 应用的**真实 IPC** 暴露给普通浏览器，用于网页调试与浏览器自动化测试。

> 这是该插件的 Rust crate 子目录。完整文档（安装、用法、API、故障排查）请看
> [仓库根 README](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge#readme)。

## 快速上手

```rust
tauri::Builder::default()
    .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
    .setup(|app| {
        // 需要 App<Wry> 才能取到 invoke_key，故放在应用自己的 setup 钩子里。
        // start() 返回 Result<Option<BridgeHandle>, BridgeError>：
        //   None      = 桥被禁用（release 构建默认如此）
        //   Some(..)  = 已启动，handle 里有 port / url / token / descriptor_path
        match tauri_plugin_web_dev_bridge::start(app)? {
            None => log::info!("web-dev-bridge 已禁用"),
            Some(handle) => log::info!("web-dev-bridge 已启动：{}", handle.url),
        }
        Ok(())
    })
    .run(tauri::generate_context!())
```

> v0.1.x 的写法 `start(app)?;` 仍能编译，但拿不到端口与令牌。

## 鉴权

v0.2 起，桥**默认要求** `X-Bridge-Token`（除 `GET /health` 与 `OPTIONS` 外）。
令牌每次启动重新生成，写在描述文件 `<temp>/tauri-web-dev-bridge.json` 里
（Unix 权限 `0600`，原子写，应用退出时删除）。

用 `curl` 调试时**先从描述文件取令牌**：

```bash
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
URL=$(jq -r .url "$DESC")
TOKEN=$(jq -r .token "$DESC")
curl -H "X-Bridge-Token: $TOKEN" "$URL/health"
```

紧急情况下可用 `Builder::require_token(false)` 关掉令牌校验——
但那时**任何能访问 `127.0.0.1:{port}` 的进程**都能调用应用的全部命令。

## 协议契约

线路协议的权威说明见
[仓库的 docs/protocol.md](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/blob/main/docs/protocol.md)，
兼容矩阵见 [docs/compatibility.md](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/blob/main/docs/compatibility.md)。

## 许可证

[MIT](../LICENSE)
