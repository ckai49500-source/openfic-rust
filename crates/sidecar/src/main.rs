//! OpenFic Rust sidecar：stdio 本地 IPC 服务（协议 v1）。
//!
//! 传输：stdin/stdout，4 字节大端长度前缀 + UTF-8 JSON；stdout 只写协议帧，日志走 stderr。
//! 交互：hello 握手 -> ready；随后可按帧发送 chunk.split / health / version / retrieval.search / retrieval.ensure / runtime.notify / runtime.event / runtime.supervise / runtime.watchdog_scan / runtime.status 请求。
//! 约束：单帧上限由 openfic-ipc 的 MAX_FRAME_BYTES 控制；握手未完成或版本不匹配返回错误帧。
//! retrieval.* 在独立线程的 tokio 运行时中执行，避免阻塞分块服务；任一检索失败只回错误帧，不终止进程。

use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use openfic_chunking::{split_text, ChunkerConfig};
use openfic_ipc::{
    read_frame, write_frame, AsrStatusRequest, AsrStatusResponse, AsrTranscribeRequest,
    AsrTranscribeResponse, ChunkSplitRequest, ChunkSplitResponse, ErrorResponse, Hello, Ready,
    Request, RetrievalEnsureRequest, RetrievalHit, RetrievalSearchRequest, RetrievalSearchResponse,
    RuntimeEventRequest, RuntimeEventResponse, RuntimeNotifyRequest, RuntimeNotifyResponse,
    RuntimeStatusRequest, RuntimeStatusResponse, RuntimeSuperviseRequest, RuntimeSuperviseResponse,
    RuntimeWatchdogRequest, RuntimeWatchdogResponse, PROTOCOL_VERSION,
};
use openfic_retrieval::{SearchMode, SearchRequest};
use serde_json::{json, Value};

fn write_error<W: Write>(writer: &mut W, code: &str, message: &str) {
    let _ = write_frame(
        writer,
        &ErrorResponse {
            code: code.to_string(),
            message: message.to_string(),
        },
    );
}

