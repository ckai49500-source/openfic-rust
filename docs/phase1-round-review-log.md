# Phase 1 分轮执行与复核巡检记录（P1-1 ~ P1-6）

> 范围：`docs/rust-migration-roadmap.md` §3.3 / `docs/phase1-chunking-ipc.md` §5 的 P1-1 ~ P1-6 六个子任务，按顺序逐轮执行。
> 规则：每完成一轮，先用**与此前轮次不同**的复核方法巡检该轮结果，记录复核方法、检查项、发现问题、处理结果、是否通过；通过后才进入下一轮。
> 环境：Windows 10 x64、cargo/rustc 1.100.1、Python 3.13.14、分支 `phase/1-chunking`；separator 采用原始输入口径（与 `tools/export_fixtures.py` 一致）。

## 总览

| 轮次 | 子任务 | 复核方法（与本轮执行/此前轮次的差异） | 发现问题 | 处理结果 | 是否通过 |
|---|---|---|---|---|---|
| R1 | P1-1 脚手架 | 干净克隆重建（仅用已提交内容在临时目录重新构建并跑 fmt/clippy/test） | 本机未装 cargo-audit；由远端 CI audit 证据补齐 | 无代码改动；核对 GitHub Actions 该提交 windows/linux 均 success | 通过 |
| R2 | P1-2 语料与期望 | 独立重算 + 规则覆盖矩阵（不调用导出脚本，直接加载主仓 Python 重算哈希） | 黄金语料缺少配置钳制（chunk_overlap ≥ chunk_size）用例 | 新增 `config_clamp` 合成/期望用例并重导出，12 用例 golden 通过 | 通过（修复后） |
| R3 | P1-3 分块移植 | 随机差分测试（400 随机 + 12 黄金，Rust CLI vs 主仓 Python 逐条比对） | 新增单测一处 overlap 预期写错；fmt 曾不合规 | 用 Python 实测修正断言；cargo fmt 后 fmt/clippy/test 全绿；412/412 一致 | 通过 |
| R4 | P1-4 IPC/sidecar | 协议故障注入（独立 Python 脚本驱动 sidecar：流水线、非法参数、坏帧/超大帧头、EOF、大报文、强杀） | 未发现协议缺陷 | 故障巡检 15/15 通过；Rust 协议集成测试 10 项通过 | 通过 |
| R5 | P1-5 Python 桥接 | 端到端黑盒巡检（环境变量开关 + 真实 sidecar + 112 条语料统计影子差异与降级） | 执行测试时发现影子差异用例预期写反、stdout 未关闭 ResourceWarning（均已修）；复核未发现新问题 | 桥接单测 10 项通过；黑盒 5/5 场景通过（shadow_diffs=0、fallbacks=0） | 通过 |
| R6 | P1-6 验收与回滚演练 | 全量回归复跑 + 回滚/崩溃/降级演练 + 文档状态核对（与 R5 正常路径影子统计不同） | 性能门禁未通过：Rust+IPC P95 慢于 Python 约 2 倍；定位并优化了 Rust 重复计数/重分配（纯计算已快约 3 倍），但 IPC 编解码+管道占端到端 84%–88%（>20% 触发 §1.4 PyO3 再评估） | 已出验收报告；其余 5 项通过；性能门禁未通过、M1.5 未达成，待用户决策 PyO3/豁免 | 不通过（仅性能门禁） |
| R6-PyO3 | PyO3 进程内扩展（用户选定后回补 R6） | 后端显式巡检（`--backend pyo3|sidecar` 打印真实 client 类型与回退原因；扩展缺失用全新子进程验证；双后端全量回归） | ① `.dll` 需复制为 `.pyd` 才能 import；② 同进程二次 `exec_module` 同一扩展失败且被静默吞掉回退 sidecar（曾冒充 pyo3 结果）；③ drill/shadow 的 pyo3 期望未区分后端 | ① build 脚本改名复制并验证导入；② 加载器缓存模块 + 桥接记录 `_pyo3_load_error` + 双构造回归测试；③ 脚本按后端分支期望并重跑双后端全绿；bench pyo3 P95 快于 Python 1.18x–1.41x | 通过（PyO3 后端口径性能门禁通过） |

## 详细记录

### Round 1 — P1-1 脚手架

