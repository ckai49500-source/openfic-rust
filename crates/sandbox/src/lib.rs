//! OpenFic 插件沙箱（Phase 5）：manifest 校验、统一状态机、能力/配额拦截与审计。
//!
//! 兼容口径：旧 manifest 的字符串 `entry`、`resources`（公开资源根）、`capabilities`、
//! `network_hosts` 语义不变；新增可选字段 `entry.kind`（缺省 python）与顶层 `resource_limits`。
//! process 以独立子进程 + stdio 帧协议运行，超时/超内存强制 kill、超并发拒绝；
//! wasm 以 wasmtime 实例 + fuel/内存上限运行。不给 WASI 文件/网络权限，能力只经宿主回调。

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const KNOWN_CAPABILITIES: &[&str] = &[
    "credentials.read",
    "storage",
    "secrets",
    "network",
    "events",
    "ui",
    "ui.overlay",
    "editor.read",
    "editor.write",
    "selection.read",
    "agent.tools",
    "agent.hooks",
    "agent.graph",
    "agent.models",
    "agent.invoke",
    "files",
    "timers",
    "projects.read",
    "projects.write",
    "chapters.read",
    "chapters.write",
    "volumes.read",
    "volumes.write",
    "characters.read",
    "characters.write",
    "relationships.read",
    "relationships.write",
    "notes.read",
    "notes.write",
    "worldbooks.read",
    "worldbooks.write",
    "rules.read",
    "rules.write",
    "skills.read",
    "skills.write",
    "agents.read",
    "agents.write",
    "sessions.read",
    "sessions.write",
    "tasks.read",
    "tasks.write",
    "summaries.read",
    "summaries.write",
    "retrieval.read",
    "retrieval.write",
    "revisions.read",
    "revisions.write",
    "models.read",
    "models.write",
    "settings.read",
    "settings.write",
    "exports.read",
    "exports.write",
    "imports.read",
    "imports.write",
    "background.read",
    "background.write",
    "providers.read",
    "providers.write",
    "prompts.read",
    "prompts.write",
    "memories.read",
    "memories.write",
    "dashboard.read",
    "dashboard.write",
    "audit.read",
    "audit.write",
    "tunnels.read",
    "tunnels.write",
];

#[derive(Debug, Error, PartialEq)]
pub enum SandboxError {
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    #[error("unknown entry kind: {0}")]
    UnknownEntryKind(String),
    #[error("unknown capability: {0}")]
    UnknownCapability(String),
    #[error("capability denied: {0}")]
    CapabilityDenied(String),
    #[error("network denied: {0}")]
    NetworkDenied(String),
    #[error("path escape denied: {0}")]
    PathEscapeDenied(String),
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("plugin not running: {0}")]
    NotRunning(String),
    #[error("plugin crashed: {0}")]
    Crashed(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("io: {0}")]
    Io(String),
    #[error("wasm worker missing: {0}")]
    WasmWorkerMissing(String),
}

