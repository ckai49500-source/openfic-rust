//! OpenFic 分块的 Rust 移植 —— P1-1 骨架。
//!
//! 目标：与 Python `RecursiveCharacterChunker` 逐块等价
//! （细则见 `docs/phase1-chunking-ipc.md` 第 2 节）。
//!
//! 算法实现与 Python 逐块等价（P1-3），黄金语料校验见 crates/chunking/tests/golden.rs。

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

/// 分块主入口：与 Python RecursiveCharacterChunker.split_text 逐块等价。
///
/// separator 按原始输入探测，与 tools/export_fixtures.py 的导出口径一致
/// （见 tests/golden.rs 的说明）；内部段落切分则用 strip 后文本探测的
/// 分隔符，两者仅当双换行恰好位于首尾被 strip 掉时不同。
pub fn split_text(text: &str, config: ChunkerConfig) -> SplitOutcome {
    let separator = detect_paragraph_sep(text).to_string();

    // 与 Python __init__ 的配置钳制一致。
    let chunk_size = config.chunk_size.max(1);
    let chunk_overlap = config.chunk_overlap.min(chunk_size - 1);

    let normalized = py_trim(text);
    if normalized.is_empty() {
        return SplitOutcome {
            chunks: Vec::new(),
            separator,
        };
    }
    if char_len(normalized) <= chunk_size {
        return SplitOutcome {
            chunks: vec![normalized.to_string()],
            separator,
        };
    }

    let sep = detect_paragraph_sep(normalized);
    let sep_len = char_len(sep);
    let mut chunks: Vec<String> = Vec::new();
    let mut buffer = String::new();
    let mut buffer_len = 0usize;
    for (paragraph, paragraph_len) in split_paragraphs(normalized, sep) {
        if paragraph_len <= chunk_size {
            if buffer.is_empty() {
                buffer.push_str(paragraph);
                buffer_len = paragraph_len;
                continue;
            }
            if buffer_len + sep_len + paragraph_len <= chunk_size {
                buffer.push_str(sep);
                buffer.push_str(paragraph);
                buffer_len += sep_len + paragraph_len;
                continue;
            }
            chunks.push(std::mem::take(&mut buffer));
            // shortcut: overlap 取上一块尾部码点，按码点计数而非字节；仅段落打包路径使用重叠
            let overlap = chunk_overlap.min(buffer_len);
            if overlap > 0 {
                let last = chunks.last().expect("刚压入的非空缓冲块");
                buffer.push_str(tail_chars(last, overlap));
            }
            buffer.push_str(paragraph);
            buffer_len = overlap + paragraph_len;
            continue;
        }
        if !buffer.is_empty() {
            chunks.push(std::mem::take(&mut buffer));
        }
        chunks.extend(split_long_paragraph(paragraph, chunk_size));
    }
    if !buffer.is_empty() {
        chunks.push(buffer);
    }
    chunks.retain(|chunk| !chunk.is_empty());
    SplitOutcome { chunks, separator }
}

const SENTENCE_SEPARATORS: &[char] = &['。', '！', '？', '!', '?', '…', '\n'];

/// Python str.strip() 的空白口径：Rust is_whitespace 之外还包含 U+001C-U+001F。
fn is_python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn py_trim(text: &str) -> &str {
    text.trim_matches(is_python_whitespace)
}

fn split_paragraphs<'a>(text: &'a str, sep: &str) -> Vec<(&'a str, usize)> {
    text.split(sep)
        .map(py_trim)
        .filter(|part| !part.is_empty())
        .map(|part| (part, char_len(part)))
        .collect()
}

fn split_sentences(text: &str) -> Vec<(&str, usize)> {
    let mut sentences = Vec::new();
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if SENTENCE_SEPARATORS.contains(&ch) {
            let end = index + ch.len_utf8();
            push_sentence(&mut sentences, &text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        push_sentence(&mut sentences, &text[start..]);
    }
    sentences
}

fn push_sentence<'a>(sentences: &mut Vec<(&'a str, usize)>, slice: &'a str) {
    if !py_trim(slice).is_empty() {
        sentences.push((slice, char_len(slice)));
    }
}

fn split_long_paragraph(paragraph: &str, chunk_size: usize) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut buffer = String::new();
    let mut buffer_len = 0usize;
    for (sentence, sentence_len) in split_sentences(paragraph) {
        if sentence_len <= chunk_size {
            if buffer.is_empty() {
                buffer.push_str(sentence);
                buffer_len = sentence_len;
                continue;
            }
            if buffer_len + sentence_len <= chunk_size {
                buffer.push_str(sentence);
                buffer_len += sentence_len;
                continue;
            }
            pieces.push(std::mem::take(&mut buffer));
            buffer.push_str(sentence);
            buffer_len = sentence_len;
            continue;
        }
        if !buffer.is_empty() {
            pieces.push(std::mem::take(&mut buffer));
        }
        pieces.extend(hard_split(sentence, chunk_size));
    }
    if !buffer.is_empty() {
        pieces.push(buffer);
    }
    pieces.retain(|piece| !piece.is_empty());
    pieces
}

