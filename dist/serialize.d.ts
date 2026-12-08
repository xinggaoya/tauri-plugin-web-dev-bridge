/**
 * 对齐官方 Tauri IPC 的序列化规则。
 *
 * 官方实现在 `tauri/scripts/process-ipc-message-fn.js` 里，规则是：
 * - 顶层 `ArrayBuffer` / TypedArray / `Array` → raw body；
 * - `Map` → 普通对象；
 * - 嵌套的 `Uint8Array` / `ArrayBuffer` → 数字数组；
 * - 带 `__TAURI_TO_IPC_KEY__` 的对象 → 调用该方法。
 *
 * 桥的 `/invoke` 端点用 `args` / `argsBase64` 两个字段表达同一件事：
 * 前者是 JSON 负载，后者是 base64 编码的原始字节（Rust 侧还原为 `InvokeBody::Raw`）。
 */
/** 官方用于自定义序列化的方法名。 */
export declare const SERIALIZE_TO_IPC_FN = "__TAURI_TO_IPC_KEY__";
/** `/invoke` 请求体里 `args` / `argsBase64` 的序列化结果。 */
export interface SerializedInvokeArgs {
    /** JSON 负载。与 `argsBase64` 互斥。 */
    args?: unknown;
    /** base64 编码的原始字节。与 `args` 互斥。 */
    argsBase64?: string;
}
/** 把字符串编码成 UTF-8 字节。 */
export declare function utf8Encode(text: string): Uint8Array;
/**
 * 把字节序列编码成 base64。
 *
 * 只用 `btoa` / `String.fromCharCode`——**不依赖 Node 的 `Buffer`**，
 * 否则这个模块就没法在浏览器里加载了。
 */
export declare function bytesToBase64(bytes: Uint8Array): string;
/** 把 base64 解码回字节序列。 */
export declare function base64ToBytes(base64: string): Uint8Array;
/** 把 base64 解码成 `ArrayBuffer`（Channel 与二进制响应用的形状）。 */
export declare function base64ToArrayBuffer(base64: string): ArrayBuffer;
/**
 * 按官方 IPC 规则序列化一个值。
 *
 * - `Map` → 普通对象；
 * - 嵌套的 `Uint8Array` / `ArrayBuffer` → 数字数组；
 * - 带 `__TAURI_TO_IPC_KEY__` 的对象 → 调用该方法。
 */
export declare function serializeIpcValue(value: unknown): unknown;
/**
 * 把 `invoke` 的参数序列化成 `/invoke` 请求体里的 `args` / `argsBase64`。
 *
 * 顶层是 `Uint8Array` / `ArrayBuffer` / `Array` 时走 `argsBase64`
 * （与官方「顶层 raw body」的语义一致）；其余情况走 `args`。
 */
export declare function serializeInvokeArgs(args: unknown): SerializedInvokeArgs;
//# sourceMappingURL=serialize.d.ts.map