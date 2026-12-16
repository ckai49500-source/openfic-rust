# Phase 1 验收报告（P1-1 ~ P1-6：分块 Rust 化 + IPC 骨架 + 影子对比）

- 日期：2026-12-15
- 分支：`phase/1-chunking`（R6 提交随本报告入库；此前提交 `64dcd61`、`159a68f`、`10ef087`）
- 环境：Windows 10 x64、cargo/rustc 1.100.1（release sidecar）、Python 3.13.14
- 结论（初版）：**P1-1 ~ P1-5 完成并通过复核；P1-6 六项验收中 5 项通过、1 项未通过（性能门禁）；M1.5 未达成，暂不进入 Phase 2。**
- **后续更新（2026-12-15，用户选定落地 PyO3）**：新增进程内 PyO3 扩展（abi3，基线 CPython 3.9+）后，性能门禁改为按 PyO3 后端验收并通过（P95 为 Python 的 1.18x–1.41x）；sidecar 后端仍按原口径不达标并保留。M1.5 达成，可进入 Phase 2（详见 §6）。

## 1. 验收标准逐条对照（docs/phase1-chunking-ipc.md §6.2）

| # | 验收标准 | 证据（命令与实测） | 结论 |
|---|---|---|---|
| 1 | 黄金语料 100% 逐块一致（含边界） | `cargo test --workspace`：golden 12 用例逐块 SHA-256 一致（新增 `config_clamp` 配置钳制用例）；`python tools/compare.py`：fixtures=12 + random=400（seed 20261215）→ `OK: 412/412 cases matched`（chunks 与 separator） | ✅ 通过 |
| 2 | 影子模式连续运行差异计数为 0 | `python tools/bridge_shadow_check.py`（真实 sidecar + 主仓 chunking.py，12 黄金 + 100 随机）：`shadow_checked=112, shadow_diffs=0, rust_errors=0`；`bridge/tests` 10 项单测（影子差异仅计数/落日志、不改返回值、不抛异常） | ✅ 通过 |
| 3 | 性能不低于 Python 基线（P95 不劣化） | **PyO3 后端**：`python tools/bench.py --backend pyo3 --sizes 5000,50000,200000` 三个规模 P95 均快于 Python（1.18x–1.41x，见 §6）→ ✅ 通过；sidecar 后端（stdio IPC，见 §2）仍不达标、保留为可选隔离形态 | ✅ **通过（PyO3 后端验收口径）** |
| 4 | 开关 `off` 时行为与现状完全一致 | `bridge_shadow_check.py` off 场景（sidecar 指向不存在路径）：112 条结果与 Python 逐条一致，`python_calls=112, rust_ok=0, rust_errors=0, fallbacks=0`；单测确认 off 从不调用客户端 | ✅ 通过 |
| 5 | sidecar 异常自动降级，Python 侧无错误泄漏 | `python tools/ipc_fault_check.py` 15/15（流水线、非法参数、坏 JSON、超大帧头、EOF、大报文、强杀）；桥接单测（缺失 sidecar、超时错误均静默返回 Python）；`bridge_shadow_check.py` on/shadow + sidecar 缺失场景均无异常且结果一致 | ✅ 通过 |
| 6 | 回滚演练（开关切回 + 版本回退） | `python tools/rollback_drill.py` 4/4：on→off 输出逐条一致且 off 无 sidecar 调用；on 模式运行中 kill sidecar 后下次调用自动重连（pid 变化、结果一致、fallbacks=0）；shadow 模式崩溃后静默恢复；sidecar 不可用（模拟版本回退/缺失）on 模式 12/12 自动降级且结果一致 | ✅ 通过 |

其余门禁：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（10+2+1+3+10 共 26 项；新增 pyext 0 项）全绿；`bridge/tests` 13 项 `-W error::ResourceWarning` 通过；P1-1 干净克隆重建通过；推送提交 `2477cc4` 的 GitHub Actions windows（fmt/clippy/test/audit）与 linux 冒烟均 success（本机未装 cargo-audit）。

## 2. 性能门禁数据（sidecar 后端，初版未通过）

测量方法：`tools/bench.py`，`chunk_size=800, chunk_overlap=100`，Python 直调主仓 `RecursiveCharacterChunker`；Rust 经 `RustChunkingBridge(mode=on)` 走 stdio JSON IPC（release sidecar，持久进程，预热后计时）；Python 15 次、Rust 30 次，P50/P95 为最近秩分位。