- **执行内容**：`cargo metadata` 确认 workspace 3 个成员（openfic-chunking / openfic-ipc / openfic-sidecar）；本地实跑 `cargo fmt --all -- --check`（exit 0）、`cargo clippy --workspace --all-targets -- -D warnings`（exit 0）、`cargo test --workspace`（8 项全通过）；`git check-ignore` 确认 `target/` 被忽略、`Cargo.lock` 已入库。
- **复核巡检（进入 R2 前）**：
  - **复核方法**：干净克隆重建——`git clone --no-hardlinks` 到临时目录，仅基于已提交内容重新执行 fmt/clippy/test，检查提交状态可独立构建，且未跟踪文件不会进入构建。（与 R1 执行时在原工作区直接跑门禁的角度不同。）
  - **检查项**：克隆 HEAD 为 `2477cc4`、克隆内不存在未跟踪的 `tools/push_via_api.py`、CRLF 语料 SHA-256 与 `input_sha256` 一致、fmt/clippy/test 全绿、构建后 git status 干净。
  - **发现问题**：① 本机未安装 `cargo-audit`，本地无法执行 audit；② 无其他问题。
  - **处理结果**：查询 GitHub Actions 该提交（`2477cc45f5739524511a8970dd6e83bc462fb1ed`）运行结果：`windows (fmt / clippy / test / audit)` success、`linux (build / test smoke)` success，补齐 audit 门禁证据；干净克隆 8 项测试全通过，CRLF 语料哈希 `8a16c9ab…db26` 与期望一致。
  - **是否通过**：通过。

### Round 2 — P1-2 语料与期望

- **执行内容**：`tools/make_synthetic.py --out <临时目录>` 重新生成 11 个合成语料；在临时 fixtures 目录（复制 cases.json + synthetic）运行 `tools/export_fixtures.py` 重新导出 11 个期望文件；与仓库现有文件逐字节 SHA-256 比对，全部一致；cases/synthetic/expected 三类文件集合一致。
- **复核巡检（进入 R3 前）**：
  - **复核方法**：独立重算 + 规则覆盖矩阵——不调用 `export_fixtures.py`，直接加载主仓 `chunking.py` 按 cases 参数重算每个分块哈希与输入哈希，校验 JSON 字段集合与元数据一致性，并用脚本统计文档 §2 每条行为规则的语料覆盖。（与 R2 执行时“重跑生成器 + 字节比对”的角度不同。）
  - **检查项**：expected JSON 键集合（name/chunk_size/chunk_overlap/input_sha256/chunk_sha256/separator）、name 与参数匹配 cases.json、input_sha256 按原始字节重算、chunk_sha256 用主仓 Python 重算、separator 按原始输入重算、12 项规则覆盖矩阵。
  - **发现问题**：11 项规则有覆盖；`配置钳制（chunk_overlap >= chunk_size / chunk_size <= 0）` 为 MISS（仅有 Rust 单测，无黄金语料）。
  - **处理结果**：在 `tools/make_synthetic.py` 的 CASES 与 `fixtures/cases.json` 新增 `config_clamp`（文本 `段落一\n段落二`，chunk_size=5，chunk_overlap=99），重新运行生成器与导出脚本得到 `fixtures/synthetic/config_clamp.txt` 与 `fixtures/expected/config_clamp.json`；`cargo test --workspace` 12 用例 golden 通过。
  - **是否通过**：通过（修复覆盖缺口后）。

### Round 3 — P1-3 分块移植

- **执行内容**：为 `crates/chunking` 补齐 8 个单元测试（分隔符/码点计数、空或纯空白、短文本整段返回、CRLF、长段按句切+硬切、overlap 边界与配置钳制、多字节字符硬切不拆分、Python `strip()` 含 U+001C–U+001F 空白口径），加上原有 2 个共 10 项；`cargo fmt --all`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。
- **复核巡检（进入 R4 前）**：
  - **复核方法**：随机差分测试——固定种子 20261215 生成 400 条随机语料（含中英文、句读标点、emoji、CRLF、单/双换行、首尾空白，随机 chunk_size 0~80 与 chunk_overlap 0~99 含超限钳制）+ 12 条黄金用例，经 Rust `split_cli` 子进程（`cargo run -p openfic-chunking --example split_cli`）与主仓 `RecursiveCharacterChunker` 逐条比较 `chunks` 与 `separator`。（与 R2 的固定语料独立重算 + 覆盖矩阵、R3 执行的单测角度不同。）
  - **检查项**：412 条用例的 chunks 顺序与内容完全一致、separator 一致、Rust CLI 无解析错误/无响应、fmt/clippy 回归。
  - **发现问题**：① 新增单测初版把 overlap 超限期望误写为 `["段落一","落一段落二"]`（实际上一块仅 3 字，尾部取整块，主仓 Python 实测为 `["段落一","段落一段落二"]`）；② 编辑后 `cargo fmt --check` 一度 exit 1。
  - **处理结果**：按主仓 Python 实测修正断言并 `cargo fmt --all`，fmt check 回归 0；`python tools/compare.py` 输出 `OK: 412/412 cases matched`；clippy 回归 0。
  - **是否通过**：通过。

