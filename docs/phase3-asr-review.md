# Phase 3 ASR 外壳复核记录（asr）

> 范围：路线图 §3.5 Phase 3 — Rust 进程封装 sherpa-onnx（SenseVoice + Silero VAD），协议暴露 `asr.transcribe`/`asr.status`；验收：同音频逐段识别结果等价、RTF 不劣于基线、可独立启停。
> 基线：主仓 `app/asr/worker.py`（Python sherpa-onnx 1.13.8），参数 min_silence=0.4/min_speech=0.1/max_speech=25、512 采样喂入、首段回补 3200 采样、语言白名单 auto/zh/en/ja/ko/yue，Rust 侧逐项复刻（`crates/asr/src/lib.rs`）。
> 版本口径（重要）：Rust 升至 sherpa-onnx 2.0.4（修复 sherpa-onnx-sys 1.13.8 的 zip 2 审计问题，2.0.4 锁 zip ^9），Python 基线仍为 1.13.8。等价结论在该版本组合下实测得出（见下），不是同版本对照。
> 环境：Windows 10 x64、cargo/rustc 1.100.1、Python 基线环境 `.venv-asr`（sherpa-onnx 1.13.8 + numpy 2.5.5）；模型只读桌面端 sensevoice 目录（model.int8.onnx/tokens.txt/silero_vad.onnx）；真实语音为 sherpa 官方 test_wavs 的 zh.wav/en.wav（16 kHz 单声道），只存 `.tmp/asr-real/` 不入库。

## 复核总览

| 检查项 | 方法 | 结果 | 结论 |
|---|---|---|---|
| 协议接线 | sidecar `asr.status`/`asr.transcribe`（独立线程执行阻塞推理），ready 帧声明两方法 | `asr.status` 回 ready=true、version=2.0.4；协议测试 13 项通过（含 ASR 状态/非法 base64/奇数字节/坏语言/模型缺失五场景，进程存活） | 通过 |
| 同音频逐段等价（release 实测） | `.tmp/asr_segment_check.py`：Python 按主仓 worker.py drain 复刻分段（512 喂入、首段回补 3200）记录非空段逐段 sha256，与 Rust sidecar 2.0.4 `segment_sha256` 逐位比对，并断言字段非空且长度==`segments` | zh：Python 原始 1 段/非空 1 段，逐段 sha256=`3dcf3d55…cac58` 双边一致；en：Python 原始 2 段/非空 2 段，逐段 sha256=`1d936ecb…785c`、`0f6eceee…db` 双边逐位一致；拼接全文另行一致（zh sha16=3dcf3d55f672e2d6、en sha16=0c36b071307abc68）；脚本断言 version=2.0.4 与段字段齐备，防旧二进制空对空 | 通过（逐段） |
| RTF 不劣于基线（release，2026-12-15 18:11 新鲜 release 二进制复测） | 同上脚本对 release sidecar 复测（`rs_elapsed_ms` 口径） | zh（5.59s，89472 帧，sha16=b77f1794fe374a0b）：Python 1615.1ms/RTF 0.289 → Rust 1525.0ms/RTF 0.273，equal=true、1 段、文本 sha16=3dcf3d55f672e2d6 双边一致；en（7.15s，114432 帧，sha16=eb1eb008904465b7）：Python 1594.1ms/RTF 0.223 → Rust 1529.1ms/RTF 0.214，equal=true、2 段、文本 sha16=0c36b071307abc68 双边一致；均不劣。补强口径（同进程交替配对、预热 1 次后 20 轮取中位数，Rust 计时为 sidecar 内部 elapsed_ms，含每次新建识别器/VAD 与 1.13.8 基线同口径）：zh Python RTF 中位 0.278 → Rust 0.272（比值 0.98，20 次 Rust 值 0.278/0.289/0.270/0.263/0.265/0.269/0.262/0.277/0.274/0.262/0.279/0.263/0.275/0.285/0.277/0.265/0.261/0.270/0.275/0.275，Python 值 0.295/0.281/0.275/0.286/0.273/0.278/0.289/0.286/0.266/0.279/0.265/0.268/0.266/0.275/0.277/0.282/0.280/0.260/0.275/0.283）；en Python 中位 0.220 → Rust 0.219（比值 0.995，20 次 Rust 值 0.223/0.221/0.220/0.222/0.218/0.229/0.215/0.226/0.219/0.215/0.207/0.210/0.215/0.222/0.209/0.213/0.222/0.222/0.215/0.220，Python 值 0.212/0.218/0.220/0.222/0.213/0.220/0.217/0.228/0.225/0.220/0.226/0.215/0.233/0.223/0.211/0.226/0.211/0.229/0.226/0.216）；两文件差异均在测量噪声内，按「不劣于基线（噪声内）」记。先前 3 轮/5 轮小样本（en 中位 0.227/0.225 vs 0.219/0.220）曾出现方向反转，已被 20 轮结果覆盖，不再引用。debug 数字（zh 0.304/en 0.224）仅作功能验证，不作性能结论 | 通过（release 口径） |
| 非法输入与错误码 | 奇数字节 PCM、语言 fr；299s 帧（9568000 字节 PCM→base64 12757336 < 16MiB 上限） | 奇数字节回 `invalid_params`（odd byte length）；坏语言回 `invalid_params`（unsupported language: fr）；299s 帧通过传输层并回 `asr_not_ready`（仅传输层代理证据，未实证真实长音频转写） | 通过 |
| Python 影子桥接 | `bridge/openfic_rust_bridge/asr_shadow.py`：off/shadow/on，失败降级、输入先行校验（奇数字节/超 300s/坏语言） | unittest 9 项通过（off 直通、shadow 同文/异文/吞异常、on 取 Rust/失败降级、status off 短路） | 通过 |
| 依赖审计 | OSV 复查 zstd 0.14.5 与 zip 9.9.0 均 0 漏洞；Arrow 58.4.2 修复 RUSTSEC-2026-0442 | 仍忽略 5 条 unmaintained（RUSTSEC-2026-0555/0543/0542、RUSTSEC-2024-0436/0449），CI audit 逐条 --ignore | 通过（CI 确认见文末） |
| 独立启停 | sidecar 进程按需拉起/关闭，`asr.status` 独立自检；off 模式零 Rust 调用（桥接单测覆盖） | 启停语义与分块/检索桥接一致 | 通过 |