/// 按码点硬切；chunk_size >= 1（已在 split_text 中钳制）。
fn hard_split(text: &str, chunk_size: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut start_byte = 0;
    let mut count = 0usize;
    for (index, _) in text.char_indices() {
        if count == chunk_size {
            pieces.push(text[start_byte..index].to_string());
            start_byte = index;
            count = 0;
        }
        count += 1;
    }
    if start_byte < text.len() {
        pieces.push(text[start_byte..].to_string());
    }
    pieces
}

/// 取末尾 count 个码点（count > 0）；count 不小于码点数时返回原串。
fn tail_chars(text: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    match text.char_indices().rev().nth(count - 1) {
        Some((byte_index, _)) => &text[byte_index..],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_config_like_python() {
        let outcome = split_text(
            "abc",
            ChunkerConfig {
                chunk_size: 0,
                chunk_overlap: 99,
            },
        );
        assert_eq!(outcome.chunks, vec!["a", "b", "c"]);
    }

    #[test]
    fn separator_uses_raw_input_like_exporter() {
        // 原始输入含双换行，但 strip 后内部按单换行切段；报告值跟导出脚本（原始口径）。
        let outcome = split_text(
            "\n\nabc\ndef\nghi",
            ChunkerConfig {
                chunk_size: 3,
                chunk_overlap: 0,
            },
        );
        assert_eq!(outcome.separator, "\n\n");
        assert_eq!(outcome.chunks, vec!["abc", "def", "ghi"]);
    }

    fn split(text: &str, chunk_size: usize, chunk_overlap: usize) -> Vec<String> {
        split_text(
            text,
            ChunkerConfig {
                chunk_size,
                chunk_overlap,
            },
        )
        .chunks
    }

    #[test]
    fn detects_separator_and_counts_code_points() {
        assert_eq!(detect_paragraph_sep("a\n\nb"), "\n\n");
        assert_eq!(detect_paragraph_sep("a\nb"), "\n");
        assert_eq!(char_len("中文😀"), 3);
        assert_eq!(char_len(""), 0);
    }

    #[test]
    fn empty_or_whitespace_only_returns_no_chunks() {
        assert!(split("", 800, 100).is_empty());
        assert!(split("   \n\n\t\t", 800, 100).is_empty());
    }

    #[test]
    fn short_text_returns_trimmed_single_chunk() {
        let outcome = split_text(
            "  前导空白段落内容  ",
            ChunkerConfig {
                chunk_size: 800,
                chunk_overlap: 100,
            },
        );
        assert_eq!(outcome.chunks, vec!["前导空白段落内容"]);
        assert_eq!(outcome.separator, "\n");
    }

    #[test]
    fn crlf_paragraphs_match_python() {
        assert_eq!(
            split("甲段\r\n乙段\r\n丙段", 40, 0),
            vec!["甲段\r\n乙段\r\n丙段"]
        );
    }

    #[test]
    fn long_paragraph_splits_by_sentence_then_hard_splits() {
        assert_eq!(
            split("短句。第二个句子在这里！第三个？尾巴没有句号", 8, 0),
            vec![
                "短句。",
                "第二个句子在这里",
                "！",
                "第三个？",
                "尾巴没有句号"
            ]
        );
        assert_eq!(
            split("aaaa bbbb cccc dddd", 5, 2),
            vec!["aaaa ", "bbbb ", "cccc ", "dddd"]
        );
    }

    #[test]
    fn overlap_boundary_matches_python() {
        assert_eq!(
            split("段落A内容\n\n段落B内容", 6, 3),
            vec!["段落A内容", "A内容段落B内容"]
        );
        // chunk_overlap 超限时钳制为 chunk_size-1 = 4；上一块仅 3 字，尾部取整块后拼接
        assert_eq!(
            split("段落一\n段落二", 5, 99),
            vec!["段落一", "段落一段落二"]
        );
    }

    #[test]
    fn hard_split_never_breaks_inside_multibyte_characters() {
        assert_eq!(split("😀😀😀😀", 2, 0), vec!["😀😀", "😀😀"]);
        assert_eq!(split("中文测试", 3, 0), vec!["中文测", "试"]);
    }

    #[test]
    fn strips_like_python_including_control_whitespace() {
        // Python str.strip() 视 U+001C..U+001F 为空白，Rust trim() 默认不包含。
        assert_eq!(split("\u{1c}前导\u{1f}", 800, 100), vec!["前导"]);
    }
}