fn dispatch_chunk(request: &Request) -> Result<Value, (&'static str, String)> {
    let params: ChunkSplitRequest = serde_json::from_value(request.params.clone())
        .map_err(|err| ("invalid_params", err.to_string()))?;
    let started = std::time::Instant::now();
    let outcome = split_text(
        &params.text,
        ChunkerConfig {
            chunk_size: params.chunk_size,
            chunk_overlap: params.chunk_overlap,
        },
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    serde_json::to_value(ChunkSplitResponse {
        chunks: outcome.chunks,
        separator: outcome.separator,
        elapsed_ms,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn parse_search_mode(mode: &str) -> Result<SearchMode, (&'static str, String)> {
    match mode {
        "vector" => Ok(SearchMode::Vector),
        "bm25" => Ok(SearchMode::Bm25),
        "hybrid" => Ok(SearchMode::Hybrid),
        other => Err((
            "invalid_params",
            format!("unsupported retrieval mode: {other}"),
        )),
    }
}

fn dispatch_retrieval(
    runtime: &tokio::runtime::Runtime,
    request: &Request,
    tx: &mpsc::Sender<Result<Value, (String, String)>>,
) {
    let sender = tx.clone();
    let method = request.method.clone();
    let params = request.params.clone();
    runtime.spawn(async move {
        let result = async {
            match method.as_str() {
                "retrieval.search" => {
                    let params: RetrievalSearchRequest = serde_json::from_value(params)
                        .map_err(|err| ("invalid_params".to_string(), err.to_string()))?;
                    let started = std::time::Instant::now();
                    let search_request = SearchRequest {
                        query_text: params.query_text,
                        query_vector: params.query_vector,
                        mode: parse_search_mode(&params.mode)
                            .map_err(|(code, message)| (code.to_string(), message))?,
                        vector_top_k: params.vector_top_k,
                        bm25_top_k: params.bm25_top_k,
                        limit: params.limit,
                        rrf_k: params.rrf_k,
                        rrf_alpha: params.rrf_alpha,
                        distance_metric: params.distance_metric,
                        where_clause: params.where_clause,
                        ef_search: params.ef_search,
                    };
                    let hits = openfic_retrieval::search(
                        &params.db_uri,
                        &params.table_name,
                        &search_request,
                    )
                    .await
                    .map_err(|err| ("retrieval_error".to_string(), err.to_string()))?;
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let value = serde_json::to_value(RetrievalSearchResponse {
                        hits: hits
                            .into_iter()
                            .map(|hit| RetrievalHit {
                                document_id: hit.document_id,
                                chunk_id: hit.chunk_id,
                                chunk_index: hit.chunk_index,
                                text: hit.text,
                                metadata: hit.metadata,
                                score: hit.score,
                                vector_score: hit.vector_score,
                                bm25_score: hit.bm25_score,
                                rrf_score: hit.rrf_score,
                                matched_by: hit.matched_by,
                            })
                            .collect(),
                        elapsed_ms,
                    })
                    .map_err(|err| ("internal_error".to_string(), err.to_string()))?;
                    Ok(value)
                }
                "retrieval.ensure" => {
                    let params: RetrievalEnsureRequest = serde_json::from_value(params)
                        .map_err(|err| ("invalid_params".to_string(), err.to_string()))?;
                    openfic_retrieval::ensure_table_and_indexes(
                        &params.db_uri,
                        &params.table_name,
                        params.dimensions,
                        &params.filterable_fields,
                        &params.distance_metric,
                        params.force_rebuild,
                    )
                    .await
                    .map_err(|err| ("retrieval_error".to_string(), err.to_string()))?;
                    Ok(json!({ "status": "ready" }))
                }
                other => Err((
                    "unknown_method".to_string(),
                    format!("unknown method: {other}"),
                )),
            }
        }
        .await;
        let _ = sender.send(result);
    });
}

fn dispatch_asr_transcribe(params: Value) -> Result<Value, (&'static str, String)> {
    let params: AsrTranscribeRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let pcm_bytes = STANDARD
        .decode(params.pcm_base64.as_bytes())
        .map_err(|err| ("invalid_params", format!("invalid pcm_base64: {err}")))?;
    if pcm_bytes.len() % 2 != 0 {
        return Err((
            "invalid_params",
            "pcm_base64 decodes to odd byte length".to_string(),
        ));
    }
    // 与主仓 audio.py 一致：16 kHz 单声道 s16le，上限 300 秒（4800000 采样）。
    let samples: Vec<i16> = pcm_bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    if samples.is_empty() || samples.len() > 16000 * 300 {
        return Err((
            "invalid_params",
            format!(
                "recording must be between 0 and 300 seconds, got {} samples",
                samples.len()
            ),
        ));
    }
    let config = openfic_asr::AsrConfig {
        model_path: params.model_path,
        tokens_path: params.tokens_path,
        vad_path: params.vad_path,
        language: params.language,
    };
    let started = std::time::Instant::now();
    let outcome = openfic_asr::transcribe_pcm(&config, &samples)
        .map_err(|err| (asr_error_code(&err), err.to_string()))?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let audio_seconds = samples.len() as f64 / 16000.0;
    serde_json::to_value(AsrTranscribeResponse {
        text: outcome.text,
        elapsed_ms,
        audio_seconds,
        segments: outcome.segments,
        segment_sha256: outcome.segment_sha256,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn asr_error_code(err: &openfic_asr::AsrError) -> &'static str {
    match err {
        openfic_asr::AsrError::UnsupportedLanguage(_) => "invalid_params",
        openfic_asr::AsrError::ModelsNotReady { .. } => "asr_not_ready",
        _ => "asr_error",
    }
}

fn dispatch_asr_status(params: Value) -> Result<Value, (&'static str, String)> {
    let params: AsrStatusRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let config = openfic_asr::AsrConfig {
        model_path: params.model_path,
        tokens_path: params.tokens_path,
        vad_path: params.vad_path,
        language: params.language,
    };
    let status = openfic_asr::model_status(&config);
    serde_json::to_value(AsrStatusResponse {
        ready: status.ready,
        model_exists: status.model_exists,
        tokens_exists: status.tokens_exists,
        vad_exists: status.vad_exists,
        version: status.version,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_asr_thread(request: &Request, tx: &mpsc::Sender<Result<Value, (String, String)>>) {
    let sender = tx.clone();
    let params = request.params.clone();
    std::thread::spawn(move || {
        // sherpa decode 为阻塞原生调用：独立线程执行，不占用 tokio worker；串行客户端下 pending 计数安全。
        let result =
            dispatch_asr_transcribe(params).map_err(|(code, message)| (code.to_string(), message));
        let _ = sender.send(result);
    });
}

static RUNTIME_NOTIFICATIONS: AtomicUsize = AtomicUsize::new(0);
static RUNTIME_EVENTS: AtomicUsize = AtomicUsize::new(0);
static RUNTIME_STARTED: OnceLock<std::time::Instant> = OnceLock::new();

fn dispatch_runtime_notify(params: Value) -> Result<Value, (&'static str, String)> {
    // P4-1 首期只做透传计数：转发 job_id 通知，不解析任务体、不写 DB（Python 仍是真源）。
    let params: RuntimeNotifyRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    if params.job_id.trim().is_empty() {
        return Err(("invalid_params", "job_id must not be empty".to_string()));
    }
    let started = std::time::Instant::now();
    let notifications = RUNTIME_NOTIFICATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    serde_json::to_value(RuntimeNotifyResponse {
        job_id: params.job_id,
        notifications,
        elapsed_ms,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

static RUNTIME_RESTARTS: AtomicUsize = AtomicUsize::new(0);
static RUNTIME_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn dispatch_runtime_event(params: Value) -> Result<Value, (&'static str, String)> {
    // P4-1 事件透传：只计数并原样接受事件信封，不解析 payload、不写 DB。
    let params: RuntimeEventRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    if params.event_type.trim().is_empty() || params.job_id.trim().is_empty() {
        return Err((
            "invalid_params",
            "type and job_id must not be empty".to_string(),
        ));
    }
    let started = std::time::Instant::now();
    let events = RUNTIME_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    serde_json::to_value(RuntimeEventResponse { events, elapsed_ms })
        .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_runtime_supervise(params: Value) -> Result<Value, (&'static str, String)> {
    // P4-1 监督外壳（进程内标记）：stop 只停外壳业务（status.ready=false），进程本身继续响应至 stdin EOF；
    // 真实子进程启停由 Python 桥接 SidecarSupervisor 经 SidecarClient.reset/_spawn 完成，本方法不自杀。
    let params: RuntimeSuperviseRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let started = std::time::Instant::now();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (alive, restarts) = match params.action.as_str() {
        "status" => (
            !RUNTIME_STOPPED.load(Ordering::Relaxed),
            RUNTIME_RESTARTS.load(Ordering::Relaxed),
        ),
        "stop" => {
            RUNTIME_STOPPED.store(true, Ordering::Relaxed);
            (false, RUNTIME_RESTARTS.load(Ordering::Relaxed))
        }
        "restart" => {
            RUNTIME_STOPPED.store(true, Ordering::Relaxed);
            let restarts = RUNTIME_RESTARTS.fetch_add(1, Ordering::Relaxed) + 1;
            RUNTIME_STOPPED.store(false, Ordering::Relaxed);
            (true, restarts)
        }
        other => {
            return Err((
                "invalid_params",
                format!("unsupported runtime action: {other}"),
            ))
        }
    };
    serde_json::to_value(RuntimeSuperviseResponse {
        action: params.action,
        alive,
        restarts,
        elapsed_ms,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_runtime_watchdog(params: Value) -> Result<Value, (&'static str, String)> {
    // P4-3 只读观测：按透传的 lease 视图检出过期 running，不写 DB、不改状态机。
    let params: RuntimeWatchdogRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let started = std::time::Instant::now();
    let now_ms = if params.now_unix_ms > 0 {
        params.now_unix_ms
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    };
    let mut expired_job_ids = Vec::new();
    let mut running = 0usize;
    for job in &params.jobs {
        if job.status == "running" {
            running += 1;
            if job.lease_expires_at_unix_ms > 0 && job.lease_expires_at_unix_ms < now_ms {
                expired_job_ids.push(job.job_id.clone());
            }
        }
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let concurrency = if params.concurrency == 0 {
        1
    } else {
        params.concurrency
    };
    serde_json::to_value(RuntimeWatchdogResponse {
        concurrency,
        timeout_seconds: params.timeout_seconds,
        concurrency_limited: running > concurrency,
        expired_job_ids,
        running,
        elapsed_ms,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_runtime_status(params: Value) -> Result<Value, (&'static str, String)> {
    let _params: RuntimeStatusRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let started = std::time::Instant::now();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let alive = !RUNTIME_STOPPED.load(Ordering::Relaxed);
    serde_json::to_value(RuntimeStatusResponse {
        ready: alive,
        alive,
        restarts: RUNTIME_RESTARTS.load(Ordering::Relaxed),
        notifications: RUNTIME_NOTIFICATIONS.load(Ordering::Relaxed),
        events: RUNTIME_EVENTS.load(Ordering::Relaxed),
        elapsed_ms,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch(request: &Request) -> Result<Value, (&'static str, String)> {
    match request.method.as_str() {
        "chunk.split" => dispatch_chunk(request),
        "runtime.notify" => dispatch_runtime_notify(request.params.clone()),
        "runtime.event" => dispatch_runtime_event(request.params.clone()),
        "runtime.supervise" => dispatch_runtime_supervise(request.params.clone()),
        "runtime.watchdog_scan" => dispatch_runtime_watchdog(request.params.clone()),
        "runtime.status" => dispatch_runtime_status(request.params.clone()),
        "asr.status" => dispatch_asr_status(request.params.clone()),
        "health" => Ok(json!({ "status": "ok" })),
        "version" => Ok(json!({
            "server_version": env!("CARGO_PKG_VERSION"),
            "protocol_version": PROTOCOL_VERSION,
        })),
        other => Err(("unknown_method", format!("unknown method: {other}"))),
    }
}

fn main() {
    let _ = RUNTIME_STARTED.set(std::time::Instant::now());
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for retrieval");
    let (result_tx, result_rx) = mpsc::channel::<Result<Value, (String, String)>>();

    // ---- 握手：首帧必须是 hello（主线程先读第一帧，随后把 stdin 交给 reader 线程） ----
    let mut stdin_handle = io::stdin();
    let first: Value = match read_frame(&mut stdin_handle) {
        Ok(value) => value,
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return,
        Err(err) => {
            write_error(&mut writer, "invalid_frame", &err.to_string());
            std::process::exit(1);
        }
    };
    if first.get("method").is_some() {
        write_error(
            &mut writer,
            "handshake_required",
            "first frame must be hello",
        );
        std::process::exit(1);
    }
    let hello: Hello = match serde_json::from_value(first) {
        Ok(hello) => hello,
        Err(err) => {
            write_error(&mut writer, "invalid_hello", &err.to_string());
            std::process::exit(1);
        }
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        write_error(
            &mut writer,
            "version_mismatch",
            &format!(
                "client protocol v{} is not supported (server protocol v{PROTOCOL_VERSION})",
                hello.protocol_version
            ),
        );
        return;
    }
    let ready = Ready {
        protocol_version: PROTOCOL_VERSION,
        server_version: env!("CARGO_PKG_VERSION").to_string(),
        methods: vec![
            "chunk.split".to_string(),
            "runtime.notify".to_string(),
            "runtime.event".to_string(),
            "runtime.supervise".to_string(),
            "runtime.watchdog_scan".to_string(),
            "runtime.status".to_string(),
            "retrieval.search".to_string(),
            "retrieval.ensure".to_string(),
            "asr.transcribe".to_string(),
            "asr.status".to_string(),
            "health".to_string(),
            "version".to_string(),
        ],
    };
    if let Err(err) = write_frame(&mut writer, &ready) {
        eprintln!("写入 ready 帧失败: {err}");
        std::process::exit(1);
    }

    // ---- 请求循环：reader 线程只读帧进通道，主线程在「下一帧 / 检索结果」间多路复用 ----
    // 串行客户端每次只等一个回包；retrieval.* 在 tokio 线程异步执行，完成后经 result_rx 回主线程写帧。
    let (frame_tx, frame_rx) = mpsc::channel::<Result<Request, (String, bool)>>();
    let reader_thread = std::thread::spawn({
        let frame_tx = frame_tx.clone();
        move || loop {
            match read_frame::<_, Request>(&mut stdin_handle) {
                Ok(request) => {
                    if frame_tx.send(Ok(request)).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    let _ = frame_tx.send(Err((err.to_string(), true)));
                    break;
                }
                Err(err) => {
                    let _ = frame_tx.send(Err((err.to_string(), false)));
                    break;
                }
            }
        }
    });
    drop(frame_tx);

    let mut pending: usize = 0;
    let mut stdin_eof = false;
    loop {
        if stdin_eof && pending == 0 {
            break;
        }
        // 无在途检索时只需等下一帧；有在途检索时 try_recv 轮询已完成结果，避免阻塞在 read 上丢响应。
        // 客户端为串行请求：发检索帧后只等回包，不会再发新帧，因此等待结果通道是正确同步点。
        if pending == 0 {
            match frame_rx.recv() {
                Ok(Ok(request)) => {
                    if request.method == "retrieval.search" || request.method == "retrieval.ensure"
                    {
                        pending += 1;
                        dispatch_retrieval(&runtime, &request, &result_tx);
                    } else if request.method == "asr.transcribe" {
                        pending += 1;
                        dispatch_asr_thread(&request, &result_tx);
                    } else {
                        match dispatch(&request) {
                            Ok(response) => {
                                if write_frame(&mut writer, &response).is_err() {
                                    break;
                                }
                            }
                            Err((code, message)) => write_error(&mut writer, code, &message),
                        }
                    }
                }
                Ok(Err((message, is_eof))) => {
                    if !is_eof {
                        write_error(&mut writer, "invalid_frame", &message);
                    }
                    stdin_eof = true;
                }
                Err(_) => {
                    stdin_eof = true;
                }
            }
        } else {
            match result_rx.recv() {
                Ok(result) => {
                    pending = pending.saturating_sub(1);
                    match result {
                        Ok(response) => {
                            if write_frame(&mut writer, &response).is_err() {
                                break;
                            }
                        }
                        Err((code, message)) => write_error(&mut writer, &code, &message),
                    }
                }
                Err(_) => {
                    // 结果通道关闭：排空已读帧后退出
                    stdin_eof = true;
                    pending = 0;
                }
            }
        }
    }
    drop(result_tx);
    let _ = reader_thread.join();
}
