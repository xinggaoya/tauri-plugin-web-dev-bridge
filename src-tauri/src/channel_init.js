/**
 * Channel 桥接的 init script（注入**真实 webview**）。
 *
 * 由 Rust 侧用 `include_str!` 嵌入（见 `channel.rs` 的 `init_script()`）。
 * 这里只用 Web API、不依赖任何打包工具，因此可以直接在浏览器里求值测试。
 *
 * ## 它做什么
 *
 * 1. 暴露 `window.__TAURI_DEV_BRIDGE_CLAIM__(id, clientId)`：桥在派发命令**之前**
 *    调用它，把真实 webview 里的 callback id 绑定到某个浏览器客户端；
 * 2. 拦截回调分发（`__TAURI_INTERNALS__.callbacks.get`）：命中**已认领** id 的消息
 *    改投给桥（核心事件插件的 `plugin:event|emit`），其余 id 走官方实现；
 * 3. 把二进制负载转成 base64：顶层二进制走 `encoding: 'base64'`，
 *    对象里的二进制字段走 `raw`（逐字段 base64）。
 *
 * ## 为什么走 `plugin:event|emit`
 *
 * 本插件没有自己的 ACL 权限清单，自定义命令（`plugin:web-dev-bridge|*`）在带
 * capability 的宿主应用里会被**宿主应用的 ACL** 拒绝——命令根本到不了插件。
 * 核心事件插件的 `emit` 属于 `core:event:default`（`core:default` 的一部分），
 * 宿主应用**零改动**即可放行。
 */
(function () {
  // 核心事件插件的 emit 命令（与 Rust 侧 `EVENT_EMIT_COMMAND` 一致）。
  var COMMAND = 'plugin:event|emit';
  // 真实 webview → Rust 的转发事件名（与 Rust 侧 `CHANNEL_BRIDGE_EVENT_NAME` 一致）。
  var EVENT_NAME = 'tauri-web-dev-bridge:channel-data';

  // 已认领的 callback id -> 浏览器客户端 id。
  var claimed = new Map();

  function isBinary(value) {
    return (
      typeof ArrayBuffer !== 'undefined' &&
      (value instanceof ArrayBuffer || ArrayBuffer.isView(value))
    );
  }

  function isPlainObject(value) {
    return (
      typeof value === 'object' && value !== null && !Array.isArray(value) && !isBinary(value)
    );
  }

  function toBytes(value) {
    if (value instanceof ArrayBuffer) {
      return new Uint8Array(value);
    }
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }

  function toBase64(bytes) {
    var binary = '';
    var chunkSize = 0x8000;
    for (var index = 0; index < bytes.length; index += chunkSize) {
      var chunk = bytes.subarray(index, index + chunkSize);
      for (var offset = 0; offset < chunk.length; offset++) {
        binary += String.fromCharCode(chunk[offset]);
      }
    }
    return btoa(binary);
  }

  /**
   * 把一条 Channel 消息投给桥。
   *
   * 载荷形状：`{ clientId, callbackId, data, encoding?, raw? }`。
   */
  function deliver(callbackId, clientId, data) {
    var payload = { clientId: clientId, callbackId: callbackId, data: data };
    if (isBinary(data)) {
      // 顶层二进制：整体转 base64（`encoding: 'base64'`）。
      payload.data = toBase64(toBytes(data));
      payload.encoding = 'base64';
    } else if (isPlainObject(data)) {
      // 对象里的二进制字段：逐个转 base64 放进 `raw`，其余字段保持 JSON。
      //
      // 为什么必须在这里转：官方 IPC 序列化（`process-ipc-message-fn.js`）会把
      // **嵌套**的 `ArrayBuffer` / TypedArray 变成数字数组，
      // 浏览器拿到的就不再是二进制了（顶层二进制则会被当成 raw body）。
      var raw = {};
      var rest = {};
      var keys = Object.keys(data);
      for (var index = 0; index < keys.length; index++) {
        var key = keys[index];
        var value = data[key];
        if (isBinary(value)) {
          raw[key] = toBase64(toBytes(value));
        } else {
          rest[key] = value;
        }
      }
      if (Object.keys(raw).length > 0) {
        payload.data = rest;
        payload.raw = raw;
      }
    }

    var internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      console.warn('[web-dev-bridge] Channel 消息无法投递：__TAURI_INTERNALS__.invoke 不可用');
      return;
    }
    var pending = internals.invoke(COMMAND, {
      event: EVENT_NAME,
      payload: payload,
    });
    if (pending && typeof pending.catch === 'function') {
      pending.catch(function (error) {
        console.warn('[web-dev-bridge] Channel 消息投递失败: ' + error);
      });
    }
  }

  // 桥在派发命令前调用它：把 callback id 绑定到某个浏览器客户端。
  //
  // 已认领的 id **不自动释放**：channel 可以在命令返回之后继续推送消息，
  // 提前释放会让后续消息丢失（页面刷新时整张表自然作废）。
  window.__TAURI_DEV_BRIDGE_CLAIM__ = function (id, clientId) {
    claimed.set(Number(id), String(clientId));
    return true;
  };

  function install() {
    var internals = window.__TAURI_INTERNALS__;
    if (!internals) {
      return false;
    }
    var callbacks = internals.callbacks;
    if (!callbacks || typeof callbacks.get !== 'function') {
      return false;
    }
    if (callbacks.__WEB_DEV_BRIDGE_PATCHED__) {
      return true;
    }
    // 为什么**不能**直接包装 `runCallback`：
    //
    // tauri 的 `scripts/core.js` 用
    // `Object.defineProperty(window.__TAURI_INTERNALS__, 'runCallback', { value: runCallback })`
    // 定义该属性——缺省属性即 `writable: false, configurable: false`，
    // 直接赋值会**静默失败**，`Object.defineProperty` 重定义会抛 `TypeError`。
    //
    // `runCallback` 内部是查 `__TAURI_INTERNALS__.callbacks` 这张表拿回调的，
    // 因此**拦截这张表的 `get`** 与「包装 `runCallback`」在行为上完全等价，
    // 且对官方回调零影响：未认领的 id 原样返回官方实现。
    var originalGet = callbacks.get;
    callbacks.get = function (id) {
      var clientId = claimed.get(Number(id));
      if (clientId !== undefined) {
        return function (data) {
          deliver(Number(id), clientId, data);
        };
      }
      return originalGet.call(callbacks, id);
    };
    callbacks.__WEB_DEV_BRIDGE_PATCHED__ = true;
    return true;
  }

  if (!install()) {
    // internals 理论上先于插件脚本注入，但万一没有就轮询一小会儿。
    var attempts = 0;
    var timer = setInterval(function () {
      if (install() || ++attempts >= 50) {
        clearInterval(timer);
      }
    }, 20);
  }
})();
