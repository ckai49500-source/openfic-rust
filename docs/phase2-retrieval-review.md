# Phase 2 检索内核复核记录（retrieval）

> 范围：路线图 §3.4 Phase 2 — sidecar 接管 LanceDB 目录读写、向量+FTS 混合检索；嵌入/重排仍由 Python 提供（已决策），Rust 通过协议接收向量；验收按 §4「查询级一致 + 召回容忍」：Recall@10 ≥ 0.9、分数相对误差 ≤ 1%、边界一致、索引参数显式入契约。
> 环境：Windows 10 x64、cargo/rustc 1.100.1、Python 参照环境 `.venv-p2ref`（Python 3.13.14 + lancedb 0.33.0 + pyarrow 24.0.0）；主仓 backend/.venv 的 uv trampoline 已失效，本轮未修改主仓。
> Rust 侧原锁定 lancedb 0.33.0 / Lance 9；2026-12-16 方案 A′ 降为 lancedb 0.30.0 / Lance 7.0.0 以对齐 Python wheel 内嵌 lance 7.0.0（见「BM25 双读修复」），Arrow 58.4.2。
> 基线口径（重要）：小语料部分为独立 venv-p2ref（lancedb 0.33.0）+ 脚本按主仓 ranking.py 重写；真实语料部分已补直调（见文末）。真实数据为桌面端验证项目 3 章（每章 3689 字、同一验证文本重复 3 次，sha16=c62d97a10b6b552f），非多章异质正文；嵌入用确定性 512 维 stub，只验收排序/RRF/过滤一致性，不验收语义召回。

## 复核总览

| 检查项 | 方法 | 结果 | 结论 |
|---|---|---|---|
| Python 结构对齐 | 只读审计主仓 table_schema/builder/ranking/codec/chapter_index | schema 7 列 + 3 个 filterable 字段、FTS=ngram(2,2)/lower_case=true 且 stem/stop_words/ascii 关、IVF_HNSW_SQ(m=24, ef_construction=256)、RRF k=60/alpha=0.7 均一致 | 通过 |
| Python 写 → Rust 读 | .venv-p2ref 按主仓口径写表，Rust probe_read 搜索 | VECTOR/FTS/FILTER 命中，FTS _score=1.961658 与 Python 一致，idx 修复后 doc1:1 为 1 | 通过 |
| Rust 写 → Python 读 | Rust probe_write 写表，Python 读行并断言 | 3 行、chunk_index 断言、向量距离与 FTS 分数一致（Arrow 58.4.2 下复验） | 通过 |
| 影子模式 | tools/retrieval_acceptance.py：真实 release sidecar + Python 直调，4 查询 | shadow_checked=4, shadow_diffs=0, avg_recall_at_k=1.0 | 通过 |
| Top-K 与分数容差 | on 模式 4 查询 compare_hits（容差 1%） | Recall@K=1.0、违规=0 | 通过 |
| 故障注入与降级 | 缺失表/坏 mode/sidecar 缺失 | Rust 只回 retrieval_error/invalid_params，fallbacks=1 静默回 Python，health=ok | 通过 |
| off 与开关切回 | off（sidecar 缺失）4 查询 + on→off 同批对照 Python | off: python_calls=4, rust_ok=0, rust_errors=0, fallbacks=0；on/off 与 Python 逐条 id 一致 | 通过 |
| 性能 | 同语料同参数、热身后各 15 次 | Python P50 7.37/P95 9.12 ms，Rust P50 6.26/P95 7.18 ms，不劣于基线 | 通过 |
| 依赖审计 | OSV 全 lockfile（528 包）+ CI cargo audit --ignore | arrow-data RUSTSEC-2026-0442 已随 58.4.2 修复；5 条 unmaintained 无修复版，CI 逐条忽略 | 通过（变更见下） |
| clippy（CI） | 本地 cargo-clippy 子进程不继承 --config 且离线缺 ahash，未跑通；改由 CI windows job 验证 | 提交 89bfdf2 双 CI 全绿（windows fmt/clippy/test/audit=success、linux success） | 通过（CI 结论） |

## 发现的问题与处理

