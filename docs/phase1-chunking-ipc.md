# Phase 1 详细实施计划：分块（chunking）Rust 化 + IPC 骨架 + 影子对比

> 目标平台：**仅 Windows 桌面**（首期）。协议与代码保持平台中立，后续可补 Linux/Docker。
> 前置确认：嵌入/重排暂留 Python；LanceDB 索引目录要求 **Rust 与 Python 双读互操作**；中文 FTS 采用「查询级一致 + 召回容忍」（见 §7）。

## 1. 目标与范围

### 1.1 目标
1. 用 Rust 实现与 Python **逐块等价**的 `RecursiveCharacterChunker`。
2. 建立本地 IPC 骨架（握手、版本协商、超时、降级），为 Phase 2 检索内核铺路。
3. 以**影子模式**验证等价性与性能，**不改变任何对外行为**。

### 1.2 范围内
| 项 | 说明 |
|---|---|
| `crates/chunking` | 纯函数分块实现 + 单测 |
| `crates/ipc` | 协议定义、握手、版本协商、编解码、超时 |
| `crates/sidecar` | 可执行程序（named pipe 服务） |
| `bridge/`（Python 侧） | 可选调用适配 + 影子对比 + feature flag |
| `fixtures/` | 从 Python 导出的黄金语料与期望分块 |
| `tools/` | 语料导出、等价性比对、性能基准脚本 |

### 1.3 明确排除
LanceDB 索引/查询、嵌入与重排、`service.py` / `chapter_index.py` / `index_status.py` 编排层、REST 契约、前端、桌面端打包。

## 2. 待复刻的现有行为（必须逐条对齐）

来源：`backend/app/retrieval/internal/indexing/chunking.py`

1. **分隔符探测**：文本含 `\n\n` → 用 `\n\n`；否则用 `\n`。
2. **段落切分**：按分隔符切分，`strip()` 后丢弃空段。
3. **贪心打包**：段落长度 ≤ `chunk_size` 时尝试与缓冲区合并（以分隔符连接），超限则落块。
4. **超长段落**：按句子分隔符 `("。","！","？","!","?","…","\n")` 二次切分，仍超长按 `chunk_size` 硬切。
5. **重叠**：`chunk_overlap` 取上一块尾部若干字符作为下一块前缀。
6. **计数口径**：长度按 **Unicode 码点数**（Python `len`），Rust 必须用 `chars().count()`，禁止按字节。
7. **归一化**：入口 `text.strip()`；空文本返回空列表；长度 ≤ `chunk_size` 时整段返回。

## 3. 目录结构

```
openfic-rust/
├─ Cargo.toml                 # workspace
├─ crates/
│  ├─ chunking/               # 纯函数，无 IO
│  ├─ ipc/                    # 协议 + 编解码 + 握手
│  └─ sidecar/                # 可执行：named pipe 服务
├─ bridge/
│  └─ openfic_rust_bridge/    # Python 侧调用适配（后续接入主仓）
├─ fixtures/
│  ├─ corpus/*.txt            # 黄金语料
│  └─ expected/*.json         # Python 侧期望分块
├─ tools/
│  ├─ export_fixtures.py      # 从 Python 导出语料与期望
│  ├─ compare.py              # 等价性比对
│  └─ bench.py                # 性能基准
└─ docs/
   └─ phase1-chunking-ipc.md
```

## 4. IPC 协议 v1

- **传输**：Windows named pipe `\\.\pipe\openfic-rust-<pid>`；4 字节大端长度前缀 + UTF-8 JSON。
- **握手**：`hello {protocol_version, client, capabilities}` → `ready {protocol_version, server_version, methods}`；版本不匹配返回错误并触发 Python 降级。
- **方法**：
  - `chunk.split {text, chunk_size, chunk_overlap}` → `{chunks: string[], sep: string, elapsed_ms: number}`
  - `health` → `{status}`
  - `version` → `{server_version, protocol_version}`
- **约束**：单次请求体上限（如 16 MiB）；调用超时 2s；失败/超时**自动降级回 Python**，不抛给上层。
- **[待确认]** named pipe 还是 stdio（stdio 更易跨平台与调试，named pipe 更符合 Windows 桌面）。

## 5. 分阶段任务

