//! OpenFic Rust sidecar：stdio 本地 IPC 服务（协议 v1）。
//!
//! 传输：stdin/stdout，4 字节大端长度前缀 + UTF-8 JSON；stdout 只写协议帧，日志走 stderr。
//! 交互：hello 握手 -> ready；随后可按帧发送 chunk.split / health / version / retrieval.search / retrieval.ensure / runtime.notify / runtime.event / runtime.supervise / runtime.watchdog_scan / runtime.status / plugin.validate / plugin.invoke / plugin.supervise / plugin.audit 请求。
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
    AsrTranscribeResponse, ChunkSplitRequest, ChunkSplitResponse, ErrorResponse, Hello,
    PluginAuditRequest, PluginAuditResponse, PluginInvokeRequest, PluginInvokeResponse,
    PluginSuperviseRequest, PluginSuperviseResponse, PluginValidateRequest, PluginValidateResponse,
    Ready, Request, RetrievalEnsureRequest, RetrievalHit, RetrievalSearchRequest,
    RetrievalSearchResponse, RuntimeEventRequest, RuntimeEventResponse, RuntimeNotifyRequest,
    RuntimeNotifyResponse, RuntimeStatusRequest, RuntimeStatusResponse, RuntimeSuperviseRequest,
    RuntimeSuperviseResponse, RuntimeWatchdogRequest, RuntimeWatchdogResponse, PROTOCOL_VERSION,
};
use openfic_retrieval::{SearchMode, SearchRequest};
use openfic_sandbox::{EntryKind, ManifestSpec, PluginRuntime, ProcessSandbox, WasmSandbox};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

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

static PLUGIN_RUNTIMES: OnceLock<StdMutex<HashMap<String, Arc<StdMutex<PluginRuntime>>>>> =
    OnceLock::new();
static PLUGIN_PROCESSES: OnceLock<StdMutex<HashMap<String, Arc<StdMutex<ProcessSandbox>>>>> =
    OnceLock::new();
static PLUGIN_WASMS: OnceLock<StdMutex<HashMap<String, Arc<StdMutex<WasmSandbox>>>>> =
    OnceLock::new();

fn plugin_runtimes() -> &'static StdMutex<HashMap<String, Arc<StdMutex<PluginRuntime>>>> {
    PLUGIN_RUNTIMES.get_or_init(|| StdMutex::new(HashMap::new()))
}
fn plugin_processes() -> &'static StdMutex<HashMap<String, Arc<StdMutex<ProcessSandbox>>>> {
    PLUGIN_PROCESSES.get_or_init(|| StdMutex::new(HashMap::new()))
}
fn plugin_wasms() -> &'static StdMutex<HashMap<String, Arc<StdMutex<WasmSandbox>>>> {
    PLUGIN_WASMS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn sandbox_err(err: openfic_sandbox::SandboxError) -> (&'static str, String) {
    (err.code(), err.to_string())
}

