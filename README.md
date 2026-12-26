# Solion

**面向全志 T113 / A133 与通用 Linux 5.x 开发板的通用嵌入式显示、零拷贝合成、异步数据管道与输入引擎**

*Universal embedded display, zero-copy DMA-BUF compositor, demand-gated hardware VSync (`58.6 Hz` T113 lock), bidirectional DMA cache coherency, rolling P50/P95/Max telemetry, wait-free async data pipeline, SWAR/AVX2 2D raster, and pure-`libc` `evdev` input engine — decoupled for **Mygo** (Go, zero-CGO `purego`), **Slint `=1.19.1`**, and custom **Rust / Tokio / C / C++ / Zig** UIs (`zero linuxfb` on Disp2/DRM).*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Mygo](https://img.shields.io/badge/Mygo-zero--CGO%20purego-10b981.svg)](#快速接入-mygogo)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1%20optional-0ea5e9.svg)](#快速接入-slint-1191)
[![Targets](https://img.shields.io/badge/Linux%205.x-armv7--musl%20%7C%20aarch64--musl%20%7C%20x86__64-6366f1.svg)](#多架构交叉编译)

---

## v0.5.0 核心升级（面向 `.86` 现场实测问题 + 异步数据管道解耦）

### 1. 硬件影子保护与按需垂直同步（防撕裂 + 空闲 `0%` CPU）
- **原子图层提交**：全志 Disp2 每次切换图层均由 `DISP_SHADOW_PROTECT`（`0x0D`）RAII 锁保护。
- **按需硬件 VSync（`SOLION_VSYNC=auto|on|off`，默认 `auto`）**：仅在连续动画、滚动或手指按住期间打开 `DISP_VSYNC_EVENT_EN`（`0x0B`），经 `AF_NETLINK` `NETLINK_KOBJECT_UEVENT` 解析 `VSYNC0=<ts>`（兼容 `ns`/`us`），自动锁定真实面板刷新率（如 `.86` 实测 `58.6 Hz`）；画面静止立刻关闭，保证内核 `[vsync proc]` 空闲 `0% CPU`；驱动不支持时自动降级。
- `DRM/KMS` 与双页 `fbdev` 同步接入按需 `DRM_IOCTL_WAIT_VBLANK` / `FBIO_WAITFORVSYNC`。

### 2. 双向 DMA-BUF 缓存同步与 1:1 成对计数
- `IonBuffer` 的 `DMA_BUF_IOCTL_SYNC` 从只写升级为 **`DMA_SYNC_RW`（`3`）**，前缓冲脏区同步与抓图读取补齐 **`DMA_SYNC_READ`（`1`）**。
- `Disp2Display` / `HeadlessDisplay` 追踪 `back_cpu_active`，确保同帧多次 `begin_back_write()` 只产生 **1:1 成对的 `START` / `END`**。
- 启动首帧遇到非不支持类（非 `ENOTTY`/`EINVAL`/`ENOSYS`）的同步错误直接返回；运行期偶发错误累计至 `dma_sync_errors` 并限频 `warn!`（10 秒一次），不崩溃断屏。

### 3. 现场免重启遥测（`/tmp/solion-stats.json`）与真显存抓图
- 维护 128 帧无堆环形窗口，统计 `render_us` / `present_us` / `vsync_wait_us` 的 `min / p50 / p95 / max`、`delivered_fps`、`panel_hz`、`dma_sync_errors`。
- 非无头后端默认每 `5s` **仅在有新帧时**原子写入 `/tmp/solion-stats.json`（可通过 `SOLION_STATS_PATH=0` 关闭，空闲零写入；`headless` 默认不落盘）。
- 为 **`Disp2Display` / `DrmDumbDisplay` / `LinuxFbFallbackDisplay`** 补齐前缓冲读回，`FrameComposer::capture_front_ppm` 可直接导出经过 `DMA_SYNC_READ` 的真实在显 ION 显存（支持 `/tmp/solion-capture.req` 触发）。

### 4. 解耦的异步数据管道（Rust / Tokio / Slint / Mygo）
- **`CoalescingWaker`**：原子单边沿 `eventfd` 合并唤醒，高频推送 1,000 次仅触发 **1 次系统调用**。
- **`DataPipe<T>`（`PipeWriter` / `PipeReader`）**：无锁 3 槽三重缓冲（实测 publish+poll 仅 **`55.0 ns`**），支持 `publish_if_changed` 等值去重和 `set_active(false)` 离屏页面门控（切走零唤醒、切回若有新数据立刻补唤醒）。
- **`AsyncFetcher<Req, Resp>` & `async_request_channel`**：UI 线程非阻塞发请求，快速切页时自动作废过期旧请求；零额外依赖实现标准 `Future`（`next_request().await`），直接兼容 Tokio 等异步运行时。
- **`DataHub`**：内置于 `SolionRunner` 与 Slint `SolionPlatform`，在主事件循环按需排空并置位重绘。

---

## 架构与产物矩阵

```text
          ┌────────────────────────────────────────────────────────┐
          │          业务线程 / Tokio / Modbus / SQLite 后台         │
          │    PipeWriter::publish_if_changed  │  AsyncWorkerRx    │
          └──────────────────┬─────────────────┴─────────┬─────────┘
                             │ (无锁三重缓冲 + 单边沿合并唤醒)
                             ▼
          ┌────────────────────────────────────────────────────────┐
          │   UI / 渲染层：Mygo (Go)  │  Slint 1.19.1  │ C/Zig/Rust │
          │   bindings/mygo (zero-CGO)│ SolionPlatform │ solion_pipe│
          └──────────────────┬────────┴────────┬───────┴─────┬─────┘
                             ▼                 ▼             ▼
          ┌────────────────────────────────────────────────────────┐
          │        Solion Core (--no-default-features)             │
          │  • DisplaySurface: Disp2(SHADOW_PROTECT+VSync) -> DRM  │
          │  • DMA_SYNC_RW/READ 1:1 成对同步 + dma_sync_errors     │
          │  • FrameComposer: P50/P95/Max JSON + 前缓冲 PPM 抓图    │
          │  • Canvas2d: AVX2/SWAR 混色 · 圆角 · 字形 · RGBA/BGRA   │
          │  • InputManager: MT-B / MT-A(gt9xx) / 单点 / 键盘       │
          │  • FramePacer: 60Hz 零漂移 + 动态锁定 58.6Hz 面板周期   │
          └────────────────────────────────────────────────────────┘
```

| 使用方式 | Cargo 依赖 / 命令 | 含 Slint / `fontique` | 说明 |
| --- | --- | --- | --- |
| 默认完整版 | `solion`（`default = ["slint", "capi"]`） | 是 | 通用底座 + 异步管道 + C-ABI + Slint `=1.19.1` |
| 纯通用 Rust 核心 | `solion = { default-features = false }` | **否（0 个）** | 仅 5 个轻量依赖（`bytemuck`/`libc`/`memmap2`/`thiserror`/`tracing`） |
| 纯 C-ABI 动态/静态库 | `cargo build --release -p solion-capi` | **否（0 个）** | `libsolion.so`：`686 KB`（x86_64）/ **`501 KB`**（ARM64 GNU），ABI v2 |

---

## 快速接入

### 1. Rust 异步数据管道 + Slint `=1.19.1`

```rust
use solion::{DisplayBackend, PresentMode, SolionPlatformBuilder, VsyncMode};

let platform = SolionPlatformBuilder::new()
    .with_display_backend(DisplayBackend::Auto)
    .with_present_mode(PresentMode::DirectDmaBuf)
    .with_vsync_mode(VsyncMode::Auto) // 运动时开 VSync，静止时关（空闲 0% CPU）
    .build()?;

let (mut tx, rx) = platform.create_pipe(0.0f32);
rx.set_active(true); // 隐藏页面设 false，零唤醒
platform.bind_pipe(rx, move |voltage| {
    // UI 线程按帧率安全更新 Slint 属性
    let _ = voltage;
});
std::thread::spawn(move || {
    tx.publish_if_changed(52.3); // 值未变化零唤醒
});
```

### 2. Mygo（Go，零 CGO `purego`）

`bindings/mygo` 同时提供 `DataPipe[T]` 与 `AsyncFetcher[Req, Resp]`，并保留 `RunLegacyTester`（`Mygo v0.7.x`）与 `RunPointTester[ui.Point]`（新版 `Mygo`）：

```go
eng, err := solion.Open(solion.Config{
    Backend:     solion.BackendAuto,
    PresentMode: solion.PresentDirectDmaBuf,
    VsyncMode:   solion.VsyncAuto,
    TargetFPS:   60,
})
if err != nil { return err }
defer eng.Close()

pipe := solion.NewDataPipe[float32](0, func() { _ = eng.Wake() }, func(a, b float32) bool { return a == b })
return solion.RunPointTester[ui.Point](ctx, eng, tester, solion.LoopOptions{
    TargetFPS: 60,
    DrainPipes: func() bool {
        v, ok := pipe.Poll()
        if ok { updateVoltage(v) }
        return ok
    },
})
```

---

## 实测数据（`luwen@192.168.0.60`，x86_64 Linux release）

> 全志 T113 `.86` 实体板端上机实测尚未执行（`NOT_RUN`）；本仓保持与 `ntbms_t113` 严格隔离，未对后者做任何修改。

| 指标项 | 旧基准 | `solion v0.4.0` | `solion v0.5.0` |
| --- | --- | --- | --- |
| 默认像素缓冲堆内存（`1024×600`） | `2,400.0 KB` | `0.0 KB` | **`0.0 KB`** |
| 空闲期每秒定时唤醒 | `62.5 次/秒` | `0.0 次/秒` | **`0.0 次/秒`** |
| 60 FPS 调度精度（10 万帧抖动） | `58.82 FPS` | `60.00 FPS`（`0 ns`） | **`60.00 FPS`（`0 ns` + 支持锁定 `58.6 Hz`）** |
| 256 字形贴图 `glyph_256_blit` | `226.8 us` | `66.9 us` | **`64.5 us`（`3.52x`）** |
| 无关输入门控跳过 `unnecessary_render_skip` | `2,083.8 us` | `12.36 us` | **`11.98 us`（`174x`）** |
| Tab 0 局部进度条更新 `partial_bar_us` | `2,083.8 us` | `55.5 us` | **`53.4 us`（`39.0x`）** |
| 24 行 BMS 页整帧 / 局部状态灯 | `1,181.0 us` | `750.0 / 43.0 us` | **`728.9 / 42.1 us`（`1.62x / 28.1x`）** |
| 通用 `Canvas2d` 整屏重绘 | — | `522.7 us` | **`524.9 us`** |
| Mygo `240×40` 局部 HUD（RGBA / BGRA） | — | `6.1 / 6.0 us` | **`6.2 / 6.0 us`** |
| `DataPipe` 无锁 publish + poll 延迟 | — | — | **`55.0 ns`** |
| Rust / Go（`SOLION_REQUIRE_NATIVE=1`）测试 | — | `17/17` / `3/3` | **`23/23` / `4/4`（`0.140s`）** |

---

## 环境变量说明（优先 `SOLION_*`，向后兼容 `SLINT_*`）

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SOLION_VSYNC` | `auto` | `auto`（按需开关，空闲 0% CPU）、`on`（常开）、`off`（关闭等待） |
| `SOLION_STATS_PATH` | `/tmp/solion-stats.json` | 遥测 JSON 路径；设 `0`/`off` 关闭（`headless` 默认关闭） |
| `SOLION_STATS_INTERVAL_MS` | `5000` | 遥测刷新间隔（毫秒，最小 `250`） |
| `SOLION_CAPTURE_TRIGGER` | `/tmp/solion-capture.req` | 写入目标 `.ppm` 路径后触发一次前缓冲抓图并自动删触发文件 |
| `SOLION_BACKEND` | `auto` | `auto`、`disp2`、`drm`、`fbdev`、`headless`（兼容 `SLINT_DISP2_BACKEND`） |
| `SOLION_BACKEND_NO_FB0` | `0` | 设为 `1`/`true` 禁止 `auto` 回退 `/dev/fb0` |
| `SOLION_PRESENT_MODE` | `direct` | `direct`（`DirectDmaBuf`）或 `shadow`（`ShadowDirty`） |
| `SOLION_ROTATION` | `0` | `0` / `90` / `180` / `270`，联动画面与触摸坐标 |
| `MYGO_NATIVE_SOLION` / `SOLION_REQUIRE_NATIVE` | 自动 / `0` | 指定 `libsolion.{so,dylib}` 路径与强制原生加载 |

## 开源协议

双协议授权，任选其一：[MIT License](LICENSE-MIT) | [Apache License, Version 2.0](LICENSE-APACHE)