### Round 4 — P1-4 IPC/sidecar

- **执行内容**：实现 `crates/sidecar` stdio 服务：首帧解析为 hello（容忍额外 `capabilities` 字段），协议版本不匹配返回 `version_mismatch`；握手成功返回 `ready`（methods = chunk.split / health / version）；请求循环支持 `chunk.split`（调用 `openfic_chunking::split_text`，返回 chunks/separator/elapsed_ms）、`health`（`{status:"ok"}`）、`version`；错误码覆盖 `handshake_required` / `invalid_hello` / `invalid_params` / `unknown_method` / `invalid_frame`，单帧上限沿用 openfic-ipc 的 16 MiB；stdout 只写协议帧。新增 `crates/sidecar/tests/protocol.rs` 10 项集成测试（握手/方法、空文本、版本不匹配、未握手、坏 hello、非法参数与未知方法后连接存活、坏 JSON、超大帧头、握手前 EOF）。`cargo fmt --all`、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全绿。
- **复核巡检（进入 R5 前）**：
  - **复核方法**：协议故障注入——新增独立 Python 脚本 `tools/ipc_fault_check.py` 直接驱动编译出的 `openfic-sidecar.exe`，覆盖正常集成测试之外的对抗性输入与流边界（流水线 5 帧不等待读取、连续 4 类非法参数 + 未知方法、3 类握手异常、坏 JSON/超大帧头/0xFFFFFFFF 帧头、约 140KB 大报文、握手前后 EOF、强制 kill）。（与 R3 的随机差分比对角度不同。）
  - **检查项**：15 个场景——流水线响应顺序与 chunk.split 对主仓 Python 一致性、EOF 后 exit code 与 stdout 无多余字节、错误码序列与连接存活、握手异常退出码、坏帧错误码、大报文（81 块）与 Python 一致、握手前 EOF 无输出、强杀不挂起。
  - **发现问题**：未发现协议缺陷（15/15 PASS）。
  - **处理结果**：无需修复；脚本保留为 `tools/ipc_fault_check.py` 以便 P1-6 验收复跑。
  - **是否通过**：通过。

### Round 5 — P1-5 Python 桥接

- **执行内容**：新增 `bridge/openfic_rust_bridge/`（`__init__.py` 门面 + `sidecar_client.py` 客户端）：
  - 环境变量 `OPENFIC_RUST_CHUNKING=off|shadow|on`（默认 off，未知值按 off）；`OPENFIC_RUST_SIDECAR`、`OPENFIC_CHUNKING_PY`、`OPENFIC_RUST_SHADOW_LOG` 可配置。
  - `SidecarClient`：stdio 长度前缀帧、hello/ready 握手校验、2s 请求超时（启动握手 5s）、失败即终止进程并在下次调用重连。
  - `RustChunkingBridge.split_text(text, chunk_size, chunk_overlap)`：off 仅调 Python；shadow 返回 Python 结果并对比 Rust 的 chunks 与原始口径 separator，差异/异常只计数与写 JSONL（仅哈希与计数，不写原文）；on 优先 Rust，任何异常自动降级回 Python 且不向上层泄漏。`stats` 暴露 calls/rust_ok/rust_errors/fallbacks/shadow_checked/shadow_diffs/python_calls。
  - 新增 `bridge/tests/test_bridge.py` 10 项 unittest（off 不触达 client、环境变量与未知值、on 直用 Rust、on/shadow 12 黄金用例一致、shadow 差异记录且返回 Python、异常吞掉、sidecar 缺失降级、超时降级、close 幂等、`-W error::ResourceWarning` 通过）。
  - 执行期修复：① 影子差异用例中 fake 返回了正确分隔符导致 reasons 少了 separator，修正用例；② `SidecarClient.reset()` 未关闭 stdout 触发 ResourceWarning，补齐关闭。
