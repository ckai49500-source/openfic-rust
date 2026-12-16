//! OpenFic Rust sidecar 的本地 IPC 协议（v1）。
//!
//! 传输：stdio（首期）或 named pipe；帧格式为 4 字节大端长度前缀 + UTF-8 JSON。
//! 约定：stdout 只承载协议数据，日志一律走 stderr。

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

/// 协议版本；不兼容时握手失败，调用方应自动降级回 Python 实现。
pub const PROTOCOL_VERSION: u32 = 1;

/// 单帧上限（16 MiB），防止异常报文撑爆内存。
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// 握手请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub client: String,
}

/// 握手响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ready {
    pub protocol_version: u32,
    pub server_version: String,
    pub methods: Vec<String>,
}

/// 通用请求：method + 可选 params。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// `chunk.split` 入参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkSplitRequest {
    pub text: String,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
}

/// `chunk.split` 出参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkSplitResponse {
    pub chunks: Vec<String>,
    pub separator: String,
    pub elapsed_ms: f64,
}

/// `retrieval.search` 入参（向量由 Python 提供）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalSearchRequest {
    pub db_uri: String,
    pub table_name: String,
    pub query_text: String,
    #[serde(default)]
    pub query_vector: Vec<f32>,
    #[serde(default = "default_retrieval_mode")]
    pub mode: String,
    #[serde(default = "default_vector_top_k")]
    pub vector_top_k: usize,
    #[serde(default = "default_bm25_top_k")]
    pub bm25_top_k: usize,
    #[serde(default = "default_retrieval_limit")]
    pub limit: usize,
    #[serde(default = "default_rrf_k")]
    pub rrf_k: i64,
    #[serde(default = "default_rrf_alpha")]
    pub rrf_alpha: f64,
    #[serde(default = "default_distance_metric")]
    pub distance_metric: String,
    pub where_clause: Option<String>,
    pub ef_search: Option<usize>,
}

fn default_retrieval_mode() -> String {
    "hybrid".to_string()
}
fn default_vector_top_k() -> usize {
    20
}
fn default_bm25_top_k() -> usize {
    20
}
fn default_retrieval_limit() -> usize {
    10
}
fn default_rrf_k() -> i64 {
    60
}
fn default_rrf_alpha() -> f64 {
    0.7
}
fn default_distance_metric() -> String {
    "cosine".to_string()
}

/// `retrieval.search` 单条命中。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalHit {
    pub document_id: String,
    pub chunk_id: String,
    pub chunk_index: i32,
    pub text: String,
    pub metadata: String,
    pub score: f64,
    pub vector_score: Option<f64>,
    pub bm25_score: Option<f64>,
    pub rrf_score: Option<f64>,
    pub matched_by: String,
}

/// `retrieval.search` 出参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalSearchResponse {
    pub hits: Vec<RetrievalHit>,
    pub elapsed_ms: f64,
}

/// `retrieval.ensure` 入参：建表（含空表时的表结构）并按需建索引。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalEnsureRequest {
    pub db_uri: String,
    pub table_name: String,
    pub dimensions: usize,
    #[serde(default)]
    pub filterable_fields: Vec<String>,
    #[serde(default = "default_distance_metric")]
    pub distance_metric: String,
    #[serde(default)]
    pub force_rebuild: bool,
}

/// `asr.transcribe` 入参（音频内存传递，不落盘）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrTranscribeRequest {
    pub language: String,
    pub model_path: String,
    pub tokens_path: String,
    pub vad_path: String,
    /// 已校验的 16 kHz 单声道 s16le PCM（base64，解码后 2 字节/采样；上限与主仓 MAX_BYTES 一致）。
    pub pcm_base64: String,
}

/// `asr.transcribe` 出参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrTranscribeResponse {
    pub text: String,
    pub elapsed_ms: f64,
    pub audio_seconds: f64,
    pub segments: usize,
    /// 每段 strip 后文本的 sha256 十六进制（逐段等价证据；旧构建缺省为空）。
    #[serde(default)]
    pub segment_sha256: Vec<String>,
}

/// `asr.status` 入参（与 transcribe 共用路径字段，pcm 可缺省）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrStatusRequest {
    #[serde(default)]
    pub language: String,
    pub model_path: String,
    pub tokens_path: String,
    pub vad_path: String,
    #[serde(default)]
    pub pcm_base64: String,
}

/// `asr.status` 出参（只报模型文件就绪状态，不含路径内容以外的敏感信息）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrStatusResponse {
    pub ready: bool,
    pub model_exists: bool,
    pub tokens_exists: bool,
    pub vad_exists: bool,
    pub version: String,
}

/// `runtime.notify` 入参（与主仓 transport.messages.JobNotification 对齐；只传 job_id）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeNotifyRequest {
    pub job_id: String,
}

/// `runtime.notify` 出参（透传计数，不承载任务体；DB 仍是真源）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeNotifyResponse {
    #[serde(default)]
    pub job_id: String,
    pub notifications: usize,
    pub elapsed_ms: f64,
}

/// `runtime.event` 入参（事件透传：与主仓 BackgroundEventMessage 对齐，不解析 payload）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEventRequest {
    #[serde(rename = "type")]
    pub event_type: String,
    pub job_id: String,
    #[serde(default)]
    pub job_type: String,
    pub payload: serde_json::Value,
}

/// `runtime.event` 出参（透传计数；DB 仍是真源）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEventResponse {
    pub events: usize,
    pub elapsed_ms: f64,
}

