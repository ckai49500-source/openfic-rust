//! OpenFic Rust sidecar：stdio 本地 IPC 服务（协议 v1）。
//!
//! 传输：stdin/stdout，4 字节大端长度前缀 + UTF-8 JSON；stdout 只写协议帧，日志走 stderr。
//! 交互：hello 握手 -> ready；随后可按帧发送 chunk.split / health / version / retrieval.search / retrieval.ensure 请求。
//! 约束：单帧上限由 openfic-ipc 的 MAX_FRAME_BYTES 控制；握手未完成或版本不匹配返回错误帧。
//! retrieval.* 在独立线程的 tokio 运行时中执行，避免阻塞分块服务；任一检索失败只回错误帧，不终止进程。

use std::io::{self, Write};
use std::sync::mpsc;

use openfic_chunking::{split_text, ChunkerConfig};
use openfic_ipc::{
    read_frame, write_frame, ChunkSplitRequest, ChunkSplitResponse, ErrorResponse, Hello, Ready,
    Request, RetrievalEnsureRequest, RetrievalHit, RetrievalSearchRequest, RetrievalSearchResponse,
    PROTOCOL_VERSION,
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

fn dispatch(request: &Request) -> Result<Value, (&'static str, String)> {
    match request.method.as_str() {
        "chunk.split" => dispatch_chunk(request),
        "health" => Ok(json!({ "status": "ok" })),
        "version" => Ok(json!({
            "server_version": env!("CARGO_PKG_VERSION"),
            "protocol_version": PROTOCOL_VERSION,
        })),
        other => Err(("unknown_method", format!("unknown method: {other}"))),
    }
}

fn main() {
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
            "retrieval.search".to_string(),
            "retrieval.ensure".to_string(),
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
