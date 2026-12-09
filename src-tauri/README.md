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
        tauri_plugin_web_dev_bridge::start(app)?;
        Ok(())
    })
    .run(tauri::generate_context!())
```

`start()` 返回 `Result<Option<BridgeHandle>, BridgeError>`：

- `Ok(None)`：桥被禁用（release 构建默认如此）；
- `Ok(Some(handle))`：已启动（`handle` 里有 `port` / `url` / `token` / `descriptor_path`）；
- `Err(error)`：插件未注册 / 重复启动 / 端口绑定失败 / 描述文件写失败（四类）。

**只有需要知道端口 / 地址时**，才改用 `if let`：

```rust
.setup(|app| {
    if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
        log::info!("web-dev-bridge 已启动：{}（端口 {}）", handle.url, handle.port);
    }
    Ok(())
})
```

> 端口与地址也会打在启动日志里（含一行可直接复制的 `curl` 示例），
> 因此**绝大多数情况下不需要写这行**。

## 鉴权

桥**默认**做两层校验：`Host`（挡 DNS rebinding）与 `Origin`（挡跨源网页），
两者**总是生效**（不匹配 → `403 forbidden host` / `403 forbidden origin`）。

令牌（`X-Bridge-Token`）是**可选的第三层加强**，**默认不要求**——
这是本地开发调试工具，便利性优先。

用 `curl` 调试时**不需要**令牌：

```bash
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
URL=$(jq -r .url "$DESC")
curl "$URL/health"
```

**推荐的中间档**（零前端改动）——把来源收紧到 dev server，
恶意网页被 `403 forbidden origin` 挡掉，脚本照常可用：

```rust
tauri_plugin_web_dev_bridge::Builder::new()
    .allow_origin("http://localhost:5173")
    .build()
```

**最强的一档**——用 `Builder::require_token(true)` 开启令牌校验：
此后除 `GET /health` 与 `OPTIONS` 外所有端点都必须带 `X-Bridge-Token`，
否则 `401 unauthorized`。令牌每次启动重新生成，写在描述文件
`<temp>/tauri-web-dev-bridge.json` 里（Unix 权限 `0600`，原子写，应用退出时删除）：

```bash
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
URL=$(jq -r .url "$DESC")
TOKEN=$(jq -r .token "$DESC")
curl -H "X-Bridge-Token: $TOKEN" "$URL/health"
```

> ⚠️ 默认**不开**令牌意味着**本机任意网页均可调用应用命令**（真实副作用）。
> 桥启动时会打一条 `log::warn!` 提醒这一点，并给出上面两条收紧路径。

## 协议契约

线路协议的权威说明见
[仓库的 docs/protocol.md](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/blob/main/docs/protocol.md)，
兼容矩阵见 [docs/compatibility.md](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/blob/main/docs/compatibility.md)。

## 许可证

[MIT](../LICENSE)