impl SandboxError {
    pub fn code(&self) -> &'static str {
        match self {
            SandboxError::InvalidManifest(_) => "invalid_manifest",
            SandboxError::UnknownEntryKind(_) => "unknown_entry_kind",
            SandboxError::UnknownCapability(_) => "unknown_capability",
            SandboxError::CapabilityDenied(_) => "capability_denied",
            SandboxError::NetworkDenied(_) => "network_denied",
            SandboxError::PathEscapeDenied(_) => "path_escape_denied",
            SandboxError::QuotaExceeded(_) => "quota_exceeded",
            SandboxError::NotRunning(_) => "not_running",
            SandboxError::Crashed(_) => "crashed",
            SandboxError::InvalidState(_) => "invalid_state",
            SandboxError::Io(_) => "internal_error",
            SandboxError::WasmWorkerMissing(_) => "wasm_worker_missing",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    #[serde(rename = "python")]
    #[default]
    Python,
    #[serde(rename = "process")]
    Process,
    #[serde(rename = "wasm")]
    Wasm,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntrySpec {
    #[serde(default)]
    pub kind: EntryKind,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceLimits {
    #[serde(default)]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub fuel: u64,
    #[serde(default)]
    pub max_concurrent: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            timeout_seconds: 30,
            memory_bytes: 256 * 1024 * 1024,
            fuel: 10_000_000,
            max_concurrent: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSpec {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    #[serde(default)]
    pub entry: EntryValue,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub network_hosts: Vec<String>,
    #[serde(default)]
    pub resource_limits: Option<ResourceLimits>,
}

fn default_api_version() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EntryValue {
    Text(String),
    Spec(EntrySpec),
    #[default]
    None,
}

impl EntryValue {
    pub fn kind(&self) -> EntryKind {
        match self {
            EntryValue::Spec(spec) => spec.kind.clone(),
            _ => EntryKind::Python,
        }
    }
    pub fn path(&self) -> String {
        match self {
            EntryValue::Text(text) => text.clone(),
            EntryValue::Spec(spec) => spec.path.clone(),
            EntryValue::None => String::new(),
        }
    }
    pub fn command(&self) -> Vec<String> {
        match self {
            EntryValue::Spec(spec) => spec.command.clone(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginState {
    #[serde(rename = "installed")]
    Installed,
    #[serde(rename = "validated")]
    Validated,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "disabled")]
    Disabled,
    #[serde(rename = "crashed")]
    Crashed,
    #[serde(rename = "quarantined")]
    Quarantined,
}

impl PluginState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PluginState::Installed => "installed",
            PluginState::Validated => "validated",
            PluginState::Running => "running",
            PluginState::Disabled => "disabled",
            PluginState::Crashed => "crashed",
            PluginState::Quarantined => "quarantined",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    pub plugin_id: String,
    pub action: String,
    pub capability: String,
    pub result: String,
    pub elapsed_ms: f64,
    pub quota_used: usize,
}

pub fn safe_relative_path(raw: &str) -> Result<PathBuf, SandboxError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(SandboxError::PathEscapeDenied("empty path".to_string()));
    }
    let path = Path::new(text);
    if path.is_absolute() {
        return Err(SandboxError::PathEscapeDenied(format!(
            "absolute path denied: {text}"
        )));
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(SandboxError::PathEscapeDenied(format!(
                    "path escape denied: {text}"
                )))
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(SandboxError::PathEscapeDenied(format!(
            "path escape denied: {text}"
        )));
    }
    Ok(out)
}

pub fn ensure_within(base: &Path, candidate: &Path) -> Result<PathBuf, SandboxError> {
    let base = base
        .canonicalize()
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    let joined = base.join(candidate);
    let full = joined
        .canonicalize()
        .or_else(|_| -> Result<PathBuf, SandboxError> {
            // 目标尚不存在时逐级向上找最近存在的祖先再拼接剩余段。
            let mut cur = joined.clone();
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            loop {
                if cur.exists() {
                    break;
                }
                match cur.file_name() {
                    Some(name) => {
                        tail.push(name.to_os_string());
                        cur.pop();
                    }
                    None => {
                        return Err(SandboxError::PathEscapeDenied(
                            "path escape denied".to_string(),
                        ))
                    }
                }
            }
            let mut resolved = cur
                .canonicalize()
                .map_err(|e| SandboxError::Io(e.to_string()))?;
            for seg in tail.iter().rev() {
                resolved.push(seg);
            }
            Ok(resolved)
        })?;
    if full.starts_with(&base) {
        Ok(full)
    } else {
        Err(SandboxError::PathEscapeDenied(format!(
            "path escape denied: {}",
            candidate.display()
        )))
    }
}

pub fn validate_manifest(spec: &ManifestSpec) -> Result<ResourceLimits, SandboxError> {
    if spec.id.trim().is_empty()
        || spec.id.len() > 64
        || !spec
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(SandboxError::InvalidManifest(format!(
            "invalid plugin id: {}",
            spec.id
        )));
    }
    if spec.api_version != 1 {
        return Err(SandboxError::InvalidManifest(format!(
            "unsupported api_version: {}",
            spec.api_version
        )));
    }
    let known: HashSet<&str> = KNOWN_CAPABILITIES.iter().copied().collect();
    for cap in &spec.capabilities {
        if !known.contains(cap.as_str()) {
            return Err(SandboxError::UnknownCapability(cap.clone()));
        }
    }
    for host in &spec.network_hosts {
        if host.is_empty()
            || host.contains('/')
            || host.contains(':')
            || host.contains(char::is_whitespace)
        {
            return Err(SandboxError::InvalidManifest(format!(
                "invalid network host: {host}"
            )));
        }
    }
    for root in &spec.resources {
        safe_relative_path(root)?;
    }
    if !spec.entry.path().is_empty() {
        safe_relative_path(&spec.entry.path())?;
    }
    if let EntryValue::Spec(s) = &spec.entry {
        for arg in &s.command {
            if arg.trim().is_empty() {
                return Err(SandboxError::InvalidManifest(
                    "empty command argument".to_string(),
                ));
            }
        }
        if s.kind == EntryKind::Process && s.command.is_empty() && s.path.is_empty() {
            return Err(SandboxError::InvalidManifest(
                "process entry requires command or path".to_string(),
            ));
        }
        if s.kind == EntryKind::Wasm && s.path.is_empty() {
            return Err(SandboxError::InvalidManifest(
                "wasm entry requires path".to_string(),
            ));
        }
    }
    let limits = spec.resource_limits.clone().unwrap_or_default();
    if limits.timeout_seconds > 3600
        || limits.memory_bytes > 4 * 1024 * 1024 * 1024
        || limits.max_concurrent > 64
    {
        return Err(SandboxError::InvalidManifest(
            "resource_limits out of bounds".to_string(),
        ));
    }
    Ok(limits)
}

pub struct PluginRuntime {
    pub spec: ManifestSpec,
    pub limits: ResourceLimits,
    pub state: PluginState,
    pub restarts: usize,
    pub in_flight: usize,
    pub audit: Vec<AuditRecord>,
}

impl PluginRuntime {
    pub fn new(spec: ManifestSpec) -> Result<Self, SandboxError> {
        let limits = validate_manifest(&spec)?;
        Ok(Self {
            spec,
            limits,
            state: PluginState::Installed,
            restarts: 0,
            in_flight: 0,
            audit: Vec::new(),
        })
    }
    pub fn validate(&mut self) -> Result<(), SandboxError> {
        if self.state == PluginState::Disabled || self.state == PluginState::Crashed {
            self.state = PluginState::Installed;
        }
        if self.state != PluginState::Installed && self.state != PluginState::Validated {
            return Err(SandboxError::InvalidState(format!(
                "cannot validate from {}",
                self.state.as_str()
            )));
        }
        self.state = PluginState::Validated;
        Ok(())
    }
    pub fn check_capability(&self, capability: &str) -> Result<(), SandboxError> {
        if self.spec.capabilities.iter().any(|c| c == capability) {
            Ok(())
        } else {
            Err(SandboxError::CapabilityDenied(capability.to_string()))
        }
    }
    pub fn check_network(&self, host: &str) -> Result<(), SandboxError> {
        let has_network = self.spec.capabilities.iter().any(|c| c == "network");
        let allowed = self
            .spec
            .network_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(host));
        if has_network && allowed {
            Ok(())
        } else {
            Err(SandboxError::NetworkDenied(host.to_string()))
        }
    }
    pub fn check_path(&self, base: &Path, raw: &str) -> Result<PathBuf, SandboxError> {
        let rel = safe_relative_path(raw)?;
        ensure_within(base, &rel)
    }
    pub fn begin_call(&mut self, capability: &str) -> Result<(), SandboxError> {
        if self.state != PluginState::Running {
            return Err(SandboxError::NotRunning(self.spec.id.clone()));
        }
        self.check_capability(capability)?;
        if self.in_flight >= self.limits.max_concurrent.max(1) {
            return Err(SandboxError::QuotaExceeded(format!(
                "concurrency {} >= {}",
                self.in_flight, self.limits.max_concurrent
            )));
        }
        self.in_flight += 1;
        Ok(())
    }
    pub fn end_call(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }
    pub fn record_audit(&mut self, action: &str, capability: &str, result: &str, elapsed_ms: f64) {
        self.audit.push(AuditRecord {
            plugin_id: self.spec.id.clone(),
            action: action.to_string(),
            capability: capability.to_string(),
            result: result.to_string(),
            elapsed_ms,
            quota_used: self.in_flight,
        });
        if self.audit.len() > 200 {
            let drop = self.audit.len() - 200;
            self.audit.drain(0..drop);
        }
    }
    pub fn mark_crashed(&mut self) {
        self.state = PluginState::Crashed;
        self.restarts += 1;
        self.in_flight = 0;
    }
    pub fn quarantine(&mut self) {
        self.state = PluginState::Quarantined;
        self.in_flight = 0;
    }
    pub fn disable(&mut self) {
        self.state = PluginState::Disabled;
        self.in_flight = 0;
    }
}

fn write_frame<W: Write>(w: &mut W, value: &serde_json::Value) -> Result<(), SandboxError> {
    let payload = serde_json::to_vec(value).map_err(|e| SandboxError::Io(e.to_string()))?;
    if payload.len() > 16 * 1024 * 1024 {
        return Err(SandboxError::QuotaExceeded("frame too large".to_string()));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    w.write_all(&payload)
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    w.flush().map_err(|e| SandboxError::Io(e.to_string()))?;
    Ok(())
}

fn read_frame<R: Read>(r: &mut R) -> Result<serde_json::Value, SandboxError> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header)
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    let len = u32::from_be_bytes(header) as usize;
    if len > 16 * 1024 * 1024 {
        return Err(SandboxError::QuotaExceeded("frame too large".to_string()));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    serde_json::from_slice(&buf).map_err(|e| SandboxError::Io(e.to_string()))
}

#[cfg(windows)]
fn process_working_set_mb(pid: u32) -> f64 {
    #[repr(C)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_ws: usize,
        ws: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_nonpaged: usize,
        quota_nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut Counters,
            cb: u32,
        ) -> i32;
    }
    unsafe {
        // PROCESS_QUERY_INFORMATION(0x0400) | PROCESS_VM_READ(0x0010)
        let handle = OpenProcess(0x0410, 0, pid);
        if handle.is_null() {
            return 0.0;
        }
        let mut c = Counters {
            cb: std::mem::size_of::<Counters>() as u32,
            page_faults: 0,
            peak_ws: 0,
            ws: 0,
            quota_peak_paged: 0,
            quota_paged: 0,
            quota_peak_nonpaged: 0,
            quota_nonpaged: 0,
            pagefile: 0,
            peak_pagefile: 0,
        };
        let ok = K32GetProcessMemoryInfo(handle, &mut c, c.cb);
        CloseHandle(handle);
        if ok != 0 && c.ws > 0 {
            c.ws as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

#[cfg(unix)]
fn process_working_set_mb(pid: u32) -> f64 {
    // Linux/macOS：读 /proc/<pid>/status 的 VmRSS（kB）；读不到回 0（不误杀）。
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0.0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0);
            return kb / 1024.0;
        }
    }
    0.0
}