fn dispatch_plugin_validate(params: Value) -> Result<Value, (&'static str, String)> {
    let params: PluginValidateRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let spec: ManifestSpec = serde_json::from_str(&params.manifest_json)
        .map_err(|err| ("invalid_params", err.to_string()))?;
    let plugin_id = spec.id.clone();
    let kind = spec.entry.kind();
    let entry_kind = match kind {
        EntryKind::Python => "python",
        EntryKind::Process => "process",
        EntryKind::Wasm => "wasm",
    }
    .to_string();
    // 只校验并登记，绝不在 validate 阶段启动不可信入口（模块/命令的执行留到 supervise start）。
    let mut runtime = PluginRuntime::new(spec).map_err(sandbox_err)?;
    runtime.validate().map_err(sandbox_err)?;
    plugin_runtimes()
        .lock()
        .unwrap()
        .insert(plugin_id.clone(), Arc::new(StdMutex::new(runtime)));
    serde_json::to_value(PluginValidateResponse {
        plugin_id,
        valid: true,
        code: String::new(),
        message: String::new(),
        entry_kind,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_plugin_invoke(params: Value) -> Result<Value, (&'static str, String)> {
    let params: PluginInvokeRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let started = std::time::Instant::now();
    let proc_arc = plugin_processes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned();
    if let Some(proc_arc) = proc_arc {
        let mut guard = proc_arc.lock().unwrap();
        let result = guard
            .invoke(&params.capability, params.payload)
            .map_err(sandbox_err)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        return serde_json::to_value(PluginInvokeResponse {
            plugin_id: params.plugin_id,
            result,
            elapsed_ms,
        })
        .map_err(|err| ("internal_error", err.to_string()));
    }
    let wasm_arc = plugin_wasms()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned();
    if let Some(wasm_arc) = wasm_arc {
        let mut guard = wasm_arc.lock().unwrap();
        let result = guard
            .invoke(&params.capability, params.payload)
            .map_err(sandbox_err)?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        return serde_json::to_value(PluginInvokeResponse {
            plugin_id: params.plugin_id,
            result,
            elapsed_ms,
        })
        .map_err(|err| ("internal_error", err.to_string()));
    }
    let runtime_arc = plugin_runtimes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned()
        .ok_or_else(|| {
            (
                "not_running",
                format!("unknown plugin: {}", params.plugin_id),
            )
        })?;
    let rt = runtime_arc.lock().unwrap();
    rt.check_capability(&params.capability)
        .map_err(sandbox_err)?;
    Err((
        "not_running",
        format!(
            "plugin {} is {} (not started in this shell)",
            params.plugin_id,
            rt.state.as_str()
        ),
    ))
}

fn dispatch_plugin_supervise(params: Value) -> Result<Value, (&'static str, String)> {
    let params: PluginSuperviseRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    let action = params.action.as_str();
    let base_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // wasm：仅 start/restart 时构造 WasmSandbox（读模块字节）；status/stop 只读/清理登记。
    let wasm_spec = {
        let runtimes = plugin_runtimes().lock().unwrap();
        runtimes
            .get(&params.plugin_id)
            .map(|arc| arc.lock().unwrap().spec.clone())
    };
    if let Some(spec) = wasm_spec.filter(|sp| sp.entry.kind() == EntryKind::Wasm) {
        match action {
            "start" | "restart" => {
                let sandbox = WasmSandbox::new(spec, base_dir).map_err(sandbox_err)?;
                plugin_wasms()
                    .lock()
                    .unwrap()
                    .insert(params.plugin_id.clone(), Arc::new(StdMutex::new(sandbox)));
            }
            "stop" => {
                plugin_wasms().lock().unwrap().remove(&params.plugin_id);
            }
            "status" => {}
            other => {
                return Err((
                    "invalid_params",
                    format!("unsupported plugin action: {other}"),
                ))
            }
        }
        let alive = plugin_wasms()
            .lock()
            .unwrap()
            .contains_key(&params.plugin_id);
        let state = if alive { "running" } else { "disabled" }.to_string();
        return serde_json::to_value(PluginSuperviseResponse {
            plugin_id: params.plugin_id,
            action: action.to_string(),
            state,
            alive,
            restarts: if action == "restart" { 1 } else { 0 },
            pid: None,
        })
        .map_err(|err| ("internal_error", err.to_string()));
    }
    let proc_arc = plugin_processes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned();
    // process：start/restart 时从已验证 runtime 构造并拉起（validate 不启动）。
    if proc_arc.is_none() && (action == "start" || action == "restart") {
        let spec = {
            let runtimes = plugin_runtimes().lock().unwrap();
            runtimes
                .get(&params.plugin_id)
                .map(|arc| arc.lock().unwrap().spec.clone())
        };
        if let Some(spec) = spec.filter(|sp| sp.entry.kind() == EntryKind::Process) {
            let mut sandbox = ProcessSandbox::new(spec, base_dir).map_err(sandbox_err)?;
            sandbox.start().map_err(sandbox_err)?;
            plugin_processes()
                .lock()
                .unwrap()
                .insert(params.plugin_id.clone(), Arc::new(StdMutex::new(sandbox)));
        }
    }
    let proc_arc = plugin_processes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned();
    let (alive, restarts, pid, state) = if let Some(proc_arc) = proc_arc {
        let mut guard = proc_arc.lock().unwrap();
        match action {
            "status" => {
                let a = guard.is_alive();
                let runtime_arc = guard.runtime();
                let rt = runtime_arc.lock().unwrap();
                (a, rt.restarts, guard.pid(), rt.state.as_str().to_string())
            }
            "stop" => {
                guard.stop();
                (
                    false,
                    guard.runtime().lock().unwrap().restarts,
                    None,
                    "disabled".to_string(),
                )
            }
            "restart" => {
                guard.stop();
                guard.start().map_err(sandbox_err)?;
                let a = guard.is_alive();
                let runtime_arc = guard.runtime();
                let rt = runtime_arc.lock().unwrap();
                (
                    a,
                    rt.restarts + 1,
                    guard.pid(),
                    rt.state.as_str().to_string(),
                )
            }
            "start" => {
                guard.start().map_err(sandbox_err)?;
                let a = guard.is_alive();
                let runtime_arc = guard.runtime();
                let rt = runtime_arc.lock().unwrap();
                (a, rt.restarts, guard.pid(), rt.state.as_str().to_string())
            }
            other => {
                return Err((
                    "invalid_params",
                    format!("unsupported plugin action: {other}"),
                ))
            }
        }
    } else if action == "status" {
        match plugin_runtimes()
            .lock()
            .unwrap()
            .get(&params.plugin_id)
            .cloned()
        {
            Some(arc) => {
                let rt = arc.lock().unwrap();
                (false, rt.restarts, None, rt.state.as_str().to_string())
            }
            None => {
                return Err((
                    "not_running",
                    format!("unknown plugin: {}", params.plugin_id),
                ))
            }
        }
    } else {
        return Err((
            "not_running",
            format!("plugin {} not started", params.plugin_id),
        ));
    };
    serde_json::to_value(PluginSuperviseResponse {
        plugin_id: params.plugin_id,
        action: action.to_string(),
        state,
        alive,
        restarts,
        pid,
    })
    .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_plugin_audit(params: Value) -> Result<Value, (&'static str, String)> {
    let params: PluginAuditRequest =
        serde_json::from_value(params).map_err(|err| ("invalid_params", err.to_string()))?;
    if let Some(wasm_arc) = plugin_wasms()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned()
    {
        let wasm_guard = wasm_arc.lock().unwrap();
        let runtime_arc = wasm_guard.runtime();
        let rt = runtime_arc.lock().unwrap();
        let records = rt
            .audit
            .iter()
            .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
            .collect();
        return serde_json::to_value(PluginAuditResponse { records })
            .map_err(|err| ("internal_error", err.to_string()));
    }
    if let Some(proc_arc) = plugin_processes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned()
    {
        let proc_guard = proc_arc.lock().unwrap();
        let runtime_arc = proc_guard.runtime();
        let rt = runtime_arc.lock().unwrap();
        let records = rt
            .audit
            .iter()
            .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
            .collect();
        return serde_json::to_value(PluginAuditResponse { records })
            .map_err(|err| ("internal_error", err.to_string()));
    }
    let runtime_arc = plugin_runtimes()
        .lock()
        .unwrap()
        .get(&params.plugin_id)
        .cloned()
        .ok_or_else(|| {
            (
                "not_running",
                format!("unknown plugin: {}", params.plugin_id),
            )
        })?;
    let rt = runtime_arc.lock().unwrap();
    let records = rt
        .audit
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    serde_json::to_value(PluginAuditResponse { records })
        .map_err(|err| ("internal_error", err.to_string()))
}

fn dispatch_plugin_thread(request: &Request, tx: &mpsc::Sender<Result<Value, (String, String)>>) {
    let sender = tx.clone();
    let params = request.params.clone();
    std::thread::spawn(move || {
        let result =
            dispatch_plugin_invoke(params).map_err(|(code, message)| (code.to_string(), message));
        let _ = sender.send(result);
    });
}

fn dispatch(request: &Request) -> Result<Value, (&'static str, String)> {
    match request.method.as_str() {
        "chunk.split" => dispatch_chunk(request),
        "runtime.notify" => dispatch_runtime_notify(request.params.clone()),
        "runtime.event" => dispatch_runtime_event(request.params.clone()),
        "runtime.supervise" => dispatch_runtime_supervise(request.params.clone()),
        "runtime.watchdog_scan" => dispatch_runtime_watchdog(request.params.clone()),
        "runtime.status" => dispatch_runtime_status(request.params.clone()),
        "plugin.validate" => dispatch_plugin_validate(request.params.clone()),
        "plugin.invoke" => dispatch_plugin_invoke(request.params.clone()),
        "plugin.supervise" => dispatch_plugin_supervise(request.params.clone()),
        "plugin.audit" => dispatch_plugin_audit(request.params.clone()),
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
            "plugin.validate".to_string(),
            "plugin.invoke".to_string(),
            "plugin.supervise".to_string(),
            "plugin.audit".to_string(),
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
                    } else if request.method == "plugin.invoke" {
                        pending += 1;
                        dispatch_plugin_thread(&request, &result_tx);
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
