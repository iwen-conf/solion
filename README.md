# Solion

**面向全志 T113（Sunxi Disp2 + ION DMA-BUF）的零 `linuxfb` Slint 高性能平台后端**

*Sunxi Disp2 + ION DMA-BUF platform backend for Slint `=1.19.1` — zero `/dev/fb0`, zero C build dependencies, zero-copy `DirectDmaBuf` default, exact 60.00 Hz `ppoll` pacing, and CPUI-style SWAR/AVX2 rendering fast paths.*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1-0ea5e9.svg)](https://slint.rs)
[![Target](https://img.shields.io/badge/target-armv7--unknown--linux--musleabihf-10b981.svg)](#交叉编译与上板实测)

---

## v0.2.0 核心升级

1. **零拷贝 `DirectDmaBuf` 默认开启 + 前后页增量同步**：默认直接渲染进已映射的 cached ION DMA-BUF（`ReusedBuffer` + `sync_from_front` 仅同步上一帧脏区），消除 `2.45 MB`（`1024×600×4`）阴影像素堆内存与双页重复光栅化；`ShadowDirty` 通过行首尾像素差裁剪（`diff_copy_to_surface`）把同样动画帧的脏字节拷贝从 **`80,668 B` 降至 `15,984 B`（`-80.2%`）**。
2. **消除无意义渲染与冗余翻页**：事件循环不再因无关输入事件强行触发重绘（交由 Slint 自身按需标记），且静止帧、重复设置相同属性、差异字节为 `0` 的帧直接跳过翻页与 cache 刷新。
3. **精准 60.00 Hz `ppoll` 调度 + 零空转休眠**：Linux 下改用纳秒级 `ppoll` + 精确有理数 Bresenham 步进（`100,000` 帧随机抖动累计漂移 **`0 ns`**，消除旧 `17 ms` `poll` 导致的 `58.82 FPS` 上限）；空闲时无限休眠（`62.5 次/秒 -> 0 次/秒` 唤醒），触摸热插拔改用 `inotify` 监听 `/dev/input`（无 `inotify` 时自动回退 3 秒轮询）。
4. **CPUI 同款光栅快路径**：
   - `PixelArgb8888`：红蓝双通道打包 SWAR + 无除法 `div255` + x86_64 8 像素 **AVX2 SIMD** / ARM 4 像素 **NEON** 自动向量化（与标量基准逐位 0 差异）。
   - `SolionPixelBuffer`（基于 Slint `TargetPixelBuffer`）：接管实心背景、直角/边框矩形、整数实心圆角矩形（**三段式快速填充**，中段整块 AVX2/SWAR、四角走精确整数 `isqrt` 抗锯齿）、8 字节全零跳过 `AlphaMap` 字形与 1:1 `Rgb`/`RgbaPremultiplied` 贴图；经差分测试与 Slint 原生渲染器逐像素误差 **`<= 1 LSB`**。
5. **稳定性与防崩溃加固**：生产代码零 `.unwrap()` / `.expect()`；显存缓冲改用可失败分配（`try_reserve_exact` 防 OOM abort）；全部 `ioctl`/`read` 重试 `EINTR`；4 字节对齐 `[u32; 62]` 构造 Disp2 图层参数；`NaN`/`Inf`/负尺寸保护；`POLLERR | POLLHUP | POLLNVAL` 与拔插断连自动合成抬起事件（杜绝按住状态卡死）；帧内无损 `PointerMoved` 合并；无锁 seqlock 遥测；通过 10 万次极端随机输入模糊测试。

---

## 实测数据（构建机 `luwen@192.168.0.60`，x86_64 Linux release）

> 说明：以下为真实 `cargo run --release --example t113_bench -- --bench` 输出。T113 实体板端帧耗与 DE2 刷新延迟在当前构建机无法执行（`NOT_RUN`），上板后直接运行交叉编译出的 `t113_bench` 即可采得实机数据。

### 性能与资源对比

| 指标项 | 旧基准（`linuxfb` 逐像素除法 / 全屏拷 / 17ms 轮询） | Solion `v0.2.0` | 倍率 / 收益 |
| --- | --- | --- | --- |
| 默认后端像素缓冲堆内存（`1024×600`） | `2,400.0 KB`（`2,457,600 B`） | `0.0 KB`（`DirectDmaBuf` 零拷贝） | **消除全部阴影帧缓冲** |
| 空闲期每秒定时唤醒（无动画/无输入） | `62.5 次/秒` | `0.0 次/秒`（`ppoll` 无限休眠 + `inotify`） | **空闲零轮询** |
| 目标 60 FPS 调度精度 | `58.82 FPS`（`17 ms` 取整） | `60.00 FPS`（10 万帧累计漂移 `0 ns`） | **精准锁相 60 Hz** |
| 双页脏区规划 `damage_plan_2page` | `935.2 ns` | `27.8 ns` | **`33.7x`** |
| 1024px 半透明填充 `span_blend_1024px` | `1,296.9 ns` | `426.0 ns`（8 路 AVX2 / 4 路 SWAR） | **`3.04x`** |
| 256 字形贴图 `glyph_256_blit` | `227.2 us` | `65.7 us`（8 字节跳零） | **`3.46x`** |
| 无关输入门控跳过 `unnecessary_render_skip` | `2,107.4 us` | `11.98 us`（事件循环门控；强制走 `render_frame` 为 `26.18 us`） | **`176x`**（强制跳过 `80x`） |
| 24 行 BMS 列表页整帧重绘 `bms_24row_1024x600` | `1,214.3 us` | `733.6 us`（三段圆角 + 跳零字形） | **`1.66x`** |
| 24 行 BMS 页面状态灯更新 `partial_pulse_us` | `1,214.3 us`（全屏重绘） | `41.9 us` | **`29.0x`** |
| Tab 0 宽进度条+HUD 更新 `partial_bar_us` | `2,107.4 us`（全屏重绘） | `55.0 us` | **`38.3x`** |
| Tab 0 渐变卡片全屏重绘（Amdahl 上限） | `2,107.4 us` | `1,930.7 us` | **`1.09x`** |
| `ShadowDirty` 第 8 帧差异拷字节数 | `80,668 B` | `15,984 B`（`diff_copy_to_surface`） | **`-80.2%` 拷贝带宽** |

> 关于整帧重绘 `1.09x–1.66x` 的诚实说明：在全屏每像素首次重绘场景下，Slint 内部场景遍历、渐变与文本排版占比超过像素混合本身，后端不 fork `i-slint-core` 时受 Amdahl 定律限制不可能做到全屏 100 倍；实际 HMI 收益主要来自**无关输入零重绘（`176x`）、静止零翻页（`80x`）、局部脏区只画变化块（`29x–38x`）、差异行裁剪（`-80.2%` 带宽）、零拷贝直写 DMA-BUF（`0 KB` 阴影堆内存）与零空转休眠（`0 次/秒`）**。

### 代码结构与行数变化（`cargo fmt` 格式化后）

| 范围 | `v0.1.0` | `v0.2.0` | 变化说明 |
| --- | ---: | ---: | --- |
| `src/*.rs` | `3,985` 行 | `3,313` 行 | **`-16.9%`**（`error.rs`/`cursor.rs` 精简为兼容重导出，`scheduler.rs` 减半至 `125` 行，同时新增 AVX2、三段圆角、差异拷贝、`ppoll`、`inotify` 与 OOM/模糊防护） |
| 全部 `.rs`（含测试与基准） | `4,721` 行 | `3,955` 行 | **`-16.2%`**（保留 100% 公共 API 与双模式 `<= 1 LSB` 差分测试，共 `10/10` 测试通过） |

---

## 实机进程句柄边界

核查 `/proc/<pid>/fd` 时，Solion **只会**打开以下句柄（全部设置 `O_CLOEXEC`）：

- `/dev/ion`（DMA-BUF 显存分配）
- `/dev/disp`（DE2 图层开关与 `DISP_LAYER_SET_CONFIG2` 翻转）
- 两路 `/dmabuf:`（双缓冲 `1024×600` 原生 `ARGB8888` 显存）
- `/dev/input/event*`（触摸屏 / USB 鼠标，非阻塞自动发现）
- 1 个 `inotify` 句柄（监听 `/dev/input` 热插拔，无轮询开销）
- 1 个内部 `eventfd`（用于 Slint 跨线程 `invoke_from_event_loop` / `quit_event_loop` 唤醒）

**零 `/dev/fb0`、零 `/dev/tty*`、零全局 `ctrlc` 信号抢注。**

---

## 架构流水线

```text
┌───────────────────────────┐
│   Slint 1.19.1 UI Tree    │  SoftwareRenderer (ReusedBuffer + skrifa/swash/clru)
└─────────────┬─────────────┘
              │  TargetPixelBuffer fast paths (bg / sharp rect / 3-band rounded rect /
              │  8-byte zero-skip AlphaMap glyph / 1:1 Rgb & RgbaPremultiplied)
              ▼
┌───────────────────────────┐
│  PixelArgb8888 (SWAR)     │  8-wide AVX2 (x86_64) / 4-wide NEON (ARM) + div255
└─────────────┬─────────────┘
              │
     ┌────────┴─────────────────────────────┐
     ▼                                      ▼
[DirectDmaBuf (v0.2 默认)]           [ShadowDirty (可选)]
零阴影缓冲堆内存 (0 KB)              可失败分配阴影缓冲 (try_reserve_exact)
前后页增量同步 (sync_from_front)     双页行首尾差异裁剪 (diff_copy_to_surface)
无变化跳过翻页 (abort_back_write)    差异为 0 跳过翻页 (abort_back_write)
     │                                      │
     └────────┬─────────────────────────────┘
              ▼  DMA_BUF_IOCTL_SYNC (flush cache, EINTR retry)
┌──────────────────────────────────────────────────────────┐
│  /dev/ion (ion_system_heap Cached DMA-BUF x2)            │
│  /dev/disp DISP_LAYER_SET_CONFIG2 (0x49, [u32; 62])      │
│  -> 关旧 fb0 (ch=1, lyr=0)                               │
│  -> 切 DE2 (ch=1, lyr=1, z=20, DISP_FORMAT_ARGB_8888)    │
└──────────────────────────────────────────────────────────┘
```

---

## 快速接入

在 `Cargo.toml` 中引入 `solion`（Slint 软件渲染内部包要求精确版本 `=1.19.1`）：

```toml
[dependencies]
solion = { git = "https://github.com/iwen-conf/solion", tag = "v0.2.0" }
slint = { version = "=1.19.1", default-features = false, features = ["compat-1-2", "std", "renderer-software"] }
```

### 最简接入

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    solion::init()?;
    let app = MainWindow::new()?;
    app.run()?;
    Ok(())
}
```

### 进阶配置（`SolionPlatformBuilder`）

```rust
use solion::{PresentMode, SolionPlatformBuilder};

static UI_FONT: &[u8] = include_bytes!("assets/NotoSansMono-Regular.ttf");

let platform = SolionPlatformBuilder::new()
    .with_present_mode(PresentMode::DirectDmaBuf) // 默认即 DirectDmaBuf，可切 ShadowDirty
    .with_channel_layer(1, 1, 20)
    .with_disable_legacy_fb0(Some((1, 0)))
    .with_target_fps(60)
    .with_font_bytes(UI_FONT)
    .with_telemetry_callback(|t| {
        if t.presented {
            println!(
                "frame={} render={:.2}ms present={:.2}ms interval={}us dirty={}B",
                t.frame_index, t.render_ms(), t.present_ms(), t.frame_interval_us, t.dirty_bytes
            );
        }
    })
    .build()?;

i_slint_core::platform::set_platform(Box::new(platform))?;
```

---

## 环境变量说明

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `SLINT_DISP2_PRESENT_MODE` | `direct` | 默认 `DirectDmaBuf`（零拷贝增量同步）；设为 `shadow` 切回 `ShadowDirty` |
| `SLINT_DISP2_LOG_EVERY` | 关闭 | 设为正整数 `N` 时，每 `N` 帧通过 `tracing::info!` 打印耗时与脏字节数 |
| `SLINT_DESIGN_WIDTH` / `SLINT_DESIGN_HEIGHT` | 物理分辨率 | 逻辑设计稿尺寸，自动计算等比缩放因子（防 `NaN`/`Inf`/负值） |
| `SLINT_FONT_PATH` | 无 | 运行期额外加载的 TTF/OTF 字体文件路径 |
| `SLINT_SHOW_CURSOR` | `1` | 设为 `0` 或 `false` 时即使接入 USB 鼠标也不绘制软件光标 |
| `SLINT_TOUCH_MIN_X/MAX_X/MIN_Y/MAX_Y` | 设备上报值 | 手动覆盖触摸屏原始坐标标定范围 |
| `SLINT_INPUT_INVERT_X` / `SLINT_INPUT_INVERT_Y` | `0` | 设为 `1` 或 `true` 时翻转对应触摸轴 |

---

## 交叉编译与上板实测

```bash
cargo zigbuild --release --lib --example t113_bench --target armv7-unknown-linux-musleabihf
```

将 `target/armv7-unknown-linux-musleabihf/release/examples/t113_bench` 放到 T113 板端执行：

```bash
# 默认 DirectDmaBuf 零拷贝模式 + 每 30 帧打印一次渲染/提交耗时
SLINT_DISP2_LOG_EVERY=30 ./t113_bench

# 切到 ShadowDirty 差异裁剪模式对比
SLINT_DISP2_PRESENT_MODE=shadow ./t113_bench --frames 300

# 运行基准套件（输出 [ARC_CODE_METRIC]）
./t113_bench --bench

# 无硬件环境（CI / 开发机）Headless 烟测
cargo run --release --example t113_bench -- --headless --frames 8 --dump-ppm /tmp/solion.ppm
```

---

## 硬件与内核 ABI 边界

- **Disp2 图层结构偏移**：`src/disp2.rs` 中 248 字节（`[u32; 62]`，4 字节对齐）`disp_layer_config2` 偏移已针对 **Allwinner T113 Linux 5.4.61-dirty（32 位 ARMv7 EABI）** 实机校验。在 64 位全志平台使用前需核对对应 BSP 布局。
- **32 位触摸事件头**：`src/input.rs` 中 `RawInputEvent` 显式使用 `libc::c_ulong` 作为时间戳字段，规避 `musl 1.2` 默认 64 位 `time_t` 导致的事件错位问题。
- **Slint 版本锁定**：`i-slint-core` 与 `i-slint-renderer-software` 锁定 **`=1.19.1`**。

---

## 开源协议

双协议授权，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)
