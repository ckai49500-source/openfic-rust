# Phase 5 插件沙箱立项（plugin-sandbox）

> 范围：路线图 §3.7 / §8.4。同一 manifest + 同一能力网关，三种入口形态：`python`（现状保留）、`process`（独立子进程 + stdio 协议 + 配额）、`wasm`（wasmtime）。验收（M5）：越权被拒、超配额被终止、崩溃自动禁用、审计可追溯；现有 Python 插件零改动可用。
> 用户决策（2026-12-16）：WASM 运行时选 **wasmtime**；配额字段新增 **`resource_limits`**（不复用现有 `resources` 公开资源根目录字段）。
> 基线审计（只读）：主仓 `app/plugins/{manifest,host,gateway,checker,packages}.py`；现有 manifest 为字符串 `entry`（仅 `.py`）、`resources` 是公开资源根、`capabilities` 为资源读写 + 特殊能力集合、`network_hosts` 为主机名 allowlist。现有 Python 插件是同进程 importlib 加载（`spec_from_file_location`）+ `register(host)`，能力由 host 在注册网关处拦截。

## 设计口径（兼容优先）

| 项 | 口径 |
|---|---|
| manifest 兼容 | 旧字段全部保留：字符串 `entry`、`resources`（公开资源根）、`capabilities`、`network_hosts`、`views`、`settings` 不变语义；`entry.kind` 缺省按 `python`，字符串 entry 按现状 `.py` 处理 |
| 新增字段 | 顶层可选 `resource_limits`：`timeout_seconds`、`memory_bytes`（process 观测/WASM 上限声明）、`fuel`（WASM 专用）、`max_concurrent`；未声明用沙箱默认值，非法值在 validate 阶段拒绝 |
| 能力模型 | 沿用主仓 `CAPABILITIES` 白名单口径；未声明即拒绝。process/wasm 的能力调用先由 Rust 沙箱按 manifest 拦截（`capability_denied`），再由 Python host 网关二次拦截 |
| 文件边界 | 公开资源根 + 插件私有目录之外一律拒绝；路径规范化后必须仍在允许根内，逃逸记 `path_escape_denied` 审计 |
| 网络边界 | 声明 `network` 能力且主机在 `network_hosts` allowlist 内才允许外联意图；未声明一律拒绝（记 `network_denied`）。子进程本身不做系统级断网，隔离靠协议前拦截 + 进程边界 |
| 状态机 | `installed -> validated -> enabled(running) -> disabled`；崩溃 `crashed` 自动禁用并退避（计数落审计）；越权/超配额重复触发转 `quarantined` 需人工解除语义由 host 侧保留，Rust 只回报状态与原因 |
| 审计 | 每次 validate/invoke/supervise 记录：plugin_id、能力、耗时、结果码、配额消耗计数；只保留计数与哈希，不记 payload 正文与密钥。**审计契约**：字段=`AuditRecord{plugin_id, action, capability, result(错误码), elapsed_ms, quota_used(=invoke 时 in_flight)}`；环容量=**200 条/插件 runtime，超出从头丢弃（drain），仅内存环不落盘**；读取=`plugin.audit` 返回该 runtime 当前环快照。局限：无时间戳、跨重启不持久；「可追溯」=单进程生命周期内可还原最近 200 次操作的插件/能力/结果码，不等于全量审计日志 |
| 回滚 | `OPENFIC_RUST_PLUGIN_SANDBOX=off\|shadow\|on`；off 时只走现有 Python host，行为零变化；旧 manifest 无新字段仍可 validate |

## 首期交付拆分

| 子项 | 交付物 | 验收要点 |
|---|---|---|
| P5-1 sandbox crate | `crates/sandbox`：ManifestView 解析校验、状态机、审计环、配额判定、路径/网络/能力拒绝 | 未知 entry.kind、未知能力、非法配额、路径逃逸全部拒绝且有错误码 |
| P5-2 process 沙箱 | 子进程监督：拉起/握手/调用/超时 kill/崩溃自动禁用与退避（重启前先重置状态机）、并发上限；写请求后先查 WorkingSet 再收包 | 正常子进程可调用且第二次 invoke 不失效；超时被终止；超内存被终止；崩溃被禁用；超并发被拒 |
| P5-3 wasm 沙箱 | wasmtime 实例：fuel + 内存上限、能力前置拦截、无 WASI 宽松授权 | 合法模块可运行；超 fuel/内存被终止；未声明能力被拒；非法模块被拒 |
| P5-4 协议与桥接 | sidecar `plugin.validate/invoke/supervise/audit` + Python `PluginSandboxBridge`（off/shadow/on） | shadow 与 Python host 口径一致；on 失败降级且不泄漏异常 |
| P5-5 兼容与封口 | 旧 fixture manifest 回归、故障注入、双 CI、复核记录、路线图 M5 | 三个现存 fixture 均可 validate（旧字段语义不变） |

## 退出条件（M5）

- 越权被拒、超配额被终止、崩溃自动禁用有可重复的故障注入证据（错误码 + 状态迁移 + 审计记录齐全）。
- 现有 Python 插件零改动可用：须在只读副本/独立环境实际运行主仓 `tests/plugins/test_host.py`、`test_declarative.py`、`test_legacy_regressions.py` 并通过；仅 validate 不计兼容，未跑通前如实记录为未验证、不标记 M5。
- 双 CI 全绿后方可把路线图 M5 标记达成；WASM 分发体积在复核记录中实测（sidecar release 体积增量）。

## 风险与待确认

