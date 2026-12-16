use std::path::PathBuf;

use openfic_sandbox::{
    EntryKind, EntrySpec, EntryValue, ManifestSpec, PluginState, ProcessSandbox, ResourceLimits,
    SandboxError, WasmSandbox,
};
use serde_json::json;
use std::sync::Mutex;

// wasm 测试共享进程级 OPENFIC_WASM_WORKER 环境变量，必须串行（防竞态）。
static WASM_ENV_LOCK: Mutex<()> = Mutex::new(());

fn spec_with(kind: EntryKind, limits: ResourceLimits) -> ManifestSpec {
    let entry = match kind {
        EntryKind::Process => EntryValue::Spec(EntrySpec {
            kind,
            path: String::new(),
            command: vec![
                "python".to_string(),
                "-c".to_string(),
                "print(1)".to_string(),
            ],
        }),
        EntryKind::Wasm => EntryValue::Spec(EntrySpec {
            kind,
            path: "plugin.wasm".to_string(),
            command: Vec::new(),
        }),
        EntryKind::Python => EntryValue::Text("main.py".to_string()),
    };
    ManifestSpec {
        id: "exec-plugin".to_string(),
        name: "Exec".to_string(),
        version: "1.0.0".to_string(),
        api_version: 1,
        entry,
        resources: vec!["panel".to_string()],
        capabilities: vec!["storage".to_string()],
        network_hosts: Vec::new(),
        resource_limits: Some(limits),
    }
}

fn python_exe() -> String {
    if let Ok(p) = std::env::var("OPENFIC_TEST_PYTHON") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    // ubuntu-latest 无 `python` 命令，PATH 回退优先 python3。
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return "python3".to_string();
    }
    "python".to_string()
}

fn process_spec(limits: ResourceLimits) -> ManifestSpec {
    let helper = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/process_echo_helper.py");
    let mut s = spec_with(EntryKind::Process, limits);
    if let EntryValue::Spec(spec) = &mut s.entry {
        spec.command = vec![python_exe(), helper.to_string_lossy().to_string()];
    }
    s
}

#[test]
fn process_echo_and_second_invoke() {
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 512 * 1024 * 1024,
        fuel: 0,
        max_concurrent: 4,
    };
    let mut sb = ProcessSandbox::new(process_spec(limits), std::env::temp_dir()).expect("new");
    sb.start().expect("start");
    let r1 = sb
        .invoke("storage", json!({"mode": "echo", "v": 1}))
        .expect("invoke1");
    assert_eq!(r1["ok"], json!(true));
    let r2 = sb
        .invoke("storage", json!({"mode": "echo", "v": 2}))
        .expect("invoke2 must survive first stdout take");
    assert_eq!(r2["echo"]["v"], json!(2));
    sb.stop();
}

#[test]
fn process_timeout_kills_and_reports_quota() {
    let limits = ResourceLimits {
        timeout_seconds: 1,
        memory_bytes: 512 * 1024 * 1024,
        fuel: 0,
        max_concurrent: 4,
    };
    let mut sb = ProcessSandbox::new(process_spec(limits), std::env::temp_dir()).expect("new");
    sb.start().expect("start");
    let pid = sb.pid().expect("pid");
    let err = sb.invoke("storage", json!({"mode": "hang"})).unwrap_err();
    assert_eq!(err.code(), "quota_exceeded", "err={err}");
    assert!(!sb.is_alive(), "pid {pid} must be killed after timeout");
    let binding = sb.runtime();
    let rt = binding.lock().unwrap();
    assert_eq!(rt.state, PluginState::Crashed);
    assert!(rt.audit.iter().any(|a| a.result == "quota_exceeded"));
}

#[test]
fn process_over_memory_killed() {
    // 子进程峰值通常 >30MiB；上限设 5MiB 必触发轮询 kill（Windows WorkingSet 为真实值）。
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 5 * 1024 * 1024,
        fuel: 0,
        max_concurrent: 4,
    };
    let mut sb = ProcessSandbox::new(process_spec(limits), std::env::temp_dir()).expect("new");
    sb.start().expect("start");
    let err = sb.invoke("storage", json!({"mode": "alloc"})).unwrap_err();
    assert!(
        err.code() == "quota_exceeded" || err.code() == "crashed",
        "err={err} code={}",
        err.code()
    );
    assert!(!sb.is_alive());
}

