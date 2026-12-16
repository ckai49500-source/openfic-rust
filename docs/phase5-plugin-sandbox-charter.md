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
| 审计 | 每次 validate/invoke/supervise 记录：plugin_id、能力、耗时、结果码、配额消耗计数；只保留计数与哈希，不记 payload 正文与密钥 |
| 回滚 | `OPENFIC_RUST_PLUGIN_SANDBOX=off\|shadow\|on`；off 时只走现有 Python host，行为零变化；旧 manifest 无新字段仍可 validate |

## 首期交付拆分

| 子项 | 交付物 | 验收要点 |
|---|---|---|
| P5-1 sandbox crate | `crates/sandbox`：ManifestView 解析校验、状态机、审计环、配额判定、路径/网络/能力拒绝 | 未知 entry.kind、未知能力、非法配额、路径逃逸全部拒绝且有错误码 |
| P5-2 process 沙箱 | 子进程监督：拉起/握手/调用/超时 kill/崩溃自动禁用与退避、并发上限 | 正常子进程可调用；超时被终止；崩溃被禁用；超并发被拒 |
| P5-3 wasm 沙箱 | wasmtime 实例：fuel + 内存上限、能力前置拦截、无 WASI 宽松授权 | 合法模块可运行；超 fuel/内存被终止；未声明能力被拒；非法模块被拒 |
| P5-4 协议与桥接 | sidecar `plugin.validate/invoke/supervise/audit` + Python `PluginSandboxBridge`（off/shadow/on） | shadow 与 Python host 口径一致；on 失败降级且不泄漏异常 |
| P5-5 兼容与封口 | 旧 fixture manifest 回归、故障注入、双 CI、复核记录、路线图 M5 | 三个现存 fixture 均可 validate（旧字段语义不变） |

## 退出条件（M5）

- 越权被拒、超配额被终止、崩溃自动禁用有可重复的故障注入证据（错误码 + 状态迁移 + 审计记录齐全）。
- 现有 Python 插件零改动可用：三个 fixture（declarative/regression/local-skill-importer）仅 validate 通过即计兼容（本机无其完整运行环境时如实记录边界）。
- 双 CI 全绿后方可把路线图 M5 标记达成；WASM 分发体积在复核记录中实测（sidecar release 体积增量）。

## 风险与待确认

| # | 事项 | 等级 |
|---|---|---|
| 1 | wasmtime 依赖体积与 CI 编译时间（Windows+Linux 双 job） | 中：以 CI 实测为准，必要时只在 sidecar 启用 |
| 2 | Windows 子进程强杀/句柄回收与 process 配额（Job Object）首期只做观测计数，不做系统级强制 | 中 |
| 3 | 主仓未提交变更多，manifest 以审计时点快照为准 | 低 |
