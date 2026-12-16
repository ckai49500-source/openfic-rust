//! sidecar stdio 协议集成测试：直接启动编译出的 openfic-sidecar 二进制。

use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use openfic_ipc::{
    read_frame, write_frame, AsrStatusResponse, ChunkSplitRequest, ChunkSplitResponse,
    ErrorResponse, Hello, Ready, Request, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

struct Sidecar {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Sidecar {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_openfic-sidecar"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动 sidecar 失败");
        let stdin = child.stdin.take().expect("缺少 stdin");
        let stdout = BufReader::new(child.stdout.take().expect("缺少 stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send<T: serde::Serialize>(&mut self, value: &T) {
        write_frame(self.stdin.as_mut().expect("stdin 已关闭"), value).expect("写帧失败");
    }

    fn recv<T: for<'de> serde::Deserialize<'de>>(&mut self) -> T {
        read_frame(&mut self.stdout).expect("读帧失败")
    }

    fn hello(&mut self) -> Ready {
        self.send(&Hello {
            protocol_version: PROTOCOL_VERSION,
            client: "sidecar-test".to_string(),
        });
        self.recv::<Ready>()
    }

    fn request(&mut self, method: &str, params: Value) {
        self.send(&Request {
            method: method.to_string(),
            params,
        });
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn wait_exit(mut self) -> i32 {
        self.stdin = None;
        self.child
            .wait()
            .expect("等待 sidecar 退出失败")
            .code()
            .unwrap_or(-1)
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn handshake_chunk_health_version() {
    let mut sc = Sidecar::spawn();
    let ready = sc.hello();
    assert_eq!(ready.protocol_version, PROTOCOL_VERSION);
    assert_eq!(ready.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        ready.methods,
        vec![
            "chunk.split",
            "runtime.notify",
            "runtime.event",
            "runtime.supervise",
            "runtime.watchdog_scan",
            "runtime.status",
            "plugin.validate",
            "plugin.invoke",
            "plugin.supervise",
            "plugin.audit",
            "retrieval.search",
            "retrieval.ensure",
            "asr.transcribe",
            "asr.status",
            "health",
            "version"
        ]
    );

    sc.request(
        "chunk.split",
        json!({
            "text": "段落A内容\n\n段落B内容",
            "chunk_size": 6,
            "chunk_overlap": 3
        }),
    );
    let response: ChunkSplitResponse = sc.recv();
    assert_eq!(response.chunks, vec!["段落A内容", "A内容段落B内容"]);
    assert_eq!(response.separator, "\n\n");
    assert!(response.elapsed_ms >= 0.0);

    sc.request(
        "chunk.split",
        json!({ "text": "", "chunk_size": 800, "chunk_overlap": 100 }),
    );
    let empty: ChunkSplitResponse = sc.recv();
    assert!(empty.chunks.is_empty());
    assert_eq!(empty.separator, "\n");

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    sc.request("version", Value::Null);
    let version: Value = sc.recv();
    assert_eq!(version["server_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(version["protocol_version"], PROTOCOL_VERSION);

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn typed_chunk_request_serialization_round_trip() {
    let params = ChunkSplitRequest {
        text: "第一段\n第二段".to_string(),
        chunk_size: 40,
        chunk_overlap: 0,
    };
    let value = serde_json::to_value(&params).expect("序列化失败");
    assert_eq!(value["chunk_size"], 40);
    let decoded: ChunkSplitRequest = serde_json::from_value(value).expect("反序列化失败");
    assert_eq!(decoded.text, params.text);
}

#[test]
fn hello_tolerates_capabilities_field() {
    let mut sc = Sidecar::spawn();
    sc.send(&json!({
        "protocol_version": PROTOCOL_VERSION,
        "client": "sidecar-test",
        "capabilities": ["chunk.split"]
    }));
    let ready: Ready = sc.recv();
    assert_eq!(ready.protocol_version, PROTOCOL_VERSION);
    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn version_mismatch_returns_error() {
    let mut sc = Sidecar::spawn();
    sc.send(&json!({ "protocol_version": PROTOCOL_VERSION + 1, "client": "sidecar-test" }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "version_mismatch");
    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn request_before_hello_is_rejected() {
    let mut sc = Sidecar::spawn();
    sc.request("health", Value::Null);
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "handshake_required");
    assert_eq!(sc.wait_exit(), 1);
}

#[test]
fn invalid_hello_is_rejected() {
    let mut sc = Sidecar::spawn();
    sc.send(&json!({ "protocol_version": "not-a-number", "client": "sidecar-test" }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_hello");
    assert_eq!(sc.wait_exit(), 1);
}

#[test]
fn invalid_params_and_unknown_method_keep_connection_alive() {
    let mut sc = Sidecar::spawn();
    sc.hello();

    sc.request("chunk.split", json!({ "text": 123 }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    sc.request("nope", Value::Null);
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "unknown_method");

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn malformed_json_frame_returns_error() {
    let mut sc = Sidecar::spawn();
    sc.hello();
    let payload = b"{not json";
    {
        let stdin = sc.stdin.as_mut().expect("缺少 stdin");
        stdin
            .write_all(&(payload.len() as u32).to_be_bytes())
            .unwrap();
        stdin.write_all(payload).unwrap();
        stdin.flush().unwrap();
    }
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_frame");
    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn oversized_frame_returns_error() {
    let mut sc = Sidecar::spawn();
    sc.hello();
    {
        let stdin = sc.stdin.as_mut().expect("缺少 stdin");
        stdin
            .write_all(&(MAX_FRAME_BYTES as u32 + 1).to_be_bytes())
            .unwrap();
        stdin.flush().unwrap();
    }
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_frame");
    assert!(
        err.message.contains("frame too large"),
        "message={}",
        err.message
    );
    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn retrieval_invalid_params_keep_connection_alive() {
    // 检索坏参/未知 mode 只回错误帧，不终止进程；随后 health 仍可达。
    let mut sc = Sidecar::spawn();
    sc.hello();

    sc.request(
        "retrieval.search",
        json!({
            "db_uri": "unused",
            "table_name": "unused",
            "query_text": "x",
            "mode": "nope"
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    sc.request("retrieval.search", json!({ "db_uri": 123 }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn retrieval_error_keeps_connection_alive() {
    // 表不存在等检索错误同样只回 retrieval_error，进程不退出。
    let mut sc = Sidecar::spawn();
    sc.hello();

    sc.request(
        "retrieval.search",
        json!({
            "db_uri": "D:/definitely-missing-openfic-p2/no-such-db",
            "table_name": "missing_table",
            "query_text": "推开门",
            "query_vector": [1.0, 0.0],
            "mode": "vector",
            "limit": 2
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "retrieval_error", "message={}", err.message);

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn runtime_notify_and_status_keep_connection_alive() {
    let mut sc = Sidecar::spawn();
    sc.hello();

    sc.request("runtime.notify", json!({ "job_id": "job-1" }));
    let resp: Value = sc.recv();
    assert_eq!(resp["job_id"], "job-1");
    assert_eq!(resp["notifications"], 1);

    sc.request("runtime.notify", json!({ "job_id": "job-1" }));
    let resp: Value = sc.recv();
    assert_eq!(resp["notifications"], 2);

    sc.request("runtime.status", json!({}));
    let status: Value = sc.recv();
    assert_eq!(status["ready"], true);
    assert_eq!(status["notifications"], 2);
    assert_eq!(status["events"], 0);

    sc.request("runtime.notify", json!({ "job_id": "  " }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    sc.request("runtime.notify", json!({ "job_id": 123 }));
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    sc.request(
        "runtime.event",
        json!({ "type": "job_started", "job_id": "job-1", "job_type": "chapter_export", "payload": {"x": 1} }),
    );
    let resp: Value = sc.recv();
    assert_eq!(resp["events"], 1);

    sc.request("runtime.supervise", json!({ "action": "restart" }));
    let resp: Value = sc.recv();
    assert_eq!(resp["alive"], true);
    assert_eq!(resp["restarts"], 1);

    sc.request("runtime.supervise", json!({ "action": "stop" }));
    let resp: Value = sc.recv();
    assert_eq!(resp["alive"], false);

    sc.request("runtime.status", json!({}));
    let status: Value = sc.recv();
    assert_eq!(status["ready"], false);
    assert_eq!(status["alive"], false);
    assert_eq!(status["restarts"], 1);

    sc.request("runtime.supervise", json!({ "action": "restart" }));
    let resp: Value = sc.recv();
    assert_eq!(resp["alive"], true);
    assert_eq!(resp["restarts"], 2);

    sc.request(
        "runtime.watchdog_scan",
        json!({
            "now_unix_ms": 2000,
            "jobs": [
                {"job_id": "a", "status": "running", "lease_expires_at_unix_ms": 1000},
                {"job_id": "b", "status": "running", "lease_expires_at_unix_ms": 9000},
                {"job_id": "c", "status": "pending", "lease_expires_at_unix_ms": 1000}
            ]
        }),
    );
    let resp: Value = sc.recv();
    assert_eq!(resp["expired_job_ids"], json!(["a"]));
    assert_eq!(resp["running"], 2);
    assert_eq!(resp["concurrency"], 1);
    assert_eq!(resp["concurrency_limited"], true);

    sc.request(
        "runtime.watchdog_scan",
        json!({
            "now_unix_ms": 2000,
            "concurrency": 5,
            "timeout_seconds": 300,
            "jobs": [
                {"job_id": "a", "status": "running", "lease_expires_at_unix_ms": 1000},
                {"job_id": "b", "status": "running", "lease_expires_at_unix_ms": 9000}
            ]
        }),
    );
    let resp: Value = sc.recv();
    assert_eq!(resp["concurrency"], 5);
    assert_eq!(resp["timeout_seconds"], 300);
    assert_eq!(resp["concurrency_limited"], false);

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn asr_status_and_invalid_inputs_keep_connection_alive() {
    let mut sc = Sidecar::spawn();
    sc.hello();

    // status 缺 pcm_base64 亦可达（独立结构，字段默认），模型缺失时 ready=false
    sc.request(
        "asr.status",
        json!({
            "model_path": "/definitely-missing-openfic-asr/model.onnx",
            "tokens_path": "/definitely-missing-openfic-asr/tokens.txt",
            "vad_path": "/definitely-missing-openfic-asr/vad.onnx"
        }),
    );
    let status: AsrStatusResponse = sc.recv();
    assert!(!status.ready);
    assert!(!status.model_exists && !status.tokens_exists && !status.vad_exists);

    // 非法 base64
    sc.request(
        "asr.transcribe",
        json!({
            "language": "auto",
            "model_path": "/definitely-missing-openfic-asr/model.onnx",
            "tokens_path": "/definitely-missing-openfic-asr/tokens.txt",
            "vad_path": "/definitely-missing-openfic-asr/vad.onnx",
            "pcm_base64": "!!!not-base64!!!"
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    // 奇数字节（单字节解码）
    sc.request(
        "asr.transcribe",
        json!({
            "language": "auto",
            "model_path": "/definitely-missing-openfic-asr/model.onnx",
            "tokens_path": "/definitely-missing-openfic-asr/tokens.txt",
            "vad_path": "/definitely-missing-openfic-asr/vad.onnx",
            "pcm_base64": "AA=="
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    // 不支持语言
    sc.request(
        "asr.transcribe",
        json!({
            "language": "fr",
            "model_path": "/definitely-missing-openfic-asr/model.onnx",
            "tokens_path": "/definitely-missing-openfic-asr/tokens.txt",
            "vad_path": "/definitely-missing-openfic-asr/vad.onnx",
            "pcm_base64": "AAAA"
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "invalid_params");

    // 模型未就绪（合法短 PCM + 白名单语言）→ asr_not_ready，进程仍存活
    sc.request(
        "asr.transcribe",
        json!({
            "language": "auto",
            "model_path": "/definitely-missing-openfic-asr/model.onnx",
            "tokens_path": "/definitely-missing-openfic-asr/tokens.txt",
            "vad_path": "/definitely-missing-openfic-asr/vad.onnx",
            "pcm_base64": "AAAAAAAAAAAAAAAAAAAAAA=="
        }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "asr_not_ready", "message={}", err.message);

    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");

    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn eof_before_hello_exits_cleanly() {
    let mut sc = Sidecar::spawn();
    sc.close_stdin();
    let mut output = Vec::new();
    sc.stdout
        .read_to_end(&mut output)
        .expect("读取 stdout 失败");
    assert!(output.is_empty(), "握手前关闭不应输出任何字节");
    assert_eq!(sc.wait_exit(), 0);
}

#[test]
fn plugin_validate_and_capability_denied() {
    let mut sc = Sidecar::spawn();
    let ready = sc.hello();
    assert!(ready.methods.iter().any(|m| m == "plugin.validate"));
    let manifest = json!({
        "id": "proto-plugin", "name": "Proto", "version": "1.0.0", "api_version": 1,
        "entry": "main.py", "resources": ["panel"], "capabilities": ["storage"]
    });
    sc.request(
        "plugin.validate",
        json!({ "manifest_json": manifest.to_string() }),
    );
    let resp: Value = sc.recv();
    assert_eq!(resp["valid"], json!(true));
    assert_eq!(resp["plugin_id"], json!("proto-plugin"));
    assert_eq!(resp["entry_kind"], json!("python"));
    // 未声明能力 -> capability_denied；未知插件再查 audit 保持连接存活。
    sc.request(
        "plugin.invoke",
        json!({ "plugin_id": "proto-plugin", "capability": "secrets", "payload": {} }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "capability_denied", "message={}", err.message);
    sc.request("plugin.audit", json!({ "plugin_id": "proto-plugin" }));
    let audit: Value = sc.recv();
    assert!(audit["records"].is_array());
    sc.request("health", Value::Null);
    let health: Value = sc.recv();
    assert_eq!(health["status"], "ok");
    assert_eq!(sc.wait_exit(), 0);
}
#[test]
fn plugin_process_full_chain() {
    // process 全链路：validate（不启动）-> supervise start -> invoke -> restart(pid变化) -> audit 同时含 ok 与 capability_denied
    let Some(py) = std::env::var_os("OPENFIC_TEST_PYTHON") else {
        return;
    };
    let helper = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../sandbox/tests/process_echo_helper.py");
    if !helper.exists() {
        return;
    }
    let mut sc = Sidecar::spawn();
    sc.hello();
    let manifest = json!({
        "id": "proc-plugin", "name": "Proc", "version": "1.0.0", "api_version": 1,
        "entry": {"kind": "process", "command": [py.to_string_lossy().to_string(), helper.to_string_lossy().to_string()]},
        "resources": ["panel"], "capabilities": ["storage"],
        "resource_limits": {"timeout_seconds": 10, "memory_bytes": 536870912, "fuel": 0, "max_concurrent": 4}
    });
    sc.request(
        "plugin.validate",
        json!({ "manifest_json": manifest.to_string() }),
    );
    let resp: Value = sc.recv();
    assert_eq!(resp["valid"], json!(true), "resp={resp}");
    assert_eq!(resp["entry_kind"], json!("process"));
    sc.request(
        "plugin.supervise",
        json!({ "plugin_id": "proc-plugin", "action": "start" }),
    );
    let sup: Value = sc.recv();
    assert_eq!(sup["alive"], json!(true), "sup={sup}");
    let pid1 = sup["pid"].as_u64().expect("pid after start");
    sc.request("plugin.invoke", json!({ "plugin_id": "proc-plugin", "capability": "storage", "payload": {"mode": "echo", "v": 7} }));
    let inv: Value = sc.recv();
    assert_eq!(inv["result"]["echo"]["v"], json!(7), "inv={inv}");
    sc.request(
        "plugin.invoke",
        json!({ "plugin_id": "proc-plugin", "capability": "secrets", "payload": {} }),
    );
    let err: ErrorResponse = sc.recv();
    assert_eq!(err.code, "capability_denied", "message={}", err.message);
    sc.request(
        "plugin.supervise",
        json!({ "plugin_id": "proc-plugin", "action": "restart" }),
    );
    let sup2: Value = sc.recv();
    let pid2 = sup2["pid"].as_u64().expect("pid after restart");
    assert_ne!(pid1, pid2);
    sc.request("plugin.audit", json!({ "plugin_id": "proc-plugin" }));
    let audit: Value = sc.recv();
    let results: Vec<String> = audit["records"]
        .as_array()
        .expect("records")
        .iter()
        .filter_map(|r| r["result"].as_str().map(|s| s.to_string()))
        .collect();
    assert!(results.iter().any(|r| r == "ok"), "audit={audit}");
    assert!(
        results.iter().any(|r| r == "capability_denied"),
        "audit={audit}"
    );
    sc.request(
        "plugin.supervise",
        json!({ "plugin_id": "proc-plugin", "action": "stop" }),
    );
    let _stop: Value = sc.recv();
    assert_eq!(sc.wait_exit(), 0);
}
