# Solion

**面向全志 T113（Sunxi Disp2 + ION DMA-BUF）的零 `linuxfb` Slint 高性能平台后端**

*Sunxi Disp2 + ION DMA-BUF platform backend for Slint with CPUI-style SWAR pixel blending (zero `/dev/fb0`, zero C build dependencies).*

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Slint](https://img.shields.io/badge/Slint-%3D1.19.1-0ea5e9.svg)](https://slint.rs)
[![Target](https://img.shields.io/badge/target-armv7--unknown--linux--musleabihf-10b981.svg)](#交叉编译与上板实测)

---

## 为什么做 Solion？

在 Slint `1.19.1` 里，`Renderer` trait 是密封的（`RendererSealed`），外部 crate 不能直接挂载全新的自研渲染引擎；强行 fork `i-slint-core` 把 `cpui-render` 硬套进来，不仅渐变/路径裁切/阴影模糊语义对不齐，后续跟随 Slint 升级维护代价极高。

**Solion 走的是投入产出比最高的工程路线**：不 fork Slint 主线，而是把**显示通路、像素混色、脏区提交与触摸输入**全部重做一遍：

1. **彻底弃用 `linuxfb`（零 `/dev/fb0`）**：直连全志原生 `/dev/disp` + `/dev/ion`（`ion_system_heap` Cached DMA-BUF 双缓冲），启动时主动关闭旧 `fb0` 图层（`ch=1, lyr=0`），直接把原生 `ARGB8888` 画面切到 DE2 硬件层 `ch=1, lyr=1, z=20`。
2. **抄 CPUI 同款 SWAR 无除法混色**：重写 `TargetPixel`（`PixelArgb8888`），红蓝双通道打包进单个 `u32` 乘法，用移位 `div255` 取代 `/ 255` 除法，循环保持无分支以便 LLVM 生成 ARM NEON / x86 AVX2 向量指令。
   > **关键修正**：CPUI 内部 `mix()` 处理的是未预乘颜色，而 Slint `TargetPixel::blend()` 传入的是**已预乘颜色**（`PremultipliedRgbaColor`）。Solion 只对底色做 SWAR 打包乘法，直接累加已预乘源通道（并做 `<= alpha` 钳位防止脏数据溢出），既快又不会把文字边缘和半透明阴影混黑。
3. **双提交模式 + 零空转调度**：默认 `ShadowDirty`（CPU 缓存混色 + 双页行合并脏区拷贝，连续完整行自动合并成单次 `copy_from_slice`），同时支持一键切到 `DirectDmaBuf`（`SwappedBuffers` 零拷贝直画缓存 DMA-BUF）在真机上直接对比。静止帧零拷贝、零翻页、`poll()` 自动按 timer/帧周期休眠。
4. **纯净进程句柄 & 零 C 编译依赖**：仅用 `libc` + `memmap2` 实现显示与触摸/鼠标驱动（无 `bindgen`、`cc`、`evdev`、`xkbcommon-rs`、`ctrlc`）。

---

## 实机进程句柄边界

核查 `/proc/<pid>/fd` 时，Solion **只会**打开以下句柄（全部设置 `O_CLOEXEC`）：

- `/dev/ion`（DMA-BUF 显存分配）
- `/dev/disp`（DE2 图层开关与 `DISP_LAYER_SET_CONFIG2` 翻转）
- 两路 `/dmabuf:`（双缓冲 `1024×600` 原生 `ARGB8888` 显存）
- `/dev/input/event*`（触摸屏 / USB 鼠标，非阻塞自动发现）
- 1 个内部 `eventfd`（用于 Slint 跨线程 `invoke_from_event_loop` / `quit_event_loop` 唤醒）

**零 `/dev/fb0`、零 `/dev/tty*`、零全局 `ctrlc` 信号抢注。**

---

## 架构流水线

```text
┌───────────────────────────┐
│   Slint 1.19.1 UI Tree    │  SoftwareRenderer (skrifa + swash + clru 字形缓存)
└─────────────┬─────────────┘
              │  PremultipliedRgbaColor (已预乘)
              ▼
┌───────────────────────────┐
│  PixelArgb8888 (SWAR)     │  RB 双通道打包乘法 + 无除法 div255 + 无分支 span
└─────────────┬─────────────┘
              │
     ┌────────┴─────────────────────────────┐
     ▼                                      ▼
[ShadowDirty (默认)]                 [DirectDmaBuf (零拷贝)]
ReusedBuffer -> Vec<PixelArgb8888>   SwappedBuffers -> 直接渲染进 ION mmap
双页行级脏区合并 + 连续段 copy       首帧镜像双页 + 游标 patch 存/还原
     │                                      │
     └────────┬─────────────────────────────┘
              ▼  DMA_BUF_IOCTL_SYNC (flush cache)
┌──────────────────────────────────────────────────────────┐
│  /dev/ion (ion_system_heap Cached DMA-BUF x2)            │
│  /dev/disp DISP_LAYER_SET_CONFIG2 (0x49)                 │
│  -> 关旧 fb0 (ch=1, lyr=0)                               │
│  -> 切 DE2 (ch=1, lyr=1, z=20, DISP_FORMAT_ARGB_8888)    │
└──────────────────────────────────────────────────────────┘
```

### 两种提交模式对比

| 模式 | 环境变量 / API | 原理 | 适用场景 |
| --- | --- | --- | --- |
| `ShadowDirty`（默认） | `SLINT_DISP2_PRESENT_MODE=shadow` | 先在普通 CPU 缓存缓冲画完，再按双页合并后的脏区拷贝进后备 DMA-BUF | 小面积局部刷新、避免跨缓存读改写抖动 |
| `DirectDmaBuf` | `SLINT_DISP2_PRESENT_MODE=direct` | `SwappedBuffers` 直接向已 `mmap` 的 cached ION DMA-BUF 写像素，零中间拷贝 | 大面积滑动、全屏动画，实机对比 `present_ms` |

---

## 快速接入

在 `Cargo.toml` 中引入 `solion`（Slint 软件渲染内部包要求精确版本 `=1.19.1`）：

```toml
[dependencies]
solion = { git = "https://github.com/iwen-conf/solion" }
slint = { version = "=1.19.1", default-features = false, features = ["compat-1-2", "std", "renderer-software"] }
```

### 最简接入（两行代码平替 `slint-backend-linuxfb`）

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    solion::init()?;
    let app = MainWindow::new()?;
    app.run()?;
    Ok(())
}
```

业务侧如需在手指按住屏幕时暂停后台高频刷新，直接复用同名接口：

```rust
let busy: bool = solion::pointer_held();
```

### 进阶配置（`SolionPlatformBuilder`）

```rust
use solion::{PresentMode, SolionPlatformBuilder};

static UI_FONT: &[u8] = include_bytes!("assets/NotoSansMono-Regular.ttf");

let platform = SolionPlatformBuilder::new()
    .with_present_mode(PresentMode::DirectDmaBuf)
    .with_channel_layer(1, 1, 20)
    .with_disable_legacy_fb0(Some((1, 0)))
    .with_target_fps(60)
    .with_font_bytes(UI_FONT)
    .with_telemetry_callback(|t| {
        if t.presented {
            println!(
                "frame={} render={:.2}ms present={:.2}ms dirty={}B",
                t.frame_index, t.render_ms(), t.present_ms(), t.dirty_bytes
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
| `SLINT_DISP2_PRESENT_MODE` | `shadow` | `shadow`（默认脏区拷贝）或 `direct`（零拷贝直画 DMA-BUF） |
| `SLINT_DISP2_LOG_EVERY` | 关闭 | 设为正整数 `N` 时，每 `N` 帧通过 `tracing::info!` 打印耗时与脏字节数 |
| `SLINT_DESIGN_WIDTH` / `SLINT_DESIGN_HEIGHT` | 物理分辨率 | 逻辑设计稿尺寸，自动计算等比缩放因子 `scale_factor` |
| `SLINT_FONT_PATH` | 无 | 运行期额外加载的 TTF/OTF 字体文件路径 |
| `SLINT_SHOW_CURSOR` | `1` | 设为 `0` 或 `false` 时即使接入 USB 鼠标也不绘制软件光标（纯触摸屏本就不画） |
| `SLINT_TOUCH_MIN_X/MAX_X/MIN_Y/MAX_Y` | 设备上报值 | 手动覆盖触摸屏原始坐标标定范围 |
| `SLINT_INPUT_INVERT_X` / `SLINT_INPUT_INVERT_Y` | `0` | 设为 `1` 或 `true` 时翻转对应触摸轴 |

---

## 交叉编译与上板实测

面向 Allwinner T113（32 位 ARMv7，`musl` 静态链接）：

```bash
cargo zigbuild --release --lib --example t113_bench --target armv7-unknown-linux-musleabihf
```

将 `target/armv7-unknown-linux-musleabihf/release/examples/t113_bench` 放到 T113 板端执行：

```bash
# 默认 ShadowDirty 模式 + 每 30 帧打印一次渲染/提交耗时
SLINT_DISP2_LOG_EVERY=30 ./t113_bench

# 零拷贝 DirectDmaBuf 模式对比
./t113_bench --direct --frames 300

# 无硬件环境（CI / 开发机）Headless 烟测
cargo run --example t113_bench -- --headless --frames 8 --dump-ppm /tmp/solion.ppm
```

`examples/assets/NotoSansMono-Regular.ttf` 遵循 OFL 1.1（许可证见 `examples/assets/OFL-NotoSansMono.txt`），精简板卡镜像即使没有 `/usr/share/fonts` 也能正常显示字符。

---

## 硬件与内核 ABI 边界

- **Disp2 图层结构偏移**：`src/disp2.rs` 中 248 字节 `disp_layer_config2` 的字段偏移已针对 **Allwinner T113 Linux 5.4.61-dirty（32 位 ARMv7 EABI）** 的 `/usr/lib/libsdk_disp.so` 与 `libawion.so` 实机校验。在 64 位全志平台（如 A133 `aarch64`）上使用时，需先核对对应内核 BSP 的结构体布局。
- **32 位触摸事件头**：`src/input.rs` 中 `RawInputEvent` 显式使用 `libc::c_ulong` 作为时间戳字段（32 位 ARM Linux 5.4 为 16 字节），规避了 `musl 1.2` 默认 64 位 `time_t` 导致的事件错位问题。
- **Slint 版本锁定**：`i-slint-core` 与 `i-slint-renderer-software` 不承诺 semver 兼容，当前锁定 **`=1.19.1`**。

---

## 开源协议

双协议授权，任选其一：

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)
