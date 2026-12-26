# Solion

**面向全志 T113 / A133 与通用 Linux 5.x 开发板的通用嵌入式显示、零拷贝合成与输入引擎**

*Universal embedded display, zero-copy DMA-BUF compositor, SWAR/AVX2 2D raster, 60.00 Hz `ppoll` pacer, and pure-`libc` `evdev` input engine — decoupled for **Mygo** (Go, zero-CGO `purego`), **Slint `=1.19.1`**, and custom **Rust / C / C++ / Zig** UIs (`zero linuxfb` on Disp2/DRM).*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Mygo](https://img.shields.io/badge/Mygo-zero--CGO%20purego-10b981.svg)](#快速接入-mygogo)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1%20optional-0ea5e9.svg)](#快速接入-slint-1191)
[![Targets](https://img.shields.io/badge/Linux%205.x-armv7--musl%20%7C%20aarch64--musl%20%7C%20x86__64-6366f1.svg)](#多架构交叉编译)

---

## v0.4.0 解耦架构：一套底座，多框架通用

Solion 已从单一 Slint 后端解耦为 **零 UI 框架依赖的核心引擎** + **可插拔框架适配层**：

```text
                    ┌──────────────────────────────────────────┐
                    │         上层 UI / 渲染器（按需选用）         │
                    │  Mygo (Go)  │  Slint 1.19.1  │ C/Zig/Rust│
                    └──────┬──────┴────────┬───────┴─────┬─────┘
                           │               │             │
            purego 零 CGO  │  feature=slint│  feature=capi
                           ▼               ▼             ▼
          bindings/mygo (Go)   SolionWindowAdapter   solion::capi
          mygo-plugin.json     SolionPixelBuffer     solion-capi (603KB .so)
          RunLegacy/PointTester SolionPlatform
                           │               │             │
                           └───────────────┴──────┬──────┘
                                                  ▼
               ┌────────────────────────────────────────────────────┐
               │       Solion Core (--no-default-features)          │
               │  零 Slint / 零 fontique / 仅 5 个轻量依赖            │
               │  • DisplaySurface: Disp2(ION/dma-heap) -> DRM -> fb│
               │  • FrameComposer: DirectDmaBuf / ShadowDirty 差分   │
               │  • Canvas2d: AVX2/SWAR 混色 · 圆角 · 字形 · RGBA/BGRA│
               │  • InputManager: MT-B / MT-A(gt9xx) / 单点 / 键盘    │
               │  • FramePacer: 60.00 Hz 零漂移 + ppoll 零空转休眠    │
               └────────────────────────────────────────────────────┘
```

### Feature 与产物矩阵

| 使用方式 | Cargo 依赖 / 命令 | 是否包含 Slint / fontique | 说明 |
| --- | --- | --- | --- |
| 默认完整版（向后兼容 v0.1–v0.3） | `solion`（`default = ["slint", "capi"]`） | 是 | 同时提供通用底座、C-ABI 与 Slint `=1.19.1` 后端 |
| 纯通用 Rust 核心 | `solion = { default-features = false }` | **否（0 个）** | 仅 `bytemuck` / `libc` / `memmap2` / `thiserror` / `tracing` |
| 纯 C-ABI 动态/静态库（Mygo / C / Zig） | `cargo build --release -p solion-capi` | **否（0 个）** | 产出 `libsolion.so`（`603 KB`）与 `libsolion.a`，全导出函数带 `catch_unwind` |

---

## 快速接入 Mygo（Go）

`bindings/mygo` 提供 **零 CGO** `purego` 绑定（符合 Mygo `mygo-plugin.json` 本地路径规范，`"cargo": "./native"`），同时兼容新旧两代 Mygo `ui.Tester` 接口与 `platform.Surface` / `platform.DamageSurface`：

- 替代全志板端 `linuxfb_linux.go` + 整屏 `copyRGBAtoBGRA` 拷贝：改走 **Disp2 + ION/dma-heap 双缓冲 + AVX2/SWAR 差分上传**，重复静止帧零翻页。
- `LegacyTester`：直接匹配 `Mygo v0.7.x`（如 `A133BMS/mygo-ui` 的 `*ui.Tester`）。
- `PointTester[P ~struct{ X, Y float32 }]`：泛型直接匹配最新版 `Mygo`（带 `ui.Point` 的 `*ui.Tester`）。

```go
package main

import (
    "context"
    "os/signal"
    "syscall"

    "github.com/egoist/mygo/ui"
    solion "github.com/iwen-conf/solion/bindings/mygo"
)

func runOnBoard(view func()) error {
    eng, err := solion.Open(solion.Config{
        Backend:     solion.BackendAuto,         // Disp2 -> DRM/KMS -> fbdev
        PresentMode: solion.PresentDirectDmaBuf, // 默认零阴影堆缓冲
        TargetFPS:   60,
    })
    if err != nil {
        return err
    }
    defer eng.Close()

    ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
    defer stop()

    // 旧版 Mygo v0.7.x (如 A133BMS/mygo-ui)：
    // tester := ui.NewTester(view, 1024, 600)
    // return solion.RunLegacyTester(ctx, eng, tester, solion.LoopOptions{TargetFPS: 60})

    // 最新版 Mygo (ui.Point)：
    tester := ui.NewTester(view, 1024, 600)
    return solion.RunPointTester[ui.Point](ctx, eng, tester, solion.LoopOptions{TargetFPS: 60})
}
```

> 若通过 `SOLION_REQUIRE_NATIVE=1` 强制走原生库，`Open` 在找不到 `libsolion.{so,dylib}` 时直接报错；在无预编译动态库的开发机测试 `BackendHeadless` 时会自动走纯 Go 无头回退。

---

## 快速接入通用 Rust 2D / 自定义渲染器

```toml
[dependencies]
solion = { git = "https://github.com/iwen-conf/solion", tag = "v0.4.0", default-features = false }
```

```rust
use solion::{
    DamageRegion, DisplayBackend, FrameComposer, PremulColor, PresentMode, Rect, SolionConfig,
    SolionRunner,
};

let cfg = SolionConfig {
    backend: DisplayBackend::Auto,
    present_mode: PresentMode::DirectDmaBuf,
    ..Default::default()
};
let mut runner = SolionRunner::open(cfg)?;
runner.composer.render_canvas(None, |cv| {
    cv.clear(PremulColor::opaque(10, 18, 38));
    cv.draw_rounded_rect([24, 24, 1000, 110], [12; 4], PremulColor::opaque(22, 34, 62));
    cv.fill_rect(Rect::new(40, 140, 300, 120), PremulColor::from_rgba(14, 165, 233, 160));
    DamageRegion::full(cv.width as u32, cv.height as u32)
})?;
```

也可直接调用 `runner.present_rgba(...)` / `runner.present_bgra(...)` 对接 `tiny-skia`、`embedded-graphics` 或自研帧缓冲。

---

## 快速接入 Slint `=1.19.1`

```toml
[dependencies]
solion = { git = "https://github.com/iwen-conf/solion", tag = "v0.4.0" }
slint = { version = "=1.19.1", default-features = false, features = ["compat-1-2", "std", "renderer-software"] }
```

```rust
use solion::{DisplayBackend, PresentMode, RenderingRotation, SolionPlatformBuilder};

let platform = SolionPlatformBuilder::new()
    .with_display_backend(DisplayBackend::Auto)
    .with_present_mode(PresentMode::DirectDmaBuf)
    .with_rotation(RenderingRotation::NoRotation)
    .with_touch_swap_xy(false)
    .with_target_fps(60)
    .build()?;

i_slint_core::platform::set_platform(Box::new(platform))?;
```

---

## 快速接入 C / C++ / Zig FFI

完整 ANSI C 头文件内嵌于 `solion::capi::C_HEADER`（ABI 版本 `SOLION_ABI_VERSION = 1`），全部函数仅传递标量与指针，兼容 32 位 `linux/arm`（T113）、64 位 `linux/arm64`（A133/RK3506）与 `amd64`：

- 生命周期：`solion_abi_version`、`solion_open`、`solion_close`、`solion_dimensions`、`solion_backend_name`
- 事件循环：`solion_wake`、`solion_request_quit`、`solion_poll_events`、`solion_wait_and_poll`
- 差分提交：`solion_present_rgba`、`solion_present_bgra`、`solion_front_pixels_copy`、`solion_flip_count`
- 诊断测试：`solion_inject_touch_test`、`solion_last_error`

---

## 四级显示通道与输入兼容

| 优先级 | 通道 | 适用板卡 / 内核 | 说明 |
| --- | --- | --- | --- |
| 1 | `Disp2Display`（`/dev/disp`） | 全志 T113 / D1 / A133 / H616 / T507 | **T113 下严格零 `/dev/fb0`**；8 字节对齐 `disp_layer_config2`；自动探测 `/dev/ion` 多 heap 及 Linux 5.6+ `/dev/dma_heap/*` |
| 2 | `DrmDumbDisplay`（`/dev/dri/card0..3`） | 通用 Linux 5.x KMS 板卡 | 纯 `libc` 双缓冲 dumb-buffer，零 `libdrm` C 依赖 |
| 3 | `LinuxFbFallbackDisplay`（`/dev/fb0`） | 无 Disp2 也无 DRM 的老旧板卡 | 设 `SOLION_BACKEND_NO_FB0=1` 可硬禁用；支持 32/24/16bpp 及双页 `FBIOPAN_DISPLAY` |
| 4 | `HeadlessDisplay` | CI / 开发机无屏幕环境 | 通过 `SOLION_BACKEND=headless` 或 `SOLION_HEADLESS=WxH` 启用 |

- **触摸与键盘**：支持 MT-B、MT-A（修复 T113 `gt9xxnew_ts` 抬手空包卡死）、Single-Touch、防加速度计误触、`swap_xy` + `0/90/180/270` 软旋转联动、零 `xkbcommon` 的 GPIO/USB 键盘映射、`event0..63` `inotify` 零轮询热插拔，以及 `ppoll` `ENOSYS` 自动降级 `poll`。

---

## 实测数据（`luwen@192.168.0.60`，x86_64 Linux release）

> 全志 T113 / A133 实体板端实测尚未执行（`NOT_RUN`），将交叉编译产物上板即可采集真机耗时。

### 1. Slint `=1.19.1` 基准（`t113_bench --bench`，对比 `v0.3.0` 零回退）

| 指标项 | 旧基准（`linuxfb` / 全屏拷 / 17ms 轮询） | `solion v0.3.0` | `solion v0.4.0` |
| --- | --- | --- | --- |
| 默认像素缓冲堆内存（`1024×600`） | `2,400.0 KB` | `0.0 KB` | **`0.0 KB`** |
| 空闲期每秒定时唤醒 | `62.5 次/秒` | `0.0 次/秒` | **`0.0 次/秒`** |
| 目标 60 FPS 调度精度（10 万帧抖动） | `58.82 FPS` | `60.00 FPS`（`0 ns` 漂移） | **`60.00 FPS`（`0 ns` 漂移）** |
| 双页脏区规划 `damage_plan_2page` | `953.8 ns` | `25.3 ns` | **`31.5 ns`（`30.3x`）** |
| 1024px 半透明填充 `span_blend_1024px` | `1,312.8 ns` | `424.3 ns` | **`428.1 ns`（`3.07x`）** |
| 256 字形贴图 `glyph_256_blit` | `228.8 us` | `64.6 us` | **`66.9 us`（`3.42x`）** |
| 无关输入门控跳过 `unnecessary_render_skip` | `2,139.2 us` | `11.95 us` | **`12.36 us`（`173x`）** |
| 强制静止跳过 `forced_skip_us` | `2,139.2 us` | `26.50 us` | **`27.04 us`（`79x`）** |
| Tab 0 宽进度条+HUD 更新 `partial_bar_us` | `2,139.2 us` | `54.2 us` | **`55.5 us`（`38.5x`）** |
| Tab 0 全屏重绘（Amdahl 上限） | `2,139.2 us` | `1,927.7 us` | **`1,961.3 us`（`1.09x`）** |
| 24 行 BMS 页整帧 / 状态灯局部更新 | `1,229.5 us` | `739.1 / 41.8 us` | **`750.0 / 43.0 us`（`1.64x / 28.6x`）** |

### 2. 零 Slint 通用 `Canvas2d` 与 Mygo `RGBA`/`BGRA` 差分基准（`universal_mygo_demo --bench`，`1024×600`）

| 场景 | 中位耗时 | 说明 |
| --- | --- | --- |
| `canvas2d_full_us` | **`522.7 us`** | 整屏清屏 + 圆角卡片 + 半透明大矩形（`DirectDmaBuf`） |
| `mygo_rgba_skip_us` | **`173.8 us`** | 整帧 `2.4 MB` RGBA 扫描比对无变化后零翻页跳过（AVX2） |
| `mygo_rgba_hud_diff_us` | **`6.1 us`** | `240×40` Mygo `*image.RGBA` 局部 HUD 通道转换与差分上传 |
| `mygo_bgra_hud_diff_us` | **`6.0 us`** | `240×40` Mygo `DamageSurface` BGRA 局部差分上传 |

### 3. 自动化测试

- Rust：`12` 单元测试 + `2` 通用/Mygo 管线 + `1` C-ABI 全生命周期 + `2` Slint 管线 = **`17/17` 通过**（`--no-default-features` 下 `14/14` 通过）。
- Go（`bindings/mygo`，`CGO_ENABLED=0`）：`SOLION_REQUIRE_NATIVE=1` 直连 `libsolion.so` 实测 **`3/3` 通过（`0.126s`）**。

---

## 环境变量说明（优先 `SOLION_*`，向后兼容 `SLINT_*`）

| 环境变量 | 兼容别名 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `SOLION_BACKEND` | `SLINT_DISP2_BACKEND` | `auto` | `auto`、`disp2`、`drm`、`fbdev`、`headless` |
| `SOLION_BACKEND_NO_FB0` | `SLINT_BACKEND_NO_FB0` | `0` | 设为 `1`/`true` 时禁止 `auto` 回退到 `/dev/fb0` |
| `SOLION_PRESENT_MODE` | `SLINT_DISP2_PRESENT_MODE` | `direct` | `direct`（`DirectDmaBuf`）或 `shadow`（`ShadowDirty`） |
| `SOLION_SCREEN` / `CHANNEL` / `LAYER` / `ZORDER` | `SLINT_DISP2_*` | `0 / 1 / 1 / 20` | 覆盖 Disp2 屏幕与图层参数 |
| `SOLION_SIZE` / `SOLION_HEADLESS` | `SLINT_DISP2_SIZE` / `SLINT_HEADLESS` | 自动探测 | 指定分辨率 `WxH` |
| `SOLION_ROTATION` | `SLINT_DISP2_ROTATION` | `0` | `0` / `90` / `180` / `270`，联动画面与触摸坐标 |
| `SOLION_INPUT_DEVICES` | `SLINT_INPUT_DEVICES` | 自动发现 | 逗号分隔输入节点路径 |
| `SOLION_INPUT_SWAP_XY` / `INVERT_X` / `INVERT_Y` | `SLINT_INPUT_*` | `0` | 触摸轴交换与翻转 |
| `SOLION_TOUCH_MIN_X/MAX_X/MIN_Y/MAX_Y` | `SLINT_TOUCH_*` | 设备上报值 | 覆盖触摸标定范围 |
| `SOLION_SHOW_CURSOR` | `SLINT_SHOW_CURSOR` | `1` | 设为 `0`/`false` 禁用软件光标 |
| `SOLION_LOG_EVERY` | `SLINT_DISP2_LOG_EVERY` | 关闭 | 每 `N` 帧打印遥测日志 |
| `MYGO_NATIVE_SOLION` / `SOLION_LIB_PATH` | — | 自动搜索 | 显式指定 `libsolion.{so,dylib}` 路径 |
| `SOLION_REQUIRE_NATIVE` | — | `0` | 设为 `1` 时禁止无头纯 Go 回退 |

---

## 多架构交叉编译

已在远端 `.60` 验证通过：

```bash
# 完整 Rust crate（含 Slint）三端 musl check
cargo check --target armv7-unknown-linux-musleabihf --target aarch64-unknown-linux-musl --target x86_64-unknown-linux-musl

# 零 Slint C-ABI（solion-capi）三端 musl check & 动态库（x86_64: 603 KB, arm64-gnu: 439 KB）
cargo check -p solion-capi --target armv7-unknown-linux-musleabihf --target aarch64-unknown-linux-musl --target x86_64-unknown-linux-musl
cargo build --release -p solion-capi
cargo zigbuild --release -p solion-capi --target aarch64-unknown-linux-gnu

# Mygo Go 绑定零 CGO 交叉编译（32 位 ARMv7 T113 & 64 位 ARM64 A133）
cd bindings/mygo
GOOS=linux GOARCH=arm CGO_ENABLED=0 go test -c -o /tmp/solion_mygo_armv7.test .
GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go test -c -o /tmp/solion_mygo_arm64.test .
```

## 开源协议

双协议授权，任选其一：[MIT License](LICENSE-MIT) | [Apache License, Version 2.0](LICENSE-APACHE)
