# Solion

**面向全志 T113 / A133 与通用 Linux 5.x 开发板的通用嵌入式显示、零拷贝合成、异步数据管道与输入引擎**

*Universal embedded display, zero-copy DMA-BUF compositor, demand-gated hardware VSync (`58.6 Hz` T113 lock), bidirectional DMA cache coherency, rolling P50/P95/Max telemetry, wait-free async data pipeline, SWAR/AVX2 2D raster, and pure-`libc` `evdev` input engine — decoupled for **Mygo** (Go, zero-CGO `purego`), **Slint `=1.19.1`**, and custom **Rust / Tokio / C / C++ / Zig** UIs (`zero linuxfb` on Disp2/DRM).*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Mygo](https://img.shields.io/badge/Mygo-zero--CGO%20purego-10b981.svg)](#快速接入-mygogo)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1%20optional-0ea5e9.svg)](#快速接入-slint-1191)
[![Targets](https://img.shields.io/badge/Linux%205.x-armv7--musl%20%7C%20aarch64--musl%20%7C%20x86__64-6366f1.svg)](#多架构交叉编译)

---

## v0.7.0 诊断自检（Doctor）、遥测预算与升级 / PR 门禁

### 1. 一键诊断与遥测检查工具（`solion_doctor`）
零 Slint 依赖，可在板端或 CI 直接排查显示/DMA-BUF/G2D/输入节点、环境变量拼写、零 `/dev/fb0` 占用、飞行记录仪日志及内存自检：

```bash
# 运行环境探测 + 7 项内存自检 + 合成 30 帧 60Hz 预算校验
cargo run --no-default-features --features capi --example solion_doctor -- --budget-check

# 导出结构化 JSON（也支持 C-ABI solion_doctor_json / Go solion.RunDoctor）
cargo run --no-default-features --features capi --example solion_doctor -- --json

# 校验板端导出的 /tmp/solion-stats.json 是否超预算，并检查有界 JSONL 飞行日志
cargo run --no-default-features --features capi --example solion_doctor -- --inspect-stats /tmp/solion-stats.json --inspect-logs /tmp/solion-events.jsonl

# 打印当前进程内飞行记录仪（最近 256 条）
cargo run --no-default-features --features capi --example solion_doctor -- --dump-logs
```

### 2. 全芯片压榨加速（v0.7.0，零空闲唤醒、零强依赖）
- **32 位 Cortex-A7 (`armv7`) 与 ARM64 (`aarch64`) 实机级 NEON SIMD**：`armv7-unknown-linux-musleabihf` 通过运行时 `getauxval(AT_HWCAP) & 4096` 门控 + `.fpu neon` 内联汇编（零编译警告、寄存器 `vpush`/`vpop` 完整保护）驱动混色与 BGRA 差分；`aarch64` 使用 `vqaddq_u8` 简化混色并新增 `blit_alpha_row_neon`；`x86_64` 新增 AVX2 `blit_alpha_row_avx2`（`>= 32 px` 长行开启，小字形保持快跳过）。
- **零空闲唤醒行带线程池（`src/parallel.rs`）**：面积 `>= 98,304 px`（约 `1024×600` 的 16%）时才唤醒 `Condvar` 休眠工作线程并行清屏/填充/差分拷贝；`SOLION_THREADS=1` 时零线程创建，空闲期 `0.0/s` 唤醒。
- **Sunxi `/dev/g2d` 硬件 2D 卸载与安全降级（`src/g2d.rs`）**：对接 Linux 5.4 `G2D_CMD_BITBLT_H (0x55)` / `G2D_CMD_FILLRECT_H (0x56)` DMA-BUF 接口（`SOLION_G2D=auto|on|off`，默认阈值 `16,384 px`），连续 2 次 `ENOTTY`/`EINVAL`/`ENOSYS` 自动关闭并写入飞行日志，无感回退 CPU SIMD/SWAR。
- **DE2 硬件缩放与预热**：支持 `SOLION_RENDER_SIZE=WxH` 以低分辨率渲染后由全志 DE2 硬件缩放器直出面板；`IonBuffer::map_dmabuf` 在 Linux 上执行 `POSIX_MADV_WILLNEED` 预热缺页。
- **有界飞行记录仪日志（`src/flight_log.rs`）**：256 条固定上限内存环形缓冲，自动桥接 `tracing` 与可选 `SOLION_LOG` 标准错误输出；慢帧（`> 16.67 ms`）按 `1s` 限频记录；非无头后端随遥测周期原子落盘 `/tmp/solion-events.jsonl`（默认上限 `128 KiB`）；导出 C-ABI `solion_logs_json` / `solion_log_write` 与 Go `WriteLog` / `LogsJSON` / `RecentLogs`。

### 2. 升级与提交 PR 前一键全量检查
```bash
# Linux 原生或 CI 环境
./scripts/pr_check.sh

# macOS 开发机一键同步至远程 Linux 编译测试机（.60）
SOLION_REMOTE_HOST=luwen@192.168.0.60 ./scripts/pr_check.sh
```
内置自动化护栏：
- **`.github/workflows/ci.yml`**：PR / Push 自动跑格式、三档 `clippy -D warnings`、全部测试、`solion_doctor --budget-check`、三架构 `musl` 交叉编译与 `Mygo` 原生 `purego` E2E 测试。
- **`tests/upgrade_and_diagnostics_gate.rs`**：锁定 C-ABI v2 结构体大小与字段偏移（`32/16/24/56`），运行 10,000 次固定种子差分属性测试校验 SIMD/SWAR 与滚动搬移，并校验 `InputStats` 与遥测预算告警。
- **`tests/slint_upgrade_contract.rs`**：升级 Slint 版本时自动守护静帧跳过、单控件局部脏区重绘（`< 1/6` 全屏）、触控回弹抑制与 `60 Hz` 遥测预算。
- **`.github/pull_request_template.md`**：标准中文 PR 检查清单。

### 3. 增强遥测字段（完全向后兼容 `solion-stats.json`）
在原有字段基础上新增：`version`、`health`（`healthy` / `degraded` / `critical`）、`uptime_ms`、`skip_ratio_permille`、`slow_frames_over_16ms`、`avg_dirty_bytes`、`vsync_active`、`vsync_transitions`、`jitter_us`（`min/p50/p95/max`）、`input`（`devices`、`raw_events`、`emitted_events`、`touch_bounces`、`touch_jitter`、`key_bounces`、`predicted_moves`、`hotplug_rescans`），以及全芯片运行指标 `simd_tier`、`worker_threads`、`parallel_jobs`、`g2d_available`、`g2d_ops`、`g2d_fallbacks`、`log_seq`；支持 C-ABI `solion_telemetry_json` 与 Go `eng.TelemetrySnapshot()` 免落盘读取。

---

## v0.6.0 核心升级（五层防抖 + 流畅性全面提速 + 并发安全修复）

### 1. 五层工业级防抖与滞回（零阻塞、零额外线程、空闲 `0.0/s` 唤醒）
- **触控防抖与坐标死区**：默认抑制抬起后 `35 ms` / `12 px` 内的同点触点回弹（防止接触器/逆变器干扰造成误双击），异点点击与拖出半径立即生效；静止按住与双指滚动应用 `±2 px` 滞回死区，消除 ADC 微抖动。
- **机械按键与鼠标键防抖**：对 GPIO 按键、USB 键盘与鼠标微动开关做 `20 ms` 内联零分配防抖，首沿零延迟响应，`8 ms` 超短脉冲经 `ppoll` 定时补发抬起，绝不卡键。
- **`/dev/input` 热插拔防抖**：合并 `udev` 短时间内的 `IN_CREATE`/`IN_ATTRIB` 突发事件（默认 `50 ms` 静默期，上限 `250 ms`），只扫一次设备节点，避免权限未就绪导致的漏开。
- **硬件 VSync 开关滞回**：`VsyncHysteresis` 忽略间隔 `> 60 ms` 的孤立 `500 ms` / `1 s` 业务与时钟刷新（空闲 `0` 次 VSync ioctl）；对 `30–60 fps` 跑马灯/动画连续锁定开启，静止 `150 ms` 后一次性关闭，零开关抖动。
- **异步数据管道与请求防抖**：`DataPipe` 新增基准锚定死区滞回（`publish_with_deadband`）与首尾防抖（`publish_throttled` / `DataHub::bind_pipe_debounced` / Go `PublishDebounced` / C-ABI `solion_pipe_publish_debounced`）；`AsyncFetcher` 新增静默期请求合并（`spawn_debounced` / `NewDebouncedAsyncFetcher`），快速切页或输搜索词只执行最后一次查询。

### 2. 流畅性六维优化（消除拍频卡顿、伪 uevent 失锁、I/O 抖动与行级碎矩形）
- **1-Euro 自适应亚像素触控滤波与 VSync 相位重采样（`TouchMotionFilter`）**：以无偏物理速度 + EMA 群延迟补偿消除 `100 Hz` 触控与 `58.6 Hz` LCD 之间的拍频锯齿（理想匀速滑动基准下 P95 步长误差从 `4.239 px` 降至 `< 0.001 px`），按下/抬起零延迟，可用 `SOLION_TOUCH_SMOOTH=0` 关闭。
- **抗伪 uevent 硬件 VSync 锁存与相位栅格重锁**：`Disp2Display` 仅认匹配 `VSYNC<screen_id>=<ts>` 的事件，过滤无关 USB/电池 netlink 包；按剩余周期等待避免多等一帧，连续 3 次静默自动降级防卡死；`FramePacer` 在重帧超时后严格吸附回 VSync 相位栅格（`0 ns` 相位漂移）。
- **脏区行带合并、ARM64 NEON SIMD 与原地滚动搬移**：`diff_copy_packed_bytes` 按最多 `2 px` 间隙合并成 `1–4` 个行带（不再每帧逐行调用 600 次 `add`）；`diff_copy_to_surface` 增加 8 像素首尾快跳过；为 `aarch64` 补齐 NEON 混色与 RGBA/BGRA 差分比对；新增 `Canvas2d::scroll_rect_expose` 原地重叠安全搬移像素，仅重画新露出的窄条。
- **运动期遥测 I/O 延后与帧抖动诊断**：`TelemetrySnapshot` 新增 `jitter_us`（`min/p50/p95/max`），`maybe_flush_stats()` 在连续运动期间延后磁盘写入（最长 3× 间隔兜底），静止后立刻落盘。
- **`Mygo` 事件循环 60Hz 帧率合并**：`RunLegacyTester` / `RunPointTester` 立即接收全部 `120–250 Hz` 触控位移不丢像素，并按 `60 Hz` 节拍合并提交渲染，退出前补刷最后一帧；同步修复 `solion_inject_touch_test` 跨 goroutine 并发注入的竞态隐患（改为互斥队列 + `eventfd` 唤醒）。

---

## v0.5.0 核心能力（面向 `.86` 现场实测问题 + 异步数据管道解耦）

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

| 指标项 | 旧基准 | `solion v0.6.0` | `solion v0.7.0`（全芯片并行） |
| --- | --- | --- | --- |
| 默认像素缓冲堆内存（`1024×600`） | `2,400.0 KB` | `0.0 KB` | **`0.0 KB`** |
| 空闲期每秒定时唤醒 | `62.5 次/秒` | `0.0 次/秒` | **`0.0 次/秒`** |
| 60 FPS 调度精度（10 万帧抖动） | `58.82 FPS` | `60.00 FPS`（`0 ns`） | **`60.00 FPS`（`0 ns` + 重帧吸附 VSync 栅格）** |
| `100 Hz -> 58.6 Hz` 匀速滑动拍频误差（P95） | `4.239 px` | `0.000 px` | **`0.000 px`（合成匀速模型）** |
| 256 字形贴图 `glyph_256_blit` | `228.2 us` | `66.9 us` | **`80.9 us`（`2.82x`）** |
| 无关输入门控跳过 `unnecessary_render_skip` | `2,128.7 us` | `11.90 us` | **`12.72 us`（`167x`）** |
| Slint `1024×600` 整帧 / 局部进度条 | `2,128.7 us` | `1,830.8 / 53.5 us` | **`1,853.0 / 57.5 us`** |
| 24 行 BMS 页整帧 / 局部状态灯 | `1,216.0 us` | `732.6 / 41.4 us` | **`758.3 / 46.5 us`（`1.60x / 26.1x`）** |
| 通用 `Canvas2d` 整屏重绘 | — | `530.8 us` | **`458.2 us`（`1.16x` 提速）** |
| Mygo 整屏无变更差分跳过 `mygo_rgba_skip_us` | — | `175.5 us` | **`63.5 us`（`2.76x` 提速）** |
| Mygo `240×40` 局部 HUD（RGBA / BGRA） | — | `5.7 / 5.3 us` | **`5.8 / 5.4 us`** |
| `Canvas2d` `976×434` 滚动搬移 | `150.9 us` | `131.0 us` | **`130.5 us`（`1.16x`）** |
| `DataPipe` 无锁 publish + poll 延迟 | — | `78.0 ns` | **`78.0 ns`** |
| `solion_doctor` 内存自检（7 项，release） | — | — | **`99 us`（PASS）** |
| Rust / Go（`SOLION_REQUIRE_NATIVE=1`）测试 | — | `34/34` / `6/6` | **`43/43`（33 unit + 10 int）/ `7/7`（`0.457s`）** |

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
| `SOLION_TOUCH_DEBOUNCE_MS` | `35` | 触控抬起后同点回弹防抖窗口（毫秒，`0` 关闭） |
| `SOLION_TOUCH_BOUNCE_PX` | `12` | 触控同点回弹判定半径（物理像素） |
| `SOLION_TOUCH_JITTER_PX` | `2` | 触控静止与双指滚动滞回死区（物理像素） |
| `SOLION_KEY_DEBOUNCE_MS` | `20` | GPIO/USB 按键与鼠标微动开关防抖窗口（毫秒，`0` 关闭） |
| `SOLION_HOTPLUG_DEBOUNCE_MS` | `50` | `/dev/input` `inotify` 热插拔合并静默期（毫秒，`0` 关闭） |
| `SOLION_TOUCH_SMOOTH` | `1` | `1-Euro` 亚像素触控平滑与 VSync 相位重采样（`0`/`false` 关闭） |
| `SOLION_G2D` / `SOLION_G2D_MIN_PX` | `auto` / `16384` | Sunxi `/dev/g2d` 硬件 2D 卸载策略（`auto`/`on`/`off`）与最小像素阈值 |
| `SOLION_THREADS` | 自动（`1..=4`） | 行带并行工作线程数（`1` 时零后台线程） |
| `SOLION_RENDER_SIZE` | 同面板尺寸 | 如 `800x480`，由全志 DE2 硬件缩放直出物理面板 |
| `SOLION_LOG` | `off` | 飞行记录仪 stderr 输出级别（`debug`/`info`/`warn`/`error`/`off`） |
| `SOLION_LOG_PATH` | `/tmp/solion-events.jsonl` | 原子有界 JSONL 飞行日志路径（默认上限 `128 KiB`，`headless` 默认关闭） |
| `MYGO_NATIVE_SOLION` / `SOLION_REQUIRE_NATIVE` | 自动 / `0` | 指定 `libsolion.{so,dylib}` 路径与强制原生加载 |

## 开源协议

双协议授权，任选其一：[MIT License](LICENSE-MIT) | [Apache License, Version 2.0](LICENSE-APACHE)