| # | 问题 | 处理结果 |
|---|---|---|
| 1 | rows_to_batch 把整表扁平向量重复给每行；缺失过滤字段写空串 | 改为每行独立向量、缺失写 NULL，与 Python 一致，双读复验通过 |
| 2 | chunk_index 只读 Int32，Lance 往返可能为 Int64，出现 idx=0 误报 | 同时读 Int32/Int64，探针输出 idx=1 |
| 3 | rrf_merge 用 HashMap into_values，同分顺序不确定 | 改为保序融合（vector 序 + bm25-only 序），单测通过 |
| 4 | sidecar 请求循环发检索后阻塞读帧导致死锁 | reader 线程进通道 + 主线程在帧/结果间复用；新增 2 项故障测试通过 |
| 5 | FTS language() 返回 Result、create_table 需 dyn reader、FullTextSearchQuery 私有、FixedSizeList 长度 i32、显示文本借用临时值 | 按 0.33 源码逐项修正，增量编译通过 |
| 6 | Arrow 58.3.0 命中 RUSTSEC-2026-0442 | 家族升级 58.4.2，双读复验 |
| 7 | cargo audit --config 不存在（0.23 只认 --ignore 与 ./.cargo/audit.toml） | CI 改逐条 --ignore，根目录 audit.toml 已删除 |
| 8 | 验收脚本以未抛错误判缺失表故障 | 改判 fallbacks>=1，复跑 SUMMARY: OK |
| 9 | protocol.rs 新增 retrieval_error_keeps_connection_alive 缺 #[test]，CI clippy 报 dead-code（6971429 windows 失败） | 补 #[test] 后提交 89bfdf2，本地 12 项协议测试通过，双 CI 复验全绿 |

## 门禁变更（需知悉）

- 审计忽略：CI 逐条忽略 5 条 unmaintained — RUSTSEC-2026-0555(chrono-tz)、RUSTSEC-2026-0543(chrono)、RUSTSEC-2026-0542(humantime)、RUSTSEC-2024-0436(paste)、RUSTSEC-2024-0449(unsafe-libyaml)。无修复版本；真实漏洞仍失败。
- protoc：双 job 新增 taiki-e/install-action@protoc（lance-encoding/lance-file 构建必需）。
- 本地 clippy 未跑通（环境限制），以 CI windows clippy 结果为准；提交 89bfdf2 已确认 success。

## 验收结论

- §3.4 交付物达成：sidecar 经 retrieval.ensure/search 接管目录读写（向量由 Python 提供、重排仍在 Python 融合后处理），表结构与索引参数与主仓一致，vector/bm25/hybrid 与 RRF 保序融合口径一致。
- §5.2 六项（小语料直调见文末真实语料补跑）：Recall@K=1.0 且容差违规 0、影子差异 0、性能不劣（复跑 P95 Rust 7.01 < Python 8.70 ms；首跑 7.18 < 9.12 ms）、off 零 Rust 调用（python_calls=4 且 rust_ok/errors/fallbacks=0）、异常自动降级不泄漏、回滚（on→off 切回一致 + 缺失降级 + 进程存活）。真实异质多章库的 Recall/性能仍需在正式稿件上另行验证。

## 真实语料直调复核（2026-12-15 补跑）

| 项 | 内容 |
|---|---|
| 数据来源 | 桌面端验证项目：3 章 × 3689 字（同一验证文本重复，sha16 均为 c62d97a10b6b552f），共索引 18 个分块（每章 6 块，实测 count_rows=18）；只读复制（sqlite backup）到 `.tmp/realshadow`，原库只读未改 |
| 直调方式 | importlib 按路径直 load 主仓 engine/query/ranking/codec/naming/validation/types/chunking/table_schema（仅 ValidationError、RerankClient 注解桩），不经 app 包 __init__；类为真实主仓 LanceDBRetrievalEngine（engine.py） |
| 嵌入 | 确定性 512 维 stub（BAAI/bge-small-zh-v1.5 模型卡同维度），Python 索引/查询与 Rust sidecar 三方同向量；只验排序/RRF/过滤一致性，不验语义召回 |
| hybrid | Recall@K=1.0，分数违规 0（Python 5 / Rust 5） |
| vector | Recall@K=1.0，违规 0（5 / 5） |
| bm25 | Recall@K=1.0（空结果双边一致，0 / 0；查询词在该验证文本中无 ngram 命中） |
| 结论 | 真实标题/前缀/过滤字段路径下，Python engine 与 Rust sidecar 结果一致；重复文本使该结论不能外推为异质多章召回质量 |

## 异质语料补跑（2026-12-16）

| 项 | 内容 |
|---|---|
| 语料 | 合成异质 6 章（彼此不同主题/长度/标题/顺序，content sha16 互不相同；`江湖`/`武林` 仅出现在部分章节）；只输出哈希/计数，不输出正文 |
| 嵌入 | 仍为确定性 512 维 stub（本机无 bge 等真实嵌入模型）；**只验证异质多文档下的排序/RRF/bm25 双读一致性，不证明语义召回质量** |
| 结果 | hybrid Recall@5=1.0/违规 0（Python 5 / Rust 5）；vector Recall@5=1.0/违规 0（5/5）；bm25 Recall@5=1.0/违规 0，且命中 2 条非空（Python 2 / Rust 2，不再空结果） |
| 脚本与产物 | `.tmp/hetero_recall_check.py`、`.tmp/heterorecall/heterorecall-summary.json`（仅计数/哈希/指标） |
| 边界 | 真实异质稿件 + 真实嵌入模型的语义召回 Recall 仍未验证，需在具备模型与真实稿件后补跑；不得用本结果代替语义召回结论 |

