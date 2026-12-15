//! OpenFic 分块的 PyO3 进程内扩展（abi3，基线 CPython 3.9）。
//!
//! 仅依赖 openfic-chunking 纯函数实现；GIL 释放后无 Python 对象访问，可降低 IPC 开销。

use pyo3::prelude::*;
use pyo3::types::PyDict;

use openfic_chunking::{split_text, ChunkerConfig};

/// 与 Python RecursiveCharacterChunker.split_text 逐块等价。
fn chunk_split_impl(text: &str, chunk_size: usize, chunk_overlap: usize) -> (Vec<String>, String) {
    let outcome = split_text(
        text,
        ChunkerConfig {
            chunk_size,
            chunk_overlap,
        },
    );
    (outcome.chunks, outcome.separator)
}

#[pyfunction]
fn chunk_split<'py>(
    py: Python<'py>,
    text: &str,
    chunk_size: usize,
    chunk_overlap: usize,
) -> PyResult<Bound<'py, PyDict>> {
    let (chunks, separator) =
        py.allow_threads(|| chunk_split_impl(text, chunk_size, chunk_overlap));
    let result = PyDict::new(py);
    result.set_item("chunks", chunks)?;
    result.set_item("separator", separator)?;
    Ok(result)
}

#[pymodule]
fn openfic_chunking_pyo3(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(chunk_split, m)?)?;
    Ok(())
}
