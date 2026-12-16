//! WASM 一次性执行子进程（Phase 5 隔离层）：读 stdin 一帧，跑 wasmtime 后回结果帧即退出。
//! trap 的 non-unwinding panic 只中止本子进程；宿主把无回包视为 quota_exceeded。
use openfic_sandbox::run_wasm_once;
use openfic_sandbox::ResourceLimits;
use std::io::{Read, Write};

fn main() {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut header = [0u8; 4];
    if input.read_exact(&mut header).is_err() {
        return;
    }
    let len = u32::from_be_bytes(header) as usize;
    let mut buf = vec![0u8; len];
    if input.read_exact(&mut buf).is_err() {
        return;
    }
    let req: serde_json::Value = match serde_json::from_slice(&buf) {
        Ok(v) => v,
        Err(_) => return,
    };
    let limits_json = req
        .get("limits")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let limits: ResourceLimits = serde_json::from_value(limits_json).unwrap_or_default();
    let module_b64 = req
        .get("module_base64")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let module_bytes = decode_b64(module_b64);
    let capability = req.get("capability").and_then(|v| v.as_str()).unwrap_or("");
    let payload = req
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let result = run_wasm_once(&module_bytes, &limits, capability, &payload);
    let out = match result {
        Ok(v) => serde_json::json!({"ok": true, "result": v}),
        Err(e) => serde_json::json!({"ok": false, "code": e.code(), "message": e.to_string()}),
    };
    let body = serde_json::to_vec(&out).unwrap_or_default();
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(&(body.len() as u32).to_be_bytes());
    let _ = lock.write_all(&body);
    let _ = lock.flush();
}

fn decode_b64(s: &str) -> Vec<u8> {
    // 模块字节经 JSON 字符串传输；使用 sandbox 内置的简易解码（标准字符集）。
    // 注：生产路径应由宿主写临时文件，本替身只服务测试与隔离执行。
    let mut table = [255u8; 256];
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for (i, &c) in alphabet.iter().enumerate() {
        table[c as usize] = i as u8;
    }
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' {
            break;
        }
        let v = table[c as usize];
        if v == 255 {
            continue;
        }
        acc = (acc << 6) | v as u32;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    out
}

fn encode_b64(bytes: &[u8]) -> String {
    let _ = bytes;
    String::new()
}

#[allow(dead_code)]
fn _unused() {
    let _ = encode_b64(&[]);
}
