# Solion

**面向全志 T113 与通用 Linux 5.x 开发板的 Slint `=1.19.1` 高性能平台后端**

*Sunxi Disp2 (`ION` + `dma-heap`) / DRM/KMS / fbdev platform backend for Slint `=1.19.1` — zero `/dev/fb0` on T113, zero C build dependencies, zero-copy `DirectDmaBuf` default, exact 60.00 Hz `ppoll` pacing, and CPUI-style SWAR/AVX2 rendering fast paths.*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1-0ea5e9.svg)](https://slint.rs)
[![Targets](https://img.shields.io/badge/Linux%205.x-armv7--musl%20%7C%20aarch64--musl%20%7C%20x86__64-10b981.svg)](#多架构交叉编译)

---

## v0.3.0 兼容性全景升级（零性能/内存/帧率回退）

在保持 **`0.0 KB` 默认阴影像素堆内存、`0.0 次/秒` 空闲唤醒、精准 `60.00 FPS`（10 万帧漂移 `0 ns`）** 的前提下，打通 T113 与通用 Linux 5.x 开发板兼容矩阵：

### 1. 四级自适应显示通道（`DisplayBackend::Auto`）

| 优先级 | 通道 | 适用板卡 / 内核 | 说明 |
| --- | --- | --- | --- |
| 1 | `Disp2Display`（`/dev/disp`） | 全志 T113 / D1 / A133 / H616 / T507（Linux 5.4 / 5.10 / 5.15） | **T113 下严格零 `/dev/fb0`**；`#[repr(C, align(8))]` 对齐图层结构；自动探测 `/dev/ion` 多 heap（`system -> cma -> carveout -> system_contig`），无 `/dev/ion` 时自动切换 Linux 5.6+ `/dev/dma_heap/{system,linux,cma,reserved}` |
| 2 | `DrmDumbDisplay`（`/dev/dri/card0..3`） | 通用 Linux 5.x KMS 板卡（RK3568 / RK3588 / i.MX8 / x86 IPC 等） | 纯 `libc` 双缓冲 dumb-buffer（零 `libdrm` C 依赖、零 `/dev/fb0`），支持冷启动 CRTC 解析与任意硬件行对齐 `pitch` |
| 3 | `LinuxFbFallbackDisplay`（`/dev/fb0`） | 无 Disp2 也无 DRM 的老旧 Linux 5.x 板卡 | 设 `SLINT_BACKEND_NO_FB0=1` 可硬禁用；支持 `32bpp ARGB/XRGB/ABGR/BGRA`、`24bpp RGB888/BGR888`、`16bpp RGB565/BGR565` 及任意位域，双页 `yres_virtual >= 2 * yres` 自动走 `FBIOPAN_DISPLAY` |
| 4 | `HeadlessDisplay` | CI / 开发机无屏幕环境 | 通过 `SLINT_DISP2_BACKEND=headless` 或 `SLINT_HEADLESS=WxH` 启用 |

### 2. 全志 T113 与 Linux 5.x 输入兼容（零 `xkbcommon`）

- **触摸协议全覆盖**：独立支持 **MT Protocol B**、**MT Protocol A**（修复 T113 `gt9xxnew_ts` 抬手发空 `SYN_MT_REPORT + SYN_REPORT` 导致按住卡死的兼容问题）、以及 **Single-Touch** 电阻/单点屏；部分厂商 Type-B 驱动漏发 `MT_ID = -1` 仅发 `BTN_TOUCH = 0` 时同样安全释放。
- **防加速度计误触**：单点 `ABS_X/Y` 设备必须同时声明 `BTN_TOUCH` / `BTN_LEFT` / `BTN_TOOL_PEN`，彻底避免把 `mma8452`/`sc7a20`/`mpu6050` 等传感器误认成触摸屏。
- **坐标容错与旋转联动**：兼容 `EVIOCGABS` 返回 `min == max == 0` 的驱动；支持 `swap_xy` 与 `0/90/180/270` 软旋转（同步作用于 Slint `SoftwareRenderer` 与触摸坐标）。
- **物理按键 / GPIO Keys / USB 键盘**：直接将 `EV_KEY` 映射为 Slint `KeyPressed` / `KeyPressRepeated` / `KeyReleased`（方向键、回车、Esc、Tab、退格、Delete、Home/End、PageUp/Down、F1–F12 及大小写 ASCII / 符号）。
- **节点上限翻倍与显式指定**：自动扫描扩展至 `0..64`（`event0..63`），并支持 `SLINT_INPUT_DEVICES=/dev/input/touchscreen0,...`；Linux 下通过 `inotify` 零轮询监听热插拔，无 `inotify` 时自动回退 3 秒轮询。

### 3. Slint `=1.19.1` 与 Linux 5.x 内核兼容加固

- **静态 `musl` 系统字体自动发现**：未传内存字体且未设 `SLINT_FONT_PATH` 时，启动阶段自动扫描 `/usr/share/fonts`、`/usr/local/share/fonts`、`/oem`、`/userdata`（深度 <= 3，最多加载 2 个 `.ttf`/`.ttc`/`.otf`），解决静态 `musl` 无法 `dlopen("libfontconfig.so.1")` 导致的无字问题。
- **剪贴板与事件循环重入**：完整实现 `DefaultClipboard` 与 `SelectionClipboard` 内存剪贴板；`run_event_loop` 退出时自动复位 `quit` 标志，支持弹窗/多窗口顺序多次 `.run()`。
- **贴图快路径扩展**：在 `AlphaMap` 字形、`Rgb`、`RgbaPremultiplied` 之外新增非预乘 `Rgba` 与 `alpha < 255` 透明贴图 SWAR 快路径。
- **`ppoll` -> `poll` 兜底**：裁剪内核或 `seccomp` 返回 `ENOSYS` 时自动平滑降级为 `libc::poll`。

---

## 实测数据（`luwen@192.168.0.60`，x86_64 Linux release，对比 `v0.2.0` 零回退）

> 全志 T113 实体板端实测尚未执行（`NOT_RUN`），将交叉编译产物 `t113_bench` 放到板端执行即可采集真机耗时。

| 指标项 | 旧基准（`linuxfb` / 全屏拷 / 17ms 轮询） | `solion v0.2.0` | `solion v0.3.0` | 结论 |
| --- | --- | --- | --- | --- |
| 默认后端像素缓冲堆内存（`1024×600`） | `2,400.0 KB` | `0.0 KB` | **`0.0 KB`** | 零回退 |
| 空闲期每秒定时唤醒 | `62.5 次/秒` | `0.0 次/秒` | **`0.0 次/秒`** | 零回退 |
| 目标 60 FPS 调度精度（10 万帧抖动） | `58.82 FPS` | `60.00 FPS`（`0 ns` 漂移） | **`60.00 FPS`（`0 ns` 漂移）** | 零回退 |
| 双页脏区规划 `damage_plan_2page` | `935.4 ns` | `27.8 ns`（`33.7x`） | **`25.3 ns`（`37.0x`）** | 更快 |
| 1024px 半透明填充 `span_blend_1024px` | `1,299.8 ns` | `426.0 ns`（`3.04x`） | **`424.3 ns`（`3.06x`）** | 更快 |
| 256 字形贴图 `glyph_256_blit` | `227.4 us` | `65.7 us`（`3.46x`） | **`64.6 us`（`3.52x`）** | 更快 |
| 无关输入门控跳过 `unnecessary_render_skip` | `2,103.4 us` | `11.98 us`（`176x`） | **`11.95 us`（`176x`）** | 持平 |
| 强制调用 `render_frame` 静止跳过 | `2,103.4 us` | `26.18 us`（`80x`） | **`26.50 us`（`79x`）** | 持平 |
| Tab 0 宽进度条+HUD 更新 `partial_bar_us` | `2,103.4 us` | `55.0 us` | **`54.2 us`（`38.8x`）** | 更快 |
| Tab 0 全屏重绘（Amdahl 上限） | `2,103.4 us` | `1,930.7 us`（`1.09x`） | **`1,927.7 us`（`1.09x`）** | 持平 |
| 24 行 BMS 页整帧重绘 `bms_24row_1024x600` | `1,214.0 us` | `733.6 us`（`1.66x`） | **`739.1 us`（`1.64x`）** | 持平 |
| 24 行 BMS 页状态灯局部更新 `partial_pulse_us` | `1,214.0 us` | `41.9 us`（`29.0x`） | **`41.8 us`（`29.1x`）** | 持平 |
| 自动化测试通过数 | — | `10/10` | **`13/13`**（含 `MtA`、`RGB565`、旋转、键盘、行距拷贝） | 增强 |

---

## 快速接入

```toml
[dependencies]
solion = { git = "https://github.com/iwen-conf/solion", tag = "v0.3.0" }
slint = { version = "=1.19.1", default-features = false, features = ["compat-1-2", "std", "renderer-software"] }
```

```rust
use solion::{DisplayBackend, PresentMode, RenderingRotation, SolionPlatformBuilder};

let platform = SolionPlatformBuilder::new()
    .with_display_backend(DisplayBackend::Auto) // T113 走 Disp2，其他 Linux 5.x 自动降级 DRM / fbdev
    .with_present_mode(PresentMode::DirectDmaBuf)
    .with_rotation(RenderingRotation::NoRotation)
    .with_touch_swap_xy(false)
    .with_target_fps(60)
    .build()?;

i_slint_core::platform::set_platform(Box::new(platform))?;
```

---

## 环境变量说明

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SLINT_DISP2_BACKEND` | `auto` | `auto`（`Disp2 -> DRM -> fbdev`）、`disp2`、`drm`、`fbdev`、`headless` |
| `SLINT_BACKEND_NO_FB0` | `0` | 设为 `1`/`true` 时禁止 `auto` 模式回退到 `/dev/fb0` |
| `SLINT_DISP2_PRESENT_MODE` | `direct` | 默认 `DirectDmaBuf`（零阴影缓冲堆内存）；设为 `shadow` 切回 `ShadowDirty` |
| `SLINT_ION_HEAP` | `system` | `system` / `cma` / `carveout`，同时作用于 `/dev/ion` 与 `/dev/dma_heap/*` |
| `SLINT_DISP2_SCREEN` / `CHANNEL` / `LAYER` / `ZORDER` | `0 / 1 / 1 / 20` | 覆盖 Disp2 屏幕与图层号 |
| `SLINT_DISP2_SIZE` / `SLINT_HEADLESS` | 自动探测 | 指定分辨率，格式 `WxH`（如 `1024x600`） |
| `SLINT_DISP2_ROTATION` | `0` | `0` / `90` / `180` / `270`，联动旋转渲染输出与触摸坐标 |
| `SLINT_DRM_CARD` / `SLINT_FBDEV_PATH` | 自动探测 | 显式指定 `/dev/dri/cardN` 或 `/dev/fbN` |
| `SLINT_INPUT_DEVICES` | 自动发现 | 逗号分隔的输入节点列表（如 `/dev/input/touchscreen0,/dev/input/event4`） |
| `SLINT_INPUT_SWAP_XY` / `INVERT_X` / `INVERT_Y` | `0` | 触摸轴交换与翻转 |
| `SLINT_TOUCH_MIN_X/MAX_X/MIN_Y/MAX_Y` | 设备上报值 | 手动覆盖触摸标定范围 |
| `SLINT_FONT_PATH` | 自动发现 | 显式加载指定 TTF/TTC/OTF 字体 |
| `SLINT_DISP2_LOG_EVERY` | 关闭 | 每 `N` 帧打印一次耗时、间隔与脏字节数 |
| `SLINT_SHOW_CURSOR` | `1` | 设为 `0`/`false` 时禁用 USB 鼠标软件光标 |

---

## 多架构交叉编译

已在远端 `.60` 全部通过编译验证的 Linux 5.x 目标矩阵：

```bash
# 全志 T113 (32 位 ARMv7 musl 静态链接)
cargo zigbuild --release --lib --example t113_bench --target armv7-unknown-linux-musleabihf

# 64 位 ARM Linux 5.x 板卡 (A133 / H616 / RK3568 / RK3588 等)
cargo zigbuild --release --lib --target aarch64-unknown-linux-musl

# x86_64 Linux 5.x 工控机静态链接
cargo zigbuild --release --lib --target x86_64-unknown-linux-musl
```

## 开源协议

双协议授权，任选其一：[MIT License](LICENSE-MIT) | [Apache License, Version 2.0](LICENSE-APACHE)