#[cfg(not(any(windows, unix)))]
fn process_working_set_mb(_pid: u32) -> f64 {
    0.0
}

type ReaderRx = Arc<Mutex<std::sync::mpsc::Receiver<Result<serde_json::Value, SandboxError>>>>;

pub struct ProcessSandbox {
    runtime: Arc<Mutex<PluginRuntime>>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    reader: Option<std::thread::JoinHandle<()>>,
    rx: Option<ReaderRx>,
    base_dir: PathBuf,
}

use std::process::ChildStdin;

impl ProcessSandbox {
    pub fn new(spec: ManifestSpec, base_dir: PathBuf) -> Result<Self, SandboxError> {
        Ok(Self {
            runtime: Arc::new(Mutex::new(PluginRuntime::new(spec)?)),
            child: None,
            stdin: None,
            reader: None,
            rx: None,
            base_dir,
        })
    }
    pub fn runtime(&self) -> Arc<Mutex<PluginRuntime>> {
        Arc::clone(&self.runtime)
    }
    pub fn start(&mut self) -> Result<(), SandboxError> {
        {
            let mut rt = self.runtime.lock().unwrap();
            if rt.state != PluginState::Running {
                rt.validate()?;
            }
            rt.state = PluginState::Running;
        }
        let (program, args) = {
            let rt = self.runtime.lock().unwrap();
            let cmd = rt.spec.entry.command();
            if !cmd.is_empty() {
                (cmd[0].clone(), cmd[1..].to_vec())
            } else {
                let path = rt.spec.entry.path();
                if path.is_empty() {
                    return Err(SandboxError::InvalidManifest(
                        "process entry requires command".to_string(),
                    ));
                }
                (path, Vec::new())
            }
        };
        let mut command = Command::new(&program);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .current_dir(&self.base_dir);
        match command.spawn() {
            Ok(mut child) => {
                self.stdin = child.stdin.take();
                let mut stdout = child.stdout.take();
                let (tx, rx) = std::sync::mpsc::channel();
                self.rx = Some(Arc::new(Mutex::new(rx)));
                self.reader = Some(std::thread::spawn(move || {
                    while let Some(mut out) = stdout.as_mut() {
                        match read_frame(&mut out) {
                            Ok(v) => {
                                if tx.send(Ok(v)).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                break;
                            }
                        }
                    }
                }));
                self.child = Some(child);
                Ok(())
            }
            Err(e) => {
                let mut rt = self.runtime.lock().unwrap();
                rt.mark_crashed();
                rt.record_audit("start", "", &format!("spawn_failed:{e}"), 0.0);
                Err(SandboxError::Crashed(e.to_string()))
            }
        }
    }
    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }
    pub fn stop(&mut self) {
        self.stdin = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        self.rx = None;
        let mut rt = self.runtime.lock().unwrap();
        rt.disable();
    }
    pub fn invoke(
        &mut self,
        capability: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, SandboxError> {
        let started = Instant::now();
        {
            let mut rt = self.runtime.lock().unwrap();
            if let Err(e) = rt.begin_call(capability) {
                let code = e.code().to_string();
                rt.record_audit(
                    "invoke",
                    capability,
                    &code,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
                return Err(e);
            }
        }
        let result = self.invoke_inner(capability, payload);
        let mut rt = self.runtime.lock().unwrap();
        rt.end_call();
        let code = result
            .as_ref()
            .map(|_| "ok".to_string())
            .unwrap_or_else(|e| e.code().to_string());
        rt.record_audit(
            "invoke",
            capability,
            &code,
            started.elapsed().as_secs_f64() * 1000.0,
        );
        result
    }
    fn invoke_inner(
        &mut self,
        capability: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, SandboxError> {
        if !self.is_alive() {
            let mut rt = self.runtime.lock().unwrap();
            rt.mark_crashed();
            rt.record_audit("invoke", capability, "crashed", 0.0);
            return Err(SandboxError::Crashed("process not running".to_string()));
        }
        let (timeout, mem_limit_mb) = {
            let rt = self.runtime.lock().unwrap();
            (
                Duration::from_secs(rt.limits.timeout_seconds.max(1)),
                rt.limits.memory_bytes as f64 / (1024.0 * 1024.0),
            )
        };
        let pid = self.child.as_ref().map(|c| c.id()).unwrap_or(0);
        let request = serde_json::json!({"method": "plugin.invoke", "params": {"capability": capability, "payload": payload}});
        match self.stdin.as_mut() {
            Some(w) => write_frame(w, &request)?,
            None => return Err(SandboxError::Crashed("stdin closed".to_string())),
        }
        let deadline = Instant::now() + timeout;
        let rx = self
            .rx
            .clone()
            .ok_or_else(|| SandboxError::Crashed("reader missing".to_string()))?;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let ws_pre = process_working_set_mb(pid);
            if mem_limit_mb > 0.0 && ws_pre > mem_limit_mb {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let mut rt = self.runtime.lock().unwrap();
                rt.mark_crashed();
                return Err(SandboxError::QuotaExceeded(format!(
                    "memory {ws_pre:.1}MiB > limit {mem_limit_mb:.1}MiB"
                )));
            }
            if remaining.is_zero() {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let mut rt = self.runtime.lock().unwrap();
                rt.mark_crashed();
                return Err(SandboxError::QuotaExceeded("timeout".to_string()));
            }
            let recv_res = {
                let guard = rx.lock().unwrap();
                guard.recv_timeout(remaining.min(Duration::from_millis(50)))
            };
            match recv_res {
                Ok(Ok(v)) => {
                    let ws_now = process_working_set_mb(pid);
                    if mem_limit_mb > 0.0 && ws_now > mem_limit_mb {
                        if let Some(child) = self.child.as_mut() {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                        let mut rt = self.runtime.lock().unwrap();
                        rt.mark_crashed();
                        return Err(SandboxError::QuotaExceeded(format!(
                            "memory {ws_now:.1}MiB > limit {mem_limit_mb:.1}MiB"
                        )));
                    }
                    return Ok(v);
                }
                Ok(Err(e)) => {
                    let mut rt = self.runtime.lock().unwrap();
                    rt.mark_crashed();
                    return Err(e);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let mut rt = self.runtime.lock().unwrap();
                    rt.mark_crashed();
                    return Err(SandboxError::Crashed("process pipe closed".to_string()));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            let ws = process_working_set_mb(pid);
            if mem_limit_mb > 0.0 && ws > mem_limit_mb {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let mut rt = self.runtime.lock().unwrap();
                rt.mark_crashed();
                return Err(SandboxError::QuotaExceeded(format!(
                    "memory {ws:.1}MiB > limit {mem_limit_mb:.1}MiB"
                )));
            }
            if !self.is_alive() {
                let mut rt = self.runtime.lock().unwrap();
                rt.mark_crashed();
                return Err(SandboxError::Crashed(
                    "process exited during invoke".to_string(),
                ));
            }
        }
    }
}

impl Drop for ProcessSandbox {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve_wasm_worker() -> String {
    if let Ok(p) = std::env::var("OPENFIC_WASM_WORKER") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("openfic-wasm-worker.exe");
            if cand.exists() {
                return cand.to_string_lossy().to_string();
            }
            let cand = dir.join("openfic-wasm-worker");
            if cand.exists() {
                return cand.to_string_lossy().to_string();
            }
        }
    }
    "openfic-wasm-worker".to_string()
}

pub struct WasmSandbox {
    runtime: Arc<Mutex<PluginRuntime>>,
    module_bytes: Vec<u8>,
    #[allow(dead_code)]
    base_dir: PathBuf,
}

impl WasmSandbox {
    pub fn new(spec: ManifestSpec, base_dir: PathBuf) -> Result<Self, SandboxError> {
        let runtime = PluginRuntime::new(spec)?;
        let bytes = std::fs::read(base_dir.join(safe_relative_path(&runtime.spec.entry.path())?))
            .map_err(|e| SandboxError::Io(e.to_string()))?;
        Ok(Self {
            runtime: Arc::new(Mutex::new(runtime)),
            module_bytes: bytes,
            base_dir,
        })
    }
    pub fn runtime(&self) -> Arc<Mutex<PluginRuntime>> {
        Arc::clone(&self.runtime)
    }
    pub fn invoke(
        &mut self,
        capability: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, SandboxError> {
        let started = Instant::now();
        {
            let mut rt = self.runtime.lock().unwrap();
            if rt.state == PluginState::Installed || rt.state == PluginState::Validated {
                rt.check_capability(capability)?;
                rt.validate()?;
                rt.state = PluginState::Running;
            }
            if let Err(e) = rt.begin_call(capability) {
                let code = e.code().to_string();
                rt.record_audit("invoke", capability, &code, 0.0);
                return Err(e);
            }
        }
        let result = self.invoke_subprocess(capability, &payload);
        let mut rt = self.runtime.lock().unwrap();
        rt.end_call();
        let code = result
            .as_ref()
            .map(|_| "ok".to_string())
            .unwrap_or_else(|e| e.code().to_string());
        rt.record_audit(
            "invoke",
            capability,
            &code,
            started.elapsed().as_secs_f64() * 1000.0,
        );
        result
    }
    fn invoke_subprocess(
        &mut self,
        capability: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, SandboxError> {
        let worker = resolve_wasm_worker();
        let limits = { self.runtime.lock().unwrap().limits.clone() };
        let req = serde_json::json!({
            "capability": capability, "payload": payload, "limits": serde_json::to_value(&limits).unwrap_or(serde_json::Value::Null),
            "module_base64": encode_base64(&self.module_bytes),
        });
        let mut child = Command::new(&worker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SandboxError::WasmWorkerMissing(format!("spawn wasm worker {worker} failed (deploy openfic-wasm-worker next to sidecar or set OPENFIC_WASM_WORKER): {e}")))?;
        let pid = child.id();
        {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| SandboxError::Crashed("worker stdin closed".to_string()))?;
            write_frame(&mut stdin, &req)?;
        }
        let timeout = Duration::from_secs(limits.timeout_seconds.max(1));
        let deadline = Instant::now() + timeout;
        let mem_limit_mb = limits.memory_bytes as f64 / (1024.0 * 1024.0);
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| SandboxError::Crashed("worker stdout closed".to_string()))?;
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let r = read_frame(&mut stdout);
            let _ = tx.send(r);
        });
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(SandboxError::QuotaExceeded("wasm timeout".to_string()));
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(Ok(frame)) => {
                    let _ = child.wait();
                    let _ = reader.join();
                    let ws = process_working_set_mb(pid);
                    if mem_limit_mb > 0.0 && ws > mem_limit_mb {
                        return Err(SandboxError::QuotaExceeded(format!(
                            "memory {ws:.1}MiB > limit {mem_limit_mb:.1}MiB"
                        )));
                    }
                    if frame.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                        return Ok(frame
                            .get("result")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null));
                    }
                    let code = frame.get("code").and_then(|v| v.as_str()).unwrap_or("io");
                    let msg = frame
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("wasm worker error")
                        .to_string();
                    return Err(match code {
                        "quota_exceeded" => SandboxError::QuotaExceeded(msg),
                        _ => SandboxError::Io(msg),
                    });
                }
                Ok(Err(e)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(SandboxError::QuotaExceeded(format!(
                        "wasm worker died: {e}"
                    )));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = reader.join();
                    return Err(SandboxError::QuotaExceeded(
                        "wasm worker pipe closed".to_string(),
                    ));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            let ws = process_working_set_mb(pid);
            if mem_limit_mb > 0.0 && ws > mem_limit_mb {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(SandboxError::QuotaExceeded(format!(
                    "memory {ws:.1}MiB > limit {mem_limit_mb:.1}MiB"
                )));
            }
            if matches!(child.try_wait(), Ok(Some(_))) {
                let _ = reader.join();
                return Err(SandboxError::QuotaExceeded(
                    "wasm worker exited without result (trap)".to_string(),
                ));
            }
        }
    }
}

