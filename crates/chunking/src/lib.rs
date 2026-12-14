//! OpenFic 分块的 Rust 移植 —— P1-1 骨架。
//!
//! 目标：与 Python `RecursiveCharacterChunker` 逐块等价
//! （细则见 `docs/phase1-chunking-ipc.md` 第 2 节）。
//!
//! 当前阶段只提供 API 骨架与黄金语料工具；算法实现在 P1-3，
//! 黄金等价测试在此之前标记为 `#[ignore]`。

pub mod fixtures;

/// 分块配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkerConfig {
    pub chunk_size: usize,
    pub chunk_overlap: usize,
}

/// 分块结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitOutcome {
    /// 切分出的块，顺序与内容必须与 Python 实现一致。
    pub chunks: Vec<String>,
    /// 实际使用的段落分隔符：`"\n\n"` 或 `"\n"`。
    pub separator: String,
}

/// 段落分隔符探测：文本含空行时用 `"\n\n"`，否则用 `"\n"`。
pub fn detect_paragraph_sep(text: &str) -> &'static str {
    if text.contains("\n\n") {
        "\n\n"
    } else {
        "\n"
    }
}

/// 与 Python `len()` 一致的码点计数（禁止按字节计数）。
pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// 分块主入口。
///
/// # Panics
/// P1-3 实现前调用会 panic；黄金等价测试在实现完成前保持 `#[ignore]`。
pub fn split_text(_text: &str, _config: ChunkerConfig) -> SplitOutcome {
    unimplemented!("P1-3：实现与 Python RecursiveCharacterChunker 逐块等价的分块")
}