## 发现的问题与处理

| # | 问题 | 处理结果 |
|---|---|---|
| 1 | 首次等价检查打到 15:01 旧 release exe（不含 ASR 方法），非法输入项全部假阳性 PASS | 脚本改指 debug exe 并断言 `asr.status.version=2.0.4`；旧结论作废，全部在新鲜二进制上复跑（debug 功能 + release RTF） |
| 2 | Rust SileroVadModelConfig 的 Default 全零（threshold=0、window_size=0），与 Python 默认 0.5/512 不一致会直接改变 VAD 切段 | 显式设 threshold=0.5、window_size=512 对齐 Python 默认；以逐段脚本实测两段真实音频的双侧非空段数与逐段哈希一致（zh 1 段 sha256=3dcf3d55…cac58；en 2 段 sha256=1d936ecb…785c/0f6eceee…0db） |
| 3 | `asr.transcribe` 同步分发会阻塞 tokio worker 与 stdio 读取 | 改独立 `std::thread` 执行，串行客户端 pending 计数安全；协议测试在新路由下 13 项通过 |
| 4 | 本地 `SHERPA_ONNX_ARCHIVE_DIR` 指向匹配的 2.0.4 静态归档才能构建；CI 默认由 sherpa-onnx-sys 从 GitHub releases 下载静态库，本机该下载曾报 TLS 10054 | 本地构建路径已验证（release 4m04s 构建成功）；CI 原生库来源待推送后双 CI 确认，如失败再在 workflow 显式固定归档来源 |
| 5 | 本地 clippy 未跑通（cargo-clippy 子进程不继承 --config 且离线缺 ahash） | ASR 新代码 clippy 交 CI windows job（-D warnings）验证；本地 fmt --check 通过 |

## 已知边界（不记为已验证）

- 299s 帧仅证明 base64 载荷未超 16 MiB 帧上限并回 `asr_not_ready`，没有实证 299s 真实长音频转写；长音频上限由桥接层 300s 校验先行兜底。
- 版本错位为既定取舍：Rust 2.0.4 与 Python 1.13.8 在两段测试音频上文本/段数等价、RTF 噪声内不劣（20 轮配对中位 zh 0.272 vs 0.278、en 0.219 vs 0.220），但不等价于全版本全语料等价；后续如需同版本对照，另建 Python 2.0.4 环境复跑本脚本。若后续在真实录音上出现文本/段分歧，应先按版本差异归因（VAD 切段或解码差异），不得记为等价通过。
- 测试音频仅 5.59s/7.15s 两段官方样例（中/英），日/韩/粤语与多段长音频未覆盖。

## 验收结论（已封口）

- §3.5 交付物：`crates/asr` 封装 sherpa-onnx SenseVoice+VAD，sidecar 暴露 `asr.transcribe`/`asr.status`，Python `AsrShadowBridge` 提供 off/shadow/on 与自动降级；音频仅经内存 base64 PCM 传递，不落盘。
- 本地证据：协议测试 13 项、ASR 单测 3 项、Python 影子单测 9 项、真实语音逐段等价（release 实测：双侧非空段数与逐段 sha256 逐位一致，zh 1 段、en 2 段）、release RTF 噪声内不劣于基线（20 轮配对中位 zh 0.272 vs 0.278、en 0.219 vs 0.220）。
- 状态：🔄 验证中。旧提交 `61fdb05` 双 CI 已确认全绿（run 49521778443）：windows fmt/clippy/test/audit=success、linux build/test=success，CI 未设置 `SHERPA_ONNX_ARCHIVE_DIR` 时 sherpa-onnx-sys 2.0.4 在双 job 均成功拉取并构建静态库。但逐段哈希补强后 HEAD 为 `81ba2bd`（新增 sha2/hex 与 Cargo.lock），其双 CI 待确认；全绿后将本节与路线图 M3 更新为最终提交与 run id。