pub fn run_wasm_once(
    module_bytes: &[u8],
    limits: &ResourceLimits,
    capability: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, SandboxError> {
    use wasmtime::{Config, Engine, Linker, Module, Store, StoreLimits};
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).map_err(|e| SandboxError::Io(e.to_string()))?;
    let module = Module::new(&engine, module_bytes)
        .map_err(|e| SandboxError::Io(format!("invalid module: {e}")))?;
    struct StoreData {
        limits: StoreLimits,
    }
    let mut store = Store::new(
        &engine,
        StoreData {
            limits: wasmtime::StoreLimitsBuilder::new()
                .memory_size(limits.memory_bytes.max(1024) as usize)
                .trap_on_grow_failure(true)
                .build(),
        },
    );
    store
        .set_fuel(limits.fuel.max(1))
        .map_err(|e| SandboxError::Io(e.to_string()))?;
    store.limiter(|data| &mut data.limits as &mut dyn wasmtime::ResourceLimiter);
    let linker = Linker::new(&engine);
    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(wasm_err_to_sandbox)?;
    if let Ok(func) = instance.get_typed_func::<i32, i32>(&mut store, "run") {
        let input = payload.get("value").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let out = func.call(&mut store, input).map_err(wasm_err_to_sandbox)?;
        return Ok(serde_json::json!({"ok": true, "capability": capability, "value": out}));
    }
    Ok(serde_json::json!({"ok": true, "capability": capability}))
}