/// `runtime.supervise` 入参（进程监督命令：status/stop；restart 需先 stop 再下一条 status 观测）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSuperviseRequest {
    pub action: String,
    #[serde(default)]
    pub job_id: String,
}

/// `runtime.supervise` 出参（只报动作与存活状态，不承载业务状态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSuperviseResponse {
    pub action: String,
    pub alive: bool,
    pub restarts: usize,
    pub elapsed_ms: f64,
}

/// `runtime.watchdog_scan` 入参（P4-3 只读观测：过期 lease 候选与限流计数，不写 DB）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeWatchdogRequest {
    #[serde(default)]
    pub now_unix_ms: i64,
    #[serde(default)]
    pub jobs: Vec<RuntimeJobLease>,
    /// 并发上限（0=未指定，按 1 计）；与主仓 background_worker_concurrency 对齐透传。
    #[serde(default)]
    pub concurrency: usize,
    /// 每 job 超时透传（秒，0=未指定）；仅观测回显，执行仍由 Python service 负责。
    #[serde(default)]
    pub timeout_seconds: i64,
}

/// 看门狗扫描的最小 lease 视图（由 Python 侧从 DB 读取后透传，Rust 不查 DB）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeJobLease {
    pub job_id: String,
    pub status: String,
    #[serde(default)]
    pub lease_expires_at_unix_ms: i64,
    #[serde(default)]
    pub attempt_count: i64,
    #[serde(default)]
    pub max_attempts: i64,
}

/// `runtime.watchdog_scan` 出参（过期候选 job_id + 计数；不修改任何状态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeWatchdogResponse {
    pub expired_job_ids: Vec<String>,
    pub running: usize,
    pub concurrency: usize,
    pub timeout_seconds: i64,
    pub concurrency_limited: bool,
    pub elapsed_ms: f64,
}

/// `runtime.status` 入参（监督外壳状态查询；字段全部可选）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeStatusRequest {
    #[serde(default)]
    pub job_id: String,
}

/// `runtime.status` 出参（只报外壳启停与透传计数，不含任务正文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatusResponse {
    pub ready: bool,
    pub alive: bool,
    pub restarts: usize,
    pub notifications: usize,
    pub events: usize,
    pub elapsed_ms: f64,
}

/// `plugin.validate` 入参（manifest JSON 原样透传，字段兼容主仓 plugin.json）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginValidateRequest {
    pub manifest_json: String,
}

/// `plugin.validate` 出参（只回状态与错误码，不回正文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginValidateResponse {
    pub plugin_id: String,
    pub valid: bool,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub entry_kind: String,
}

/// `plugin.invoke` 入参（能力与 payload；payload 仅在沙箱内使用，不审计正文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInvokeRequest {
    pub plugin_id: String,
    pub capability: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// `plugin.invoke` 出参（结果信封与审计计数）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInvokeResponse {
    pub plugin_id: String,
    pub result: serde_json::Value,
    pub elapsed_ms: f64,
}

/// `plugin.supervise` 入参（动作：status/start/stop/restart）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSuperviseRequest {
    pub plugin_id: String,
    pub action: String,
}

/// `plugin.supervise` 出参（只报状态与重启计数）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSuperviseResponse {
    pub plugin_id: String,
    pub action: String,
    pub state: String,
    pub alive: bool,
    pub restarts: usize,
    #[serde(default)]
    pub pid: Option<u32>,
}

/// `plugin.audit` 入参（按插件读取审计环）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginAuditRequest {
    pub plugin_id: String,
}

/// `plugin.audit` 出参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginAuditResponse {
    pub records: Vec<serde_json::Value>,
}
/// 错误响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: String,
    pub message: String,
}

/// 写入一帧。
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> std::io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    writer.write_all(&(payload.len() as u32).to_be_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// 读取一帧。
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> std::io::Result<T> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buffer = vec![0u8; length];
    reader.read_exact(&mut buffer)?;
    serde_json::from_slice(&buffer)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let request = Request {
            method: "chunk.split".to_string(),
            params: serde_json::json!({
                "text": "段落一\n段落二",
                "chunk_size": 40,
                "chunk_overlap": 0
            }),
        };
        let mut buffer: Vec<u8> = Vec::new();
        write_frame(&mut buffer, &request).expect("写帧失败");

        let mut cursor = std::io::Cursor::new(buffer);
        let decoded: Request = read_frame(&mut cursor).expect("读帧失败");
        assert_eq!(decoded.method, "chunk.split");
        assert_eq!(decoded.params["chunk_size"], 40);
    }

    #[test]
    fn typed_params_round_trip() {
        let params = ChunkSplitRequest {
            text: "文本".to_string(),
            chunk_size: 800,
            chunk_overlap: 100,
        };
        let encoded = serde_json::to_value(&params).expect("序列化失败");
        let decoded: ChunkSplitRequest = serde_json::from_value(encoded).expect("反序列化失败");
        assert_eq!(decoded.chunk_size, 800);
        assert_eq!(decoded.chunk_overlap, 100);
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut header = (MAX_FRAME_BYTES as u32 + 1).to_be_bytes().to_vec();
        header.extend_from_slice(b"{}");
        let mut cursor = std::io::Cursor::new(header);
        let result: std::io::Result<Request> = read_frame(&mut cursor);
        assert!(result.is_err());
    }
}