- **复核巡检（进入 R6 前）**：
  - **复核方法**：端到端黑盒巡检——新增 `tools/bridge_shadow_check.py`，只通过环境变量（`OPENFIC_RUST_CHUNKING`/`OPENFIC_RUST_SIDECAR`）配置桥接，使用真实 `openfic-sidecar.exe` 与主仓 `chunking.py`，对 12 条黄金 + 100 条随机语料（固定种子 20261215）统计各模式结果与计数。（与 R4 的 sidecar 协议故障注入、以及 R5 执行阶段的单元测试角度不同。）
  - **检查项**：5 个场景各 112 条语料——off+sidecar 缺失（不接触 sidecar）、shadow+真实 sidecar（shadow_checked=112, shadow_diffs=0, rust_errors=0）、on+真实 sidecar（rust_ok=112, fallbacks=0, python_calls=0）、on+sidecar 缺失（fallbacks=112 结果不变）、shadow+sidecar 缺失（rust_errors=112 静默降级）。
  - **发现问题**：未发现新缺陷（5/5 场景 PASS，112 条逐条与 Python 一致）。
  - **处理结果**：无需修复；脚本保留为 `tools/bridge_shadow_check.py` 供 P1-6 验收复跑。主仓 `chunking.py` 仅只读加载，未做任何修改。
  - **是否通过**：通过。

### Round 6 — P1-6 验收与回滚演练

- **执行内容**：
  - 新增 `tools/bench.py` 做性能基准（主仓 Python 直调 vs Rust sidecar 经桥接 on，含 IPC；chunk_size=800/overlap=100；release sidecar）。首测 P95 劣于 Python（5k: 0.663 vs 0.117ms；50k: 4.368 vs 1.081ms），拆分发现 `split_text` 纯计算 2.214ms（50k）慢于 Python：打包段落时对累计 buffer 反复 `char_len()` 扫描并用 `format!` 重建字符串。
  - 优化 `crates/chunking/src/lib.rs`：`split_paragraphs/split_sentences` 改用借用切片、增量 `buffer_len` 判断合入、`push_str` 原地追加、`tail_chars` 反向按码点取尾、去掉 `with_overlap` 重复分配；修复一处 clippy lifetime 告警。回归：`cargo fmt/clippy/test` 全绿、`tools/compare.py` 412/412 一致。
  - 复测：Rust 纯计算 50k 0.261ms（Python 0.878ms，约 3.4x），但端到端 P95 仍为 Python 的 0.50x–0.52x（5k 0.304 vs 0.113ms；50k 2.205 vs 1.103ms；200k 9.486 vs 4.894ms）；耗时拆分 IPC 占比 84.4% / 86.4% / 87.7%。
  - 新增 `tools/rollback_drill.py`（开关切回 on→off、on/shadow 运行中 kill sidecar 自愈、sidecar 缺失/版本回退模拟降级）→ 4/4 通过。
  - 撰写 `docs/phase1-acceptance-report.md`；更新路线图 P1-4 ✅、P1-5 ✅、P1-6 🟡、M1.3 ✅、M1.4 ✅、M1.5 🟡（性能门禁未通过）。
- **复核巡检（结束本轮前）**：
  - **复核方法**：全量回归复跑 + 回滚/崩溃演练 + 文档一致性核对——与 R5 的“正常路径影子差异统计”不同，本轮从故障与回滚角度用 `tools/rollback_drill.py` 实际 kill sidecar 进程、切回 off、模拟 sidecar 不可用，并重新执行全部验收脚本与 Rust 门禁，核对 git 状态与文档记录一致。
  - **检查项**：cargo fmt/clippy/test；compare.py 412/412；ipc_fault_check.py 15/15；bridge unittest 10 项；bridge_shadow_check.py 5/5；rollback_drill.py 4/4；bench.py 性能门禁（复核数据与结论一致）；git 工作区仅预期改动。
  - **发现问题**：性能门禁未通过——IPC 编解码+管道占总耗时 84%–88%，即使 Rust 纯计算快约 3 倍，端到端 P95 仍劣化约 2 倍。
  - **处理结果**：如实记录为未通过，不修改门禁口径强行通过；按路线图 §1.4“IPC 传输占耗时 >20% 时再评估 PyO3”提交决策（PyO3 进程内扩展 / 修订门禁豁免）；未进入 Phase 2。
  - **是否通过**：**不通过（仅性能门禁未通过，其余 5 项通过）**。

