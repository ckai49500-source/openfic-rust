//! OpenFic Rust sidecar：stdio 本地 IPC 服务（协议 v1）。
//!
//! 传输：stdin/stdout，4 字节大端长度前缀 + UTF-8 JSON；stdout 只写协议帧，日志走 stderr。
//! 交互：hello 握手 -> ready；随后可按帧发送 chunk.split / health / version 请求。
//! 约束：单帧上限由 openfic-ipc 的 MAX_FRAME_BYTES 控制；握手未完成或版本不匹配返回错误帧。

use std::io::{self, Write};

use openfic_chunking::{split_text, ChunkerConfig};
use openfic_ipc::{
    read_frame, write_frame, ChunkSplitRequest, ChunkSplitResponse, ErrorResponse, Hello, Ready,
    Request, PROTOCOL_VERSION,
};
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

fn dispatch(request: &Request) -> Result<Value, (&'static str, String)> {
    match request.method.as_str() {
        "chunk.split" => {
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
        "health" => Ok(json!({ "status": "ok" })),
        "version" => Ok(json!({
            "server_version": env!("CARGO_PKG_VERSION"),
            "protocol_version": PROTOCOL_VERSION,
        })),
        other => Err(("unknown_method", format!("unknown method: {other}"))),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    // ---- 握手：首帧必须是 hello ----
    let first: Value = match read_frame(&mut reader) {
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
            "health".to_string(),
            "version".to_string(),
        ],
    };
    if let Err(err) = write_frame(&mut writer, &ready) {
        eprintln!("写入 ready 帧失败: {err}");
        std::process::exit(1);
    }

    // ---- 请求循环 ----
    loop {
        let request: Request = match read_frame(&mut reader) {
            Ok(request) => request,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(err) => {
                write_error(&mut writer, "invalid_frame", &err.to_string());
                break;
            }
        };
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
