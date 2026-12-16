//! 黄金语料加载与哈希工具。

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// 期望结果，由 `tools/export_fixtures.py` 从 Python 实现导出。
#[derive(Debug, Clone, Deserialize)]
pub struct ExpectedFixture {
    pub name: String,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    /// 输入文件内容的 SHA-256（十六进制小写）。
    pub input_sha256: String,
    /// 每个分块的 SHA-256（十六进制小写，顺序敏感）。
    pub chunk_sha256: Vec<String>,
    /// Python 侧探测到的段落分隔符。
    pub separator: String,
}

/// 仓库内 `fixtures/` 目录。
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
}

/// 计算字节内容的 SHA-256（十六进制小写）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 读取并解析期望结果 JSON。
pub fn load_expected(path: &Path) -> ExpectedFixture {
    let raw = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("读取期望文件失败 {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("解析期望文件失败 {}: {err}", path.display()))
}

/// 校验是否为十六进制小写 SHA-256。
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