#### R6 回补 — PyO3 进程内扩展（用户选定落地后）

- **执行内容**：新增 `crates/pyext`（PyO3 0.24 abi3-py39，模块 `openfic_chunking_pyo3`，`allow_threads` 调用纯函数）；桥接新增 `OPENFIC_RUST_CHUNKING_BACKEND=sidecar|pyo3`（缺省 sidecar；pyo3 不可用时记录 `_pyo3_load_error` 并回退 sidecar→Python）；`tools/build_pyo3.ps1` 将 Windows `.dll` 复制为 `bridge/_pyo3/*.pyd` 并验证导入；`tools/bench.py` 新增 `--backend`；`bridge_shadow_check.py`/`rollback_drill.py` 新增 `--backend` 并打印真实 client 类型；`.gitignore` 排除 `bridge/_pyo3/` 与 `*.pyd/*.dll`。本机无 maturin wheel（清华镜像无匹配分发），未走 maturin。
- **复核巡检（回补后）**：
  - **复核方法**：后端显式巡检——所有巡检脚本显式 `--backend` 并断言真实 client 类型，扩展缺失场景用全新子进程验证，两个后端分别跑全套回归。（与 R5 只查 sidecar 正常路径、R6 只查 sidecar 崩溃路径不同。）
  - **检查项**：`cargo fmt/clippy/test`（26 项）；`compare.py` 412/412；`ipc_fault_check.py` 15/15；`bridge/tests` 13 项（含同进程两次构造 `backend="pyo3"` 均挂 `Pyo3Client` 的回归）；`bridge_shadow_check.py --backend sidecar|pyo3` 各 5/5（pyo3 侧 `client=Pyo3Client, load_error=None`）；`rollback_drill.py --backend sidecar|pyo3` 各 4/4；`bench.py --backend pyo3 --sizes 5000,50000,200000` 三规模 P95 快于 Python 1.18x–1.41x、`--backend sidecar` 仍 FAIL（0.43x–0.51x）。
  - **发现问题**：① `build_pyo3.ps1` 只找 `.pyd`、Windows 产物为 `.dll`；② `load_pyo3_module` 对已加载模块二次 `exec_module` 失败且桥接静默回退 sidecar，曾使 `shadow(pyo3)/drill(pyo3)` 实际测到 sidecar；③ 缓存已加载扩展时，同进程「缺失」用例不再触发回退。
  - **处理结果**：① 脚本回退 `.dll` 并改名为 `.pyd`；② 加载器缓存模块（已加载直接复用）+ 桥接记录回退原因 + 双构造回归测试；③ 缺失回退改为全新子进程验证（`OPENFIC_RUST_PYO3` 指向不存在路径时在子进程得到 `fallbacks=1` 且结果不变）；④ drill/shadow 按后端分支期望后双后端全绿。
  - **是否通过**：通过（PyO3 后端口径下性能门禁通过，见 `docs/phase1-acceptance-report.md` §6）。
  - **后续修正（audit 门禁）**：推送后 Windows CI 的 `audit` 步骤失败，OSV 确认 `pyo3 0.24.2` 命中 RUSTSEC-2026-0176（PyList/PyTuple 迭代越界读）与 RUSTSEC-2026-0177（缺少 `Sync` 界），均于 0.29.0 修复。已将 `crates/pyext/Cargo.toml` 的 pyo3 升级为 `0.29`（锁定 0.29.3，移除 memoffset 等旧传递依赖）、适配 `allow_threads`→`detach`、重建 `.pyd` 并回归 fmt/clippy/test、`compare.py` 412/412、桥接 13 项、`bench.py --backend pyo3`（P95 加速 1.27x–1.33x）全绿；待重新推送确认双 CI 后再打 tag。后续：修正提交 `2153ee8` 推送后双 CI 全绿（windows audit 通过、linux success），已通过 Git Data API 创建并校验回滚 tag `phase-1-chunking-v0.1.0`（远端对象 `fac33c1b…` → 提交 `b0c63ef`，与分支 HEAD 一致）。