| # | 事项 | 等级 |
|---|---|---|
| 1 | wasmtime 依赖体积与 CI 编译时间（Windows+Linux 双 job） | 中：以 CI 实测为准，必要时只在 sidecar 启用 |
| 2 | process 配额必须强制执行：超时 kill、`max_concurrent` 超限拒绝、内存轮询 WorkingSet 超上限 kill（Windows Job Object 为升级项）；文件/网络仅协议层拦截，无 OS 级强制隔离，不得宣称系统级隔离 | 高 |
| 3 | 主仓未提交变更多，manifest 以审计时点快照为准 | 低 |
- WASM 隔离依赖随 sidecar 一并部署 `openfic-wasm-worker`：`resolve_wasm_worker` 优先环境变量，其次当前 exe 同目录；spawn 失败回专用错误码 `wasm_worker_missing`（含部署提示），不再回 `io`/`internal_error`。

## 体积预算与发布清单（2026-12-16 用户确认）

- **体积预算（已确认）**：sidecar release ≤ **300 MiB** 软上限（2026-12-16 用户确认；实测 226.2 MiB，预留 wasmtime 后续安全升级余量；超限须在复核记录中说明拆分方案，如 ASR/检索按需裁剪）。wasm-worker 实测 9.5 MiB，一并计入发布包体积。
- **发布包强制清单**：`openfic-sidecar(.exe)` + `openfic-wasm-worker(.exe)` **同目录**（缺 worker 时全部 wasm 插件不可用，仅回 `wasm_worker_missing`）；可选环境变量 `OPENFIC_WASM_WORKER` 指向 worker 绝对路径。
- 签名链路仍待确认，不在本预算内。

## 复核记录（2026-12-16，本地实测 + 双 CI 全绿封口）

| 项 | 证据 |
|---|---|
| 越权/逃逸拒绝 | `crates/sandbox` 单测 4 项 + `sandbox_exec` 集成测试（未知能力/路径逃逸拒绝）：validate 阶段拒绝，错误码含 `capability_denied`/`path_escape_denied` |
| 超配额终止 | `sandbox_exec` 9 项：process 超时 kill、超内存 kill（WorkingSet 轮询）均回 `quota_exceeded`；WASM fuel 耗尽、内存超限终止（子进程隔离，宿主以无回包/错误链 `Trap::OutOfFuel` 判定）；worker 缺失回 `wasm_worker_missing`（部署错误，新增回归测试） |
| 崩溃自动禁用 | 状态机 `crashed` 迁移 + 审计环记录；process/wasm 两条路径均经 sidecar `plugin.invoke` 独立线程分发可达 |
| 审计可追溯 | `plugin.audit` 读对应 runtime 审计环：plugin_id、能力、耗时、结果码、配额计数；不含 payload 正文 |
| 现有插件零改动可用 | 只读副本（`.tmp/p5-compat`）+ Python 3.12.16 + 主仓 `backend/.venv` site-packages 实跑主仓 `tests/plugins/test_host.py`、`test_declarative.py`、`test_legacy_regressions.py`：**154 passed，pytest exit=0**；运行前后主仓 `git status --short` 行数均为 284（未被写入）。缺失的 `jsonschema` 仅装入副本旁临时目录，未改主仓环境 |
| 依赖审计 | wasmtime 24.0.13 有 25 条 OSV 漏洞 → 升级至 **36.0.24**（OSV 0 漏洞）；全量 619 包 OSV 批量审计：0 条未忽略漏洞，仅 CI 已知的 5 条 unmaintained 忽略项命中（chrono/chrono-tz/humantime/paste/unsafe-libyaml） |
| Rust 测试 | `openfic-sandbox` 单测 4 + `sandbox_exec` 9、`openfic-ipc` 3、`openfic-sidecar` 协议 16 全过（run 49744217042 双 CI 复验）；`cargo fmt --check` 通过。注：wasmtime 36 升级后 fuel 错误链形状变化（顶层仅 backtrace 上下文），已改按错误链匹配 `Trap::OutOfFuel` 与 limiter bail 文本；wasm 五项测试以 `WASM_ENV_LOCK` 串行化环境变量 |
| Python 桥接 | `test_plugin_shadow.py` 8、`test_runtime_shadow.py` 12、`test_sidecar_supervisor.py` 1 全过 |
| 分发体积（实测） | release（2026-12-16 以 lancedb 0.30/lance 7 重建复测）：`openfic-sidecar.exe` **204.78 MiB**（降级前 226.2 MiB，减少 21.42 MiB/-9.5%）、`openfic-wasm-worker.exe` **9.47 MiB**（与 9.5 MiB 基本持平）；预算 ≤300 MiB 仍满足，无体积回归。附带：`openfic-sidecar.exe` release 冒烟通过（health 39.4ms ok、chunk_split 正常）；wasmtime 36 静态链入 worker 以隔离 trap 的 non-unwinding panic |
| 双 CI 封口 | run **49744217042**（`bdb13db`，含 worker 错误码与巡检文档修复）completed/success：Windows 的 fmt/clippy/test/audit 与 Linux 的 build/test 全部实际执行且成功（前序全绿轮次 49723577447/49727368650 保留为历史）。期间修复：ASR 文档注释 doc_lazy_continuation（`d819d50`）、sandbox 四项 clippy 与 Linux 测试可移植性（`29b51f4`）、sherpa 预构建缓存残缺时清理重下载（`3cd5cb7`）、`wasm_worker_missing` 部署错误码与 wasm 测试串行锁（`bdb13db`）；M5 已在路线图打勾，回滚 tag `phase-5-plugin-sandbox` 指向提交 1b8a419（其代码与 bdb13db 相同、仅文档引用差异），对应 run 49747219204 已核实 completed/success（文档措辞修正提交 8b14441 的 run 49749414306 亦双 job 全绿） |
