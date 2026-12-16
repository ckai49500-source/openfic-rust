# -*- coding: utf-8 -*-
"""OpenFic Rust 分块桥接（P1-5）：feature flag + 影子对比 + 异常自动降级。

环境变量：
- OPENFIC_RUST_CHUNKING：off（默认）| shadow | on；未知取值按 off 处理。
- OPENFIC_RUST_CHUNKING_BACKEND：sidecar（默认）| pyo3。pyo3 为进程内扩展后端，
  导入失败时自动回退 sidecar；仅设置 OPENFIC_RUST_PYO3 时同理（兼容旧写法）。
- OPENFIC_RUST_SIDECAR：openfic-sidecar 可执行文件路径（缺省在仓库 target/release、target/debug 查找）。
- OPENFIC_RUST_PYO3：pyo3 扩展模块路径（缺省在 bridge/_pyo3、仓库 target/release、target/debug 查找 openfic_chunking_pyo3*.pyd）。
- OPENFIC_CHUNKING_PY：主仓 Python 分块实现路径（缺省为创作平台主仓默认路径）。
- OPENFIC_RUST_SHADOW_LOG：可选，影子对比/降级事件的 JSONL 日志路径（只记录哈希与计数，不记录原文）。

行为：
- off：只调用 Python 实现，不启动 sidecar，行为与现状一致。
- shadow：Python 结果为准；调用所选 Rust 后端做对比，差异/异常只计数与落日志，不影响返回值，不抛异常。
- on：优先所选 Rust 后端；缺失、启动失败、超时、协议/响应错误时自动降级回 Python，不向上层泄漏异常。
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import threading
from pathlib import Path

from .pyo3_client import Pyo3Client, default_pyo3_module_path
from .asr_shadow import AsrShadowBridge, validate_pcm_base64
from .retrieval_shadow import RetrievalShadowBridge, compare_hits
from .runtime_shadow import RuntimeShadowBridge, RuntimeStdioTransport, SidecarSupervisor
from .plugin_shadow import PluginSandboxBridge
from .sidecar_client import SidecarClient, SidecarError

__all__ = [
    "RustChunkingBridge",
    "SidecarClient",
    "SidecarError",
    "Pyo3Client",
    "default_pyo3_module_path",
    "RetrievalShadowBridge",
    "compare_hits",
    "AsrShadowBridge",
    "validate_pcm_base64",
    "RuntimeShadowBridge",
    "RuntimeStdioTransport",
    "SidecarSupervisor",
    "PluginSandboxBridge",
    "load_python_chunking",
    "default_sidecar_path",
    "DEFAULT_CHUNKING_PY",
]

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
DEFAULT_CHUNKING_PY = r"D:\小说阅读器\创作平台\backend\app\retrieval\internal\indexing\chunking.py"
VALID_MODES = ("off", "shadow", "on")


def default_sidecar_path() -> Path:
    env = os.environ.get("OPENFIC_RUST_SIDECAR")
    if env:
        return Path(env)
    exe = "openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar"
    for profile in ("release", "debug"):
        candidate = REPO_ROOT / "target" / profile / exe
        if candidate.exists():
            return candidate
    return REPO_ROOT / "target" / "debug" / exe


def load_python_chunking(path=None):
    """按文件路径加载主仓 chunking.py（避免触发 app 包重依赖/循环导入）。"""
    target = Path(path or os.environ.get("OPENFIC_CHUNKING_PY") or DEFAULT_CHUNKING_PY)
    if not target.exists():
        raise FileNotFoundError(f"找不到主仓 Python 分块实现: {target}（可用 OPENFIC_CHUNKING_PY 指定）")
    spec = importlib.util.spec_from_file_location("openfic_chunking_py_bridge", target)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"无法加载分块模块: {target}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RustChunkingBridge:
    """分块桥接门面。split_text 返回与 Python RecursiveCharacterChunker.split_text 相同的 list[str]。"""

    def __init__(
        self,
        python_chunking=None,
        mode=None,
        sidecar_path=None,
        timeout: float = 2.0,
        shadow_log_path=None,
        client=None,
        backend=None,
        pyo3_module_path=None,
    ) -> None:
        raw_mode = mode if mode is not None else os.environ.get("OPENFIC_RUST_CHUNKING", "off")
        normalized = str(raw_mode).strip().lower()
        self.mode = normalized if normalized in VALID_MODES else "off"
        raw_backend = backend if backend is not None else os.environ.get("OPENFIC_RUST_CHUNKING_BACKEND", "")
        self.backend = str(raw_backend).strip().lower()
        if self.backend not in ("sidecar", "pyo3"):
            self.backend = "pyo3" if self.backend == "" and os.environ.get("OPENFIC_RUST_PYO3") else "sidecar"
        self._module = python_chunking if python_chunking is not None else load_python_chunking()
        self._chunker_cls = self._module.RecursiveCharacterChunker
        self._sep_detector = getattr(self._module, "_detect_paragraph_sep", None)
        self.timeout = float(timeout)
        self._sidecar_client = None
        self._pyo3_client = None
        self._client = client
        if client is None:
            if self.backend == "pyo3":
                self._pyo3_load_error = None
                try:
                    self._pyo3_client = Pyo3Client(pyo3_module_path or default_pyo3_module_path())
                    self._client = self._pyo3_client
                except Exception as exc:
                    # pyo3 不可用时回退 sidecar，保证既有行为不变；原因保留在实例上便于巡检
                    self._pyo3_load_error = f"{type(exc).__name__}: {exc}"
                    self._pyo3_client = None
                    self._sidecar_client = SidecarClient(sidecar_path or default_sidecar_path(), timeout=self.timeout)
                    self._client = self._sidecar_client
            else:
                self._sidecar_client = SidecarClient(sidecar_path or default_sidecar_path(), timeout=self.timeout)
                self._client = self._sidecar_client
        log_env = os.environ.get("OPENFIC_RUST_SHADOW_LOG")
        log_path = shadow_log_path or log_env
        self._shadow_log = Path(log_path) if log_path else None
        self._stats_lock = threading.Lock()
        self._stats = {
            "calls": 0,
            "rust_ok": 0,
            "rust_errors": 0,
            "fallbacks": 0,
            "shadow_checked": 0,
            "shadow_diffs": 0,
            "python_calls": 0,
        }

    @property
    def stats(self) -> dict:
        with self._stats_lock:
            return dict(self._stats)

    def _bump(self, key: str, delta: int = 1) -> None:
        with self._stats_lock:
            self._stats[key] += delta

    @staticmethod
    def _text_hash(text: str) -> str:
        return hashlib.sha256(text.encode("utf-8")).hexdigest()

    def _detect_separator(self, text: str):
        if callable(self._sep_detector):
            return self._sep_detector(text)
        return None

    def _log_event(self, event: dict) -> None:
        if self._shadow_log is None:
            return
        try:
            self._shadow_log.parent.mkdir(parents=True, exist_ok=True)
            with self._shadow_log.open("a", encoding="utf-8") as handle:
                handle.write(json.dumps(event, ensure_ascii=False) + "\n")
        except OSError:
            # 观测日志失败不影响业务返回
            pass

    def _python_split(self, text: str, chunk_size: int, chunk_overlap: int) -> list[str]:
        self._bump("python_calls")
        chunker = self._chunker_cls(chunk_size=chunk_size, chunk_overlap=chunk_overlap)
        return chunker.split_text(text)

    @staticmethod
    def _first_diff_index(left: list, right: list):
        for index, (a, b) in enumerate(zip(left, right)):
            if a != b:
                return index
        if len(left) != len(right):
            return min(len(left), len(right))
        return None

    def split_text(self, text: str, chunk_size: int = 800, chunk_overlap: int = 100) -> list[str]:
        self._bump("calls")
        mode = self.mode
        if mode == "off":
            return self._python_split(text, chunk_size, chunk_overlap)

        if mode == "shadow":
            python_chunks = self._python_split(text, chunk_size, chunk_overlap)
            try:
                rust_chunks, separator = self._client.chunk_split(text, chunk_size, chunk_overlap)
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不向上层泄漏异常
                self._bump("rust_errors")
                self._log_event({
                    "event": "rust_error",
                    "mode": "shadow",
                    "error": str(exc),
                    "chunk_size": chunk_size,
                    "chunk_overlap": chunk_overlap,
                    "input_sha256": self._text_hash(text),
                })
                return python_chunks
            self._bump("rust_ok")
            self._bump("shadow_checked")
            reasons = []
            if rust_chunks != python_chunks:
                reasons.append("chunks")
            expected_sep = self._detect_separator(text)
            if expected_sep is not None and separator != expected_sep:
                reasons.append("separator")
            if reasons:
                self._bump("shadow_diffs")
                self._log_event({
                    "event": "shadow_diff",
                    "mode": "shadow",
                    "reasons": reasons,
                    "chunk_size": chunk_size,
                    "chunk_overlap": chunk_overlap,
                    "input_sha256": self._text_hash(text),
                    "python_chunks": len(python_chunks),
                    "rust_chunks": len(rust_chunks),
                    "first_diff_index": self._first_diff_index(python_chunks, rust_chunks),
                })
            return python_chunks

        # mode == "on"：优先 Rust，任何异常降级回 Python 且不泄漏
        try:
            rust_chunks, _separator = self._client.chunk_split(text, chunk_size, chunk_overlap)
            self._bump("rust_ok")
            return rust_chunks
        except Exception as exc:  # noqa: BLE001 - 失败自动降级回 Python
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({
                "event": "fallback",
                "mode": "on",
                "error": str(exc),
                "chunk_size": chunk_size,
                "chunk_overlap": chunk_overlap,
                "input_sha256": self._text_hash(text),
            })
            return self._python_split(text, chunk_size, chunk_overlap)

    def close(self) -> None:
        close = getattr(self._client, "close", None)
        if callable(close):
            close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