| 文本字符数 | 分块数 | Python P50 / P95 (ms) | Rust+IPC P50 / P95 (ms) | P95 对比（Python/Rust） | 首调含启动 (ms) |
|---|---|---|---|---|---|
| 5,003 | 8 | 0.081 / 0.113 | 0.254 / 0.304 | 0.37x ❌ | 49.15 |
| 50,017 | 73 | 1.056 / 1.103 | 1.912 / 2.205 | 0.50x ❌ | 2.25 |
| 200,024 | 292 | 3.756 / 4.894 | 8.213 / 9.486 | 0.52x ❌ | 9.12 |

耗时拆分（中位数，11 次，同机 release sidecar）：

| 字符数 | Python 直调 | Rust `split_text` 纯计算 | IPC 编码(JSON+UTF8) | IPC 管道+等待(含 Rust JSON 读写) | IPC 解码(JSON) | 端到端合计 | IPC 占比 |
|---|---|---|---|---|---|---|---|
| 5,000 | 0.084 ms | 0.033 ms | 0.041 ms | 0.123 ms | 0.044 ms | 0.209 ms | 84.4% |
| 50,000 | 0.878 ms | 0.261 ms | 0.464 ms | 1.029 ms | 0.427 ms | 1.919 ms | 86.4% |
| 200,000 | 2.819 ms | 0.933 ms | 1.828 ms | 4.192 ms | 1.567 ms | 7.587 ms | 87.7% |

结论：Rust 纯计算已快于 Python（约 2.5–3.4 倍），但 stdio JSON IPC 的编解码与管道耗时占端到端 84%–88%，导致端到端 P95 劣化约 2 倍（0.50x–0.52x）。按路线图 §1.4，IPC 传输占耗时 >20% 时触发「PyO3 进程内扩展再评估」。

## 3. 本轮发现并修复的问题

1. **Rust 分块实现重复计数/重分配（性能）**：首测 Rust+IPC 50k 字 P95=4.368ms，拆分显示 `split_text` 纯计算 2.214ms（慢于 Python 0.784ms）。根因：段落打包时对累计 buffer 反复 `char_len()` 扫描并用 `format!` 重建字符串，尾部重叠再全量扫描上一块。已改为：借用切片 `split_paragraphs/split_sentences`、增量 `buffer_len`、`push_str` 原地追加、`tail_chars` 反向按码点取尾。优化后 50k 纯计算 0.261ms，端到端 P95 4.368→2.205ms；`compare.py` 412/412 与 `cargo test` 全绿。
2. **clippy lifetime 告警**：优化引入的显式生命周期改为省略；fmt/clippy 回归通过。
3. **性能门禁未通过（未解决，待决策）**：优化纯计算后仍受 IPC 占比 84%–88% 限制；未以修改门禁口径的方式强行通过。

## 4. 回滚方案与演练记录

- 运行时开关：`OPENFIC_RUST_CHUNKING=off` 秒级切回纯 Python（已演练：on→off 输出逐条一致，off 零 sidecar 调用）。
- 组件：sidecar 缺失/启动失败/超时/崩溃自动降级或重连（已演练：运行中 kill 后自动重连 pid 变化且结果一致；sidecar 不可用时 12/12 降级回 Python）。
- 数据：Phase 1 为纯函数，不写任何数据。
- 代码：保留主仓 Python 实现（本轮未改动主仓任何文件，仅只读加载 `chunking.py`）。
- 待办：本地 R2–R6 提交尚未推送到远端（可通过终端私密 token 卡或 git push）；阶段 tag 尚未创建。

## 5. 未决事项与下一步

1. **性能门禁决策**：按路线图 §1.4 的触发条件，建议评估/落地 PyO3 进程内扩展（仅纯函数热点，sidecar 保留给后续检索内核）；备选：修订性能门禁口径或接受 IPC 现状后进入 Phase 2。未决策前不进入 Phase 2。
2. 性能门禁通过（或经批准修订）后，按 §7 打阶段回滚 tag `phase-1-chunking-v0.1.0`。
3. 推送远端并确认 GitHub Actions 全绿（含新增 Python 测试不受 CI 影响；CI 仅跑 cargo fmt/clippy/test/audit）。