fn wasm_worker_exe() -> String {
    env!("CARGO_BIN_EXE_openfic-wasm-worker").to_string()
}
fn set_worker_env() {
    std::env::set_var("OPENFIC_WASM_WORKER", wasm_worker_exe());
}
#[test]
fn wasm_fuel_exhaustion_and_capability_denied() {
    let _guard = WASM_ENV_LOCK.lock().unwrap();
    set_worker_env();
    // 模块：(func (export "run") (param i32) (result i32) (loop br_if 0 (i32.const 1))) -- 以 wat 字节在测试内编译。
    let wat = r#"(module (func (export "run") (param i32) (result i32) (local $acc i32) (local $n i32) (local.set $n (local.get 0)) (block $done (loop $l (br_if $done (i32.eqz (local.get $n))) (local.set $acc (i32.add (local.get $acc) (i32.const 1))) (local.set $n (i32.sub (local.get $n) (i32.const 1))) (br $l))) (local.get $acc)))"#;
    let bytes = wat::parse_str(wat).expect("wat");
    let dir = std::env::temp_dir().join("openfic-p5-wasm-test");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("plugin.wasm"), &bytes).expect("write wasm");
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 64 * 1024 * 1024,
        fuel: 100,
        max_concurrent: 4,
    };
    let mut s = spec_with(EntryKind::Wasm, limits);
    s.capabilities = vec!["storage".to_string()];
    let mut sb = WasmSandbox::new(s.clone(), dir.clone()).expect("new wasm");
    // 未声明能力先于 fuel 被拒。
    let denied = sb.invoke("secrets", json!({"value": 1})).unwrap_err();
    assert_eq!(denied.code(), "capability_denied");
    // 已声明能力 + 极小 fuel 应在执行中终止（Io 包装的 fuel 错误）。
    let err = sb.invoke("storage", json!({"value": 200})).unwrap_err();
    assert!(
        matches!(err, SandboxError::QuotaExceeded(_)),
        "fuel err expected quota_exceeded, got {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wasm_echo_ok_with_enough_fuel() {
    let _guard = WASM_ENV_LOCK.lock().unwrap();
    set_worker_env();
    let wat = r#"(module (func (export "run") (param i32) (result i32) local.get 0))"#;
    let bytes = wat::parse_str(wat).expect("wat");
    let dir = std::env::temp_dir().join("openfic-p5-wasm-echo");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("plugin.wasm"), &bytes).expect("write wasm");
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 64 * 1024 * 1024,
        fuel: 10_000_000,
        max_concurrent: 4,
    };
    let s = spec_with(EntryKind::Wasm, limits);
    let mut sb = WasmSandbox::new(s, dir.clone()).expect("new wasm");
    let out = sb.invoke("storage", json!({"value": 41})).expect("echo");
    assert_eq!(out["value"], json!(41));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wasm_worker_missing_reports_deploy_error() {
    let _guard = WASM_ENV_LOCK.lock().unwrap();
    std::env::set_var(
        "OPENFIC_WASM_WORKER",
        "openfic-wasm-worker-does-not-exist-openfic",
    );
    let wat = r#"(module (func (export "run") (param i32) (result i32) local.get 0))"#;
    let bytes = wat::parse_str(wat).expect("wat");
    let dir = std::env::temp_dir().join("openfic-p5-wasm-missing");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("plugin.wasm"), &bytes).expect("write wasm");
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 64 * 1024 * 1024,
        fuel: 10_000_000,
        max_concurrent: 4,
    };
    let s = spec_with(EntryKind::Wasm, limits);
    let mut sb = WasmSandbox::new(s, dir.clone()).expect("new wasm");
    let err = sb.invoke("storage", json!({"value": 1})).unwrap_err();
    assert_eq!(err.code(), "wasm_worker_missing", "err={err}");
    let _ = std::fs::remove_dir_all(&dir);
    set_worker_env();
}

#[test]
fn unknown_capability_and_escape_rejected() {
    let mut s = spec_with(EntryKind::Python, ResourceLimits::default());
    s.capabilities = vec!["evil.cap".to_string()];
    assert_eq!(
        openfic_sandbox::validate_manifest(&s).unwrap_err().code(),
        "unknown_capability"
    );
    let mut s2 = spec_with(EntryKind::Python, ResourceLimits::default());
    s2.resources = vec!["../outside".to_string()];
    assert_eq!(
        openfic_sandbox::validate_manifest(&s2).unwrap_err().code(),
        "path_escape_denied"
    );
}
#[test]
fn wasm_memory_limit_terminated() {
    let _guard = WASM_ENV_LOCK.lock().unwrap();
    set_worker_env();
    // 模块声明 1 页内存并在 run 中增长到 8 页；上限设 70000 字节（<9 页）必在增长时被 limiter 终止。
    let wat = r#"(module (memory (export "mem") 1 20) (func (export "run") (param i32) (result i32) (memory.grow (i32.const 8)) drop (i32.const 7)))"#;
    let bytes = wat::parse_str(wat).expect("wat");
    let dir = std::env::temp_dir().join("openfic-p5-wasm-mem");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("plugin.wasm"), &bytes).expect("write wasm");
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 70_000,
        fuel: 50_000_000,
        max_concurrent: 4,
    };
    let s = spec_with(EntryKind::Wasm, limits);
    let mut sb = WasmSandbox::new(s, dir.clone()).expect("new wasm");
    let err = sb.invoke("storage", json!({"value": 1})).unwrap_err();
    assert!(
        matches!(err, SandboxError::QuotaExceeded(_)),
        "memory err expected quota_exceeded, got {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn wasm_two_invokes_same_instance() {
    let _guard = WASM_ENV_LOCK.lock().unwrap();
    set_worker_env();
    let wat = r#"(module (func (export "run") (param i32) (result i32) local.get 0))"#;
    let bytes = wat::parse_str(wat).expect("wat");
    let dir = std::env::temp_dir().join("openfic-p5-wasm-twice");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("plugin.wasm"), &bytes).expect("write wasm");
    let limits = ResourceLimits {
        timeout_seconds: 10,
        memory_bytes: 64 * 1024 * 1024,
        fuel: 10_000_000,
        max_concurrent: 4,
    };
    let s = spec_with(EntryKind::Wasm, limits);
    let mut sb = WasmSandbox::new(s, dir.clone()).expect("new wasm");
    let a = sb.invoke("storage", json!({"value": 1})).expect("first");
    let b = sb
        .invoke("storage", json!({"value": 2}))
        .expect("second must reuse Running state");
    assert_eq!(a["value"], json!(1));
    assert_eq!(b["value"], json!(2));
    let _ = std::fs::remove_dir_all(&dir);
}
