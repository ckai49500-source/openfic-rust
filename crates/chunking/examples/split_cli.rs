//! 差分比对用 CLI：每行读入一个 JSON 请求 {text, chunk_size, chunk_overlap}，
//! 每行输出一个 JSON 响应 {chunks, separator}。供 tools/compare.py 调用。

use std::io::{self, BufRead, Write};

use openfic_chunking::{split_text, ChunkerConfig};

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(value) => value,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(request) => {
                let text = request["text"].as_str().unwrap_or("");
                let chunk_size = request["chunk_size"].as_u64().unwrap_or(0) as usize;
                let chunk_overlap = request["chunk_overlap"].as_u64().unwrap_or(0) as usize;
                let outcome = split_text(
                    text,
                    ChunkerConfig {
                        chunk_size,
                        chunk_overlap,
                    },
                );
                serde_json::json!({
                    "chunks": outcome.chunks,
                    "separator": outcome.separator,
                })
            }
            Err(err) => serde_json::json!({ "error": err.to_string() }),
        };
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}
