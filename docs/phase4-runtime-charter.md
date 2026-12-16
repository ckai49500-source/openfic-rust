# Phase 4 后台运行时立项（runtime）

> 范围：路线图 §3.6 Phase 4 — Rust 监督器 + worker（队列、重试、退避、崩溃隔离、资源配额），替换 ZMQ 编排层；任务定义与业务逻辑仍在 Python。验收：任务不丢不重（幂等键）；崩溃自愈；内存峰值下降。
> 基线审计（2026-12-16，只读）：主仓 `backend/app/background/`（transport/runtime/jobs/events）+ `app/settings.py` + `app/main.py` 生命周期。主仓未修改。

## 现状审计结论

| 环节 | 现实现 | 关键语义 |
|---|---|---|
| 持久化真源 | SQLModel 关系库 `background_jobs` / `background_job_items` / `background_job_events`（`settings.database_backend` 默认 sqlite，支持 postgresql；`app/storage/database.py` 双引擎分支） | 任务先落库（pending），再经 post-commit 通知 worker；通知丢失可由 scan 兜底（`list_pending_jobs` + `next_run_at`） |
| 通知通道 | `ZmqBackgroundTransport`：PUSH/PULL（job）+ PUB/SUB（event）；`settings.py` 默认 `inproc://background-jobs` / `inproc://background-events` | 只传 `{job_id}` / 事件 JSON，不承载任务体；`commit_and_notify` 保证先提交后通知，`rollback_and_discard` 丢弃未提交事件；同进程同 Context，故无跨进程投递 |
| 监督器 | `BackgroundSupervisor`（进程内 asyncio）：启停 transport/workers/watchdog/event bridge，启动时先 `_recover_stale_jobs` | 仅同进程托管，无独立进程监督、无重启计数/退避上限；worker 异常只打日志继续循环 |
| Worker | `BackgroundWorker.run`：receive(500ms) → `_run_job`；无通知时 `_run_pending_once(limit=5)` 扫表 | `claim_job` 原子 UPDATE（pending→running、attempt+1、lease）防重复执行；heartbeat 为同进程 `asyncio.Task` 续租（非线程）；timeout 用 `asyncio.wait_for` |
| 重试/恢复 | `attempt_count/max_attempts/next_run_at` + watchdog 按 `lease_expires_at`（默认 stale 600s）回收；事件序号 `event_sequence` 保序 | `schedule_retry` 与 `recover_stale_job` 均立即置 `next_run_at=now` 回 pending（无退避延迟），用尽 `max_attempts` 后走 timeout 终态；`mark_failed` 直接终态不自动重试 |
| 配额 | 仅 `background_worker_concurrency`（默认 1）、scan 5s、stale 600s + 每 job `timeout_seconds`；queue 字段（llm/default）仅分类，无独立并发/内存配额 | 无 CPU/内存上限强制拦截；长任务靠 lease+timeout 间接约束 |
| 事件桥 | PUB → supervisor `_run_event_bridge` → SocketIO emit（按 project room） | 事件先写 DB 再发布（`BackgroundEventPublisher` queue-until-commit），顺序与可靠性优于通知通道 |
| 任务类型 | session_title / chapter_summary / long_term_summary / summary_batch / retrieval_chapter_index_batch / chapter_export / chapter_completion | 业务 handler 仍在 Python（registry/dispatcher）；Rust 首期不应接管 handler 实现 |

## 首期范围（P4-1～P4-3）

| 子项 | 交付物 | 验收要点 | 不做 |
|---|---|---|---|
| P4-1 监督器外壳 | Rust `runtime.supervise/status/event`（进程内启停标记，与 health 仍 ok 并存）；Python `SidecarSupervisor` 真实子进程启停（option A：stop 杀进程、restart 拉新 pid、status 反映存活）；事件透传不解析 payload | 握手、启停、崩溃后可被桥接识别并重连；off 时零行为变化 | 不接管 DB claim/lease（Python 仍是真源）；sidecar 进程本身不自杀，启停在桥接层进程级完成 |
| P4-2 通知通道替换 | 桥接层 `RuntimeStdioTransport` 与主仓 `BackgroundTransport` 同签名（适配器在 `bridge/`，主仓只读不改），与现有 ZMQ 并存，开关 `OPENFIC_RUST_RUNTIME`（off/shadow/on）；DB 仍是真源、scan 兜底不变 | shadow 下 Rust 与 Python-transport 条数/时序一致（桥接单测 12 项 + 真实进程监督 1 项）；与真实 `ZmqBackgroundTransport` 类对照已实测（pyzmq 27.3.0 + loguru，按路径注册 `app.background.transport.*` 后实例化主仓类，3 通知 + 2 事件逐条一致）；on 模式丢通知不丢任务（scan 补齐） | 不删 ZMQ（回滚开关保留 ≥1 发布周期） |
| P4-3 看门狗与配额雏形 | Rust `runtime.watchdog_scan` 只读观测：`concurrency`（0 按 1 计）判限流、透传 `timeout_seconds` 回显、按 lease 视图检出过期 running；不写 DB、不执行 timeout | 过期任务可被检出；限流与 timeout 透传可验；异常只回错误帧不杀 sidecar | 不实现退避重试与 timeout 执行（仍由 Python service 执行） |

## 退出条件（M4）

- 任务不丢不重：重复通知/丢通知注入下，DB 中每个 job 恰好成功 claim 一次（`attempt_count` 与状态机可核对）；shadow 差异为 0。
- 崩溃自愈：sidecar/worker 被杀后可被监督器重启并继续消费 pending（scan 兜底验证）。
- 内存峰值：同任务集下 Rust 外壳内存峰值下降（路线图 §3.6 原文口径；首期仅做基线测量，**内存峰值下降未证，首期完成不等同 M4 达成**）。同口径基线（2026-12-16，1000 notify + 200 watchdog）：Rust 独立进程 PeakWorkingSet 10.34 MiB（base 10.0，notifications=1000）；Python 同进程纯队列增量约 0.21 MiB（两者口径不同，不可直接相减宣称下降）。
- 双 CI：首期实现与本地验收完成后，以本分支该提交的双 CI 全绿（windows fmt/clippy/test/audit + linux build/test）为封口条件；M4 仍需内存峰值下降实证，方可标记。

## 风险与待确认

| # | 事项 | 阻塞级别 |
|---|---|---|
| 1 | Windows 命名管道/stdio 子进程监督细节（句柄回收、僵尸进程清理）需实测 | 首期实测，失败则降级为纯 stdio 桥接 |
| 2 | 现状无退避（立即重排）；退避表归属建议仍在 Python，Rust 只透传 `next_run_at`，首期不新增退避 | 立项已定，P4-3 复核 |
| 3 | 内存峰值基线口径（是否含 worker 子进程） | **拟定口径（巡检建议，待项目方确认）**：Rust 独立进程 PeakWorkingSet（含 sidecar 进程本体，不含 Python worker 子进程）vs Python 同进程纯队列增量——口径不同不可相减。M4 达成路径拟二选一（待确认）：①同口径实证（同任务集、同计量范围含 worker，Rust 峰值下降方可标 M4）；②经决议正式下调 §3.6「内存峰值下降」为观测项并改写验收口径。确认前 M4 保持未达成 |
| 4 | 主仓未提交变更较多，编排接口以审计时点快照为准，后续需 re-audit | 非阻塞 |