## 真实嵌入补跑（2026-12-16，bge-small-zh-v1.5 ONNX）

| 项 | 内容 |
|---|---|
| 嵌入 | **BAAI/bge-small-zh-v1.5 真实推理**（Xenova ONNX fp32，CLS pooling + L2 归一化，512 维；tokenizers 0.22.1 + onnxruntime 1.32，装于 `.tmp/bge-deps313`，模型于 `.tmp/bge-model/`，不入库）；不再用 stub |
| 语料 | 合成异质 18 章 / 6 主题（每主题 3 章，content sha16 互不相同，索引 18 个分块）；仍非真实稿件，边界同上一节 |
| 查询 | 6 条语义化查询（每条对应一个主题，措辞不依赖关键词精确匹配） |
| vector | Recall@5=1.0，分数违规 **0**（6/6 查询）；语义 Top1 命中主题 **6/6**；Python/Rust top5 顺序完全一致 |
| hybrid | Recall@5=1.0（6/6），Python/Rust top5 顺序完全一致；语义 Top1 命中主题 **6/6**；但分数违规共 14 处，全部为 `bm25_score` 子字段（q1–q6 分别 5/3/2/1/3/0 处），顶层 RRF 分在容差内 |
| bm25-only | Recall@5=1.0（6/6，命中数 5/3/3/3/4/2，Python/Rust 相同集合）；但原始 `_score` 双读不一致（如 q1 首位 18.737 vs 16.412），q1、q3 的 lower-rank 顺序有互换（如 q1 Python 第3/4为 t1b/t5a，Rust 为 t5a/t1b） |
| 脚本与产物 | `.tmp/bge_recall_check.py`、`.tmp/bge_embed.py`、`.tmp/bge_recall/bge-recall-summary.json`（仅计数/哈希/指标） |
| 结论 | 真实嵌入下**语义召回 Recall@5 通过**（vector/hybrid 语义 Top1 均 6/6，双读 Recall@5=1.0）；当时暴露残留差异：BM25 原始分在 Python lancedb 与 Rust lancedb 双读间不一致，导致 hybrid 的 `bm25_score` 子字段超容差、bm25-only 偶发低名次互换（召回集合不变）。**该残留已于 2026-12-16 单独立项修复，见下节「BM25 双读修复」** |

## BM25 双读修复（2026-12-16，方案 A′：引擎版本对齐）

| 项 | 内容 |
|---|---|
| 根因定位（只读调查） | 非查询参数/索引/分词问题：两侧 `MatchQuery` 默认参数逐项一致、Python `fts_columns` 有无结果相同、单词查询（江湖/武林/琴声/驿站）分数逐位相同；差异仅在多词查询（如 `江湖夜雨`：Python 5.029 vs Rust 5.757，Rust 恰等于单词分之和 2.138+3.619）。二进制扫描 Python `_lancedb.pyd` 发现内嵌 **lance-7.0.0/lance-index-7.0.0**；Rust `Cargo.lock` 中 `lancedb 0.33.0` 硬依赖 **lance 9.0.0/lance-index 9.0.0**（crates.io 确认）。即双端引擎代际不同，多词 BM25 评分/聚合实现随版本变化 |
| 修复 | Rust `lancedb` 0.33.0→**0.30.0**、`lance-index` 9.0.0→**7.0.0**（crates.io：lancedb 0.30.0 钉 lance/lance-index =7.0.0，与 Python 内嵌一致）；仅一处 API 适配（`RecordBatchIterator` 改用直接依赖 `arrow_array::`）。索引格式与双读互操作保持 |
| 修复后实测 | 同一 18 章真实 bge 语料：vector/hybrid Recall@5=1.0、**分数违规 0**（原 hybrid 14 处 bm25_score 违规清零），top5 顺序 6/6 一致，语义 Top1 6/6；bm25-only 6 查询分数**逐位一致**、名次一致、违规 0（原 q1/q3 低名次互换消除） |
| 回归与审计 | `openfic-retrieval`/`openfic-ipc`/`openfic-sidecar` 测试全过（sidecar 协议 16 项）；`cargo fmt --check` 通过；OSV 全量 617 包 0 条未忽略漏洞（仅既有 5 条 unmaintained 忽略项） |
| 发布产物体积复测（2026-12-16） | release 重建：`openfic-sidecar.exe` **204.78 MiB**（降级前 226.2 MiB，减少 21.42 MiB，约 **-9.5%**）、`openfic-wasm-worker.exe` 9.47 MiB（基本持平）；无体积回归、≤300 MiB 预算仍满足；release `openfic-sidecar.exe` 冒烟通过（health 39.4ms、chunk_split 正常） |
| 边界/失效条件 | 失效条件：主仓升级 Python `lancedb` 或任一侧 `lance` 版本变动，必须重跑本双读契约 |