fn wasm_err_to_sandbox(e: wasmtime::Error) -> SandboxError {
    // wasmtime 36 的调用错误是 anyhow 链：顶层只有 backtrace 上下文，
    // fuel 耗尽的真实原因是 Trap::OutOfFuel（"all fuel consumed…"），
    // 内存超限是 StoreLimits 的 bail（"forcing trap when growing memory…"）。
    // 沿链匹配类型与关键词，命中配额类才归 QuotaExceeded，其余仍是 Io。
    let chain: Vec<String> = e.chain().map(|c| c.to_string()).collect();
    let joined = chain.join(": ");
    let is_quota = e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::OutOfFuel)
        || joined.contains("all fuel consumed")
        || joined.contains("forcing trap when growing memory")
        || joined.contains("resource limit")
        || joined.contains("exceeds the maximum")
        || joined.contains("allocation size too large");
    if is_quota {
        SandboxError::QuotaExceeded(format!("wasm quota: {joined}"))
    } else {
        SandboxError::Io(joined)
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        for i in 0..4 {
            if (i == 3 && chunk.len() < 3) || (i == 2 && chunk.len() < 2) {
                out.push('=');
            } else {
                out.push(ALPHABET[((n >> (18 - i * 6)) & 63) as usize] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: EntryKind) -> ManifestSpec {
        ManifestSpec {
            id: "demo-plugin".to_string(),
            name: "Demo".to_string(),
            version: "1.0.0".to_string(),
            api_version: 1,
            entry: match kind {
                EntryKind::Python => EntryValue::Text("main.py".to_string()),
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
            },
            resources: vec!["panel".to_string()],
            capabilities: vec!["storage".to_string(), "network".to_string()],
            network_hosts: vec!["example.com".to_string()],
            resource_limits: Some(ResourceLimits {
                timeout_seconds: 5,
                memory_bytes: 64 * 1024 * 1024,
                fuel: 1000,
                max_concurrent: 1,
            }),
        }
    }

    #[test]
    fn validate_old_manifest_defaults_python() {
        let json = r#"{"id":"legacy-plugin","name":"Legacy","version":"1.0.0","api_version":1,"entry":"main.py","resources":["panel"],"capabilities":["storage"]}"#;
        let parsed: ManifestSpec = serde_json::from_str(json).expect("parse");
        assert_eq!(parsed.entry.kind(), EntryKind::Python);
        validate_manifest(&parsed).expect("validate");
    }

    #[test]
    fn validate_rejects_unknown_capability_and_bad_path() {
        let mut s = spec(EntryKind::Python);
        s.capabilities.push("evil.cap".to_string());
        assert_eq!(
            validate_manifest(&s).unwrap_err().code(),
            "unknown_capability"
        );
        let mut s2 = spec(EntryKind::Python);
        s2.resources = vec!["../outside".to_string()];
        assert_eq!(
            validate_manifest(&s2).unwrap_err().code(),
            "path_escape_denied"
        );
    }

    #[test]
    fn capability_and_network_denied() {
        let mut rt = PluginRuntime::new(spec(EntryKind::Python)).unwrap();
        rt.validate().unwrap();
        assert!(rt.check_capability("secrets").is_err());
        assert!(rt.check_network("evil.example").is_err());
        assert!(rt.check_network("example.com").is_ok());
    }

    #[test]
    fn concurrency_quota() {
        let mut rt = PluginRuntime::new(spec(EntryKind::Wasm)).unwrap();
        rt.validate().unwrap();
        rt.state = PluginState::Running;
        rt.begin_call("storage").unwrap();
        assert_eq!(
            rt.begin_call("storage").unwrap_err().code(),
            "quota_exceeded"
        );
    }
}