| 任务 | 内容 | 产出 |
|---|---|---|
| P1-1 脚手架 | Cargo workspace、crate 划分、CI（build/test/clippy/fmt/audit）、golden 测试框架 | 可构建仓库 + CI 绿 |
| P1-2 语料与期望 | 用 Python 导出真实章节 + 合成边界用例及期望分块 | `fixtures/` |
| P1-3 chunking 移植 | Rust 实现 + 单测（覆盖 §2 全部细则） | `crates/chunking` |
| P1-4 IPC 骨架 | 协议、握手、版本协商、超时、sidecar 可执行 | `crates/ipc`、`crates/sidecar` |
| P1-5 Python 桥接 | feature flag（`off`/`shadow`/`on`）+ 影子对比（只记录不返回） | `bridge/` |
| P1-6 验收与回滚演练 | 等价性、性能、降级、回归 | 验收报告 |

## 6. 测试与验收

### 6.1 测试矩阵
| 层 | 内容 |
|---|---|
| Rust 单测 | §2 每条规则 + 边界（空、单段、超长、混合分隔符、`\r\n`、overlap 边界、emoji/繁体） |
| 跨语言等价 | 黄金语料**逐块哈希一致**（含块数、顺序、内容） |
| 协议 | 握手成功/版本不匹配/非法参数/超大报文/超时/断连 |
| 故障注入 | sidecar 崩溃、慢响应、管道断开 → 必须自动降级且不泄漏异常 |
| 回归 | 开关 `off` 时现有后端测试全绿（行为零变化） |

### 6.2 退出条件（全部满足才算 Phase 1 完成）
1. 黄金语料 **100% 逐块一致**（含全部边界用例）。
2. 影子模式连续运行期间**差异计数为 0**。
3. 性能不低于 Python 基线（P95 不劣化）。
4. 开关 `off` 时行为与现状完全一致。
5. sidecar 异常时自动降级，Python 侧无错误泄漏。

## 7. 中文 FTS 一致性口径（推荐，已采纳）

- **要求「查询级一致 + 召回容忍」，不要求逐字符分词一致**：
  1. 同一索引目录 **Python 写 / Rust 读、Rust 写 / Python 读** 双向可用。
  2. 相同查询文本下 **Top-K 集合重合度 ≥ 阈值**（建议 Recall@10 ≥ 0.9），RRF/BM25 分数允许相对误差（建议 ≤ 1%）。
  3. 边界用例必须一致：空查询、纯标点、超长查询、含 emoji/繁体。
  4. 索引构建参数（分词器、lowercase、ngram）必须**显式写入契约**，Rust 侧禁止使用隐式默认值。
  5. 若分词行为出现差异，优先**对齐 tantivy 版本/配置**，不自行实现分词。

## 8. 回滚方案

- 运行时开关：`OPENFIC_RUST_CHUNKING=off|shadow|on`，`off` 即完全走 Python。
- sidecar 版本钉死；启动失败或握手不匹配自动降级。
- Phase 1 为**纯函数**，不写任何数据，无数据回滚问题。
- 保留 Python 实现，至少一个发布周期不删除。

## 9. 风险与缓解

| 风险 | 缓解 |
|---|---|
| Unicode 计数口径错误（按字节切中文） | 单测覆盖中文/emoji；统一 `chars().count()` |
| `\r\n` 归一化差异 | 语料显式包含 CRLF 用例 |
| overlap 边界与拼接差异 | 逐块哈希比对，差异定位到用例 |
| IPC 编码/大报文/超时 | 协议测试 + 故障注入 + 自动降级 |
| 性能不升反降（进程间传输开销） | 大文本分批；基准对比；必要时改 PyO3 进程内调用 |

## 10. 里程碑（以退出条件为准）

| 里程碑 | 退出条件 |
|---|---|
| M1.1 | 脚手架 + CI 绿 + 语料与期望导出完成 |
| M1.2 | chunking 与 Python 逐块等价（单测 + 语料） |
| M1.3 | IPC/sidecar 可用，握手与降级验证通过 |
| M1.4 | 影子模式零差异 |
| M1.5 | 验收通过，可进入 Phase 2（检索内核） |

## 11. 需确认信息

1. 黄金语料来源：真实项目章节（脱敏）还是纯合成用例？
2. IPC 传输：named pipe 还是 stdio？
3. sidecar 由谁拉起：Python 后端进程，还是桌面端（Electron）？
4. CI 平台：GitHub Actions Windows runner 是否可用？
5. Phase 1 是否需要同时产出 PyO3 版本作为备选？
