# Rust Edge Browser（Windows 端 MVP · 一核两壳架构）

采用 **“一核两壳”** 架构实现的极小体积、快速启动 Windows 浏览器原型：

- `crates/browser-core`：纯 Rust 跨平台共享核心（零 Win32/Android 依赖，后续可直接通过 UniFFI 接入 Android）。
  - `normalize_or_search`：自动区分网址、IP、localhost 与搜索词。
  - `AdBlocker`：无正则、微秒级域名后缀 + 关键字广告拦截器（支持加载 EasyList `||domain^` 与 Hosts 规则）。
  - `TabManager`：多标签状态机与空闲休眠调度器（默认最多保留 5 个常驻 WebView2 实例，空闲 10 分钟或超出上限自动回收）。
  - `OmniboxIndex`：轻量本地历史/地址栏联想索引。
- `apps/windows`：原生 Win32 + Edge WebView2 极薄外壳（严格上下分区，零自绘覆盖遮挡）。

## 运行前置条件

1. Windows 10 / 11（系统默认已预装 Edge WebView2 Evergreen 运行时）。
2. 已安装 Rust MSVC 工具链（`rustup default stable-msvc`）以及 Visual Studio C++ 生成工具。

## 编译与运行

在仓库根目录执行：

```powershell
# 1. 运行 browser-core 单元测试（跨平台，无需 Windows）
cargo test -p browser-core

# 2. 开发模式运行 Windows 浏览器
cargo run -p rust-edge-win

# 3. 发布模式极致瘦身构建（已开启 opt-level="z" + LTO + strip）
cargo build --release -p rust-edge-win
```

发布产物位于：`target/release/rust-edge-win.exe`。

## 后续接入 Android 路线

1. 在 `crates/` 下新增 `browser-core-ffi`（引入 `uniffi`），将 `browser-core` 暴露给 Kotlin。
2. 在 `apps/android` 使用 Kotlin + 系统 `android.webkit.WebView`，在 `shouldInterceptRequest` 中调用 `AdBlocker::should_block`，并复用同一套 `TabManager` 状态机。
