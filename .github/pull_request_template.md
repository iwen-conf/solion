## 变更说明

请简述本次 PR 解决的问题、改动范围及影响的调用方（Rust 核心 / Slint / C-ABI / Mygo Go）。

## 自检与 PR 门禁结果

请粘贴 `./scripts/pr_check.sh`（或远程 `SOLION_REMOTE_HOST=luwen@192.168.0.60 ./scripts/pr_check.sh`）的关键结论：

- [ ] `cargo fmt --all -- --check` 通过
- [ ] 三档 `cargo clippy ... -D warnings` 通过
- [ ] `cargo test --no-default-features --lib` 与 `cargo test --workspace --all-targets --all-features` 通过（含 `upgrade_and_diagnostics_gate` 与 `slint_upgrade_contract`）
- [ ] `solion_doctor --budget-check` 通过
- [ ] 三架构交叉编译（`armv7-musl` / `aarch64-musl` / `x86_64-musl`）通过
- [ ] Go `bindings/mygo`：`SOLION_REQUIRE_NATIVE=1 CGO_ENABLED=0 go test -v ./...` 及 `linux/arm` / `linux/arm64` 交叉编译通过

## 兼容性与影响检查

- [ ] 未破坏 C-ABI v2 结构体大小/偏移（若需破坏变更，已递增 `SOLION_ABI_VERSION` 并同步更新 Go 绑定）
- [ ] 若升级 Slint 版本，已核对 `tests/slint_upgrade_contract.rs` 中的局部脏区与静帧跳过断言

## 性能与遥测预算对比

| 指标 | 修改前 | 修改后 |
| --- | --- | --- |
| 默认像素堆内存（`1024×600`） | `0.0 KB` | |
| 空闲每秒定时唤醒 | `0.0 /s` | |
| `render_p95_us` / `jitter_p95_us` | | |
| `touch_motion_jitter_58_6hz`（P95） | | |

## 实体板验证状态

- [ ] 全志 T113 / Linux 5.x 实机验证（如未上板请明确勾选 `NOT_RUN` 并说明原因）