**门禁口径变更决议（2026-12-16 巡检补记）**：决策人=用户（2026-12-15 确认落地 PyO3）；依据=路线图 §1.4「IPC 占比 >20% 时再评估 PyO3 进程内扩展」（实测 IPC 占端到端 84%–88%，见 §2）；变更=selfcheck 性能门禁由 sidecar 单口径改为分后端验收（PyO3 必须达标、sidecar 仅隔离形态不承诺端到端速度）；影响=M1.1–M1.5 后续均按此口径引用，横向性能数字不可跨口径直接比较（统一基线表见路线图 §5.4）。

## 6. 路线图 §1.4 触发与后续更新（PyO3 进程内扩展，用户选定落地）

2026-12-15 用户确认「落地 PyO3 进程内扩展」后，新增进程内后端并按其验收性能门禁：

- **实现**：新增 `crates/pyext`（crate `openfic-pyo3`，模块名 `openfic_chunking_pyo3`，PyO3 0.29 + `abi3-py39`，`detach` 释放 GIL 后调用 `openfic-chunking` 纯函数；初版 0.24 曾触发 RUSTSEC-2026-0176/0177，已升级至 0.29.3）；桥接新增 `OPENFIC_RUST_CHUNKING_BACKEND=sidecar|pyo3`（缺省 sidecar；pyo3 导入失败时记录回退原因并自动回退 sidecar，再失败降级 Python）；构建脚本 `tools/build_pyo3.ps1` 在 Windows 将 `target/release/openfic_chunking_pyo3.dll` 复制为 `bridge/_pyo3/openfic_chunking_pyo3.pyd`（已加入 `.gitignore`，不入库；本机无可用 maturin wheel，不走 maturin）。
- **门禁变更**：性能门禁按后端分别验收——**PyO3 后端 P95 必须 ≤ Python**；sidecar 后端（stdio IPC）保留为进程隔离形态，不再作为分块性能门禁（与路线图 §1.4「IPC 占比 >20% 时再评估 PyO3」一致）。
- **实测（`chunk_size=800, chunk_overlap=100`，Python 直调 vs `bench.py --backend pyo3` 含桥接，Python 15 次/Rust 30 次）**：

| 文本字符数 | Python P50 / P95 (ms) | Rust(pyo3) P50 / P95 (ms) | P95 加速（Python/Rust） | 首调 (ms) |
|---|---|---|---|---|
| 5,003 | 0.087 / 0.094 | 0.062 / 0.079 | 1.18x ✅ | 0.10 |
| 50,017 | 0.999 / 1.065 | 0.684 / 0.774 | 1.38x ✅ | 0.67 （0.29.3 复测 P95 0.665 ms，1.27x，仍通过） |
| 200,024 | 3.661 / 3.835 | 2.583 / 2.748 | 1.40x ✅ | 2.82 |

- **回归（双后端）**：`cargo fmt/clippy/test` 全绿（26 项）；`compare.py` 412/412；`ipc_fault_check.py` 15/15；`bridge/tests` 13 项（含同进程二次构造 pyo3 桥接不回退回归）；`bridge_shadow_check.py --backend sidecar|pyo3` 各 5/5（均打印真实 client 类型与回退原因）；`rollback_drill.py --backend sidecar|pyo3` 各 4/4（pyo3 分支验证扩展工作与缺失降级，扩展缺失场景用全新子进程验证，不用已缓存模块结论冒充）；`bench.py --backend pyo3` 通过、`--backend sidecar` 仍 FAIL（0.43x–0.51x，与 §2 一致）。
- **结论更新**：P1-6 六项验收按 PyO3 后端口径**全部通过**；M1.5 达成，可进入 Phase 2。推送后 Windows CI 首次在 `audit` 步骤失败，根因为 pyo3 0.24.2 命中 RUSTSEC-2026-0176/0177；升级至 0.29.3 并适配 `detach` 后重新推送，提交 `2153ee8` 的 windows（fmt/clippy/test/audit）与 linux 冒烟均 success。阶段 tag `phase-1-chunking-v0.1.0` 已通过 Git Data API 创建并校验：远端 tag 对象 `fac33c1b…` 解析到提交 `b0c63ef`（当前分支 HEAD，双 CI 已绿）；本地同名 tag 仅 tagger/时间头不同、目标提交相同。
