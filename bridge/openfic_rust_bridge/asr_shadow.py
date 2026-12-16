# -*- coding: utf-8 -*-
"""Phase 3 ASR 影子桥接：Python worker 结果为准，对照 Rust sidecar asr.transcribe。

约定（与主仓 service.py 一致）：本地 SenseVoice 只在独立子进程跑原生推理；
本桥接在 shadow 模式返回 Python 结果，Rust 侧独立启停自检，不影响返回；
on 模式优先 Rust，失败/超时自动降级 Python 且不泄漏异常（180s 超时蜕变与主仓一致）。

环境变量：
- OPENFIC_RUST_ASR：off（默认）| shadow | on；未知取值按 off。
- OPENFIC_RUST_SIDECAR：同分块/检索桥接。
- OPENFIC_RUST_SHADOW_LOG：可选 JSONL（仅哈希/计数/耗时，不记录转写原文）。

参数（dict）：
  language/model_path/tokens_path/vad_path/pcm_base64（与 ipc AsrTranscribeRequest 对齐），
  python_transcribe 可选回调 fn(params) -> str（缺省由调用方注入主仓 worker 逻辑）。
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import threading
from pathlib import Path

from .sidecar_client import SidecarClient, SidecarError

__all__ = ["AsrShadowBridge", "validate_pcm_base64", "SUPPORTED_LANGUAGES", "MAX_SAMPLES"]

SUPPORTED_LANGUAGES = ("auto", "zh", "en", "ja", "ko", "yue")
MAX_SAMPLES = 16000 * 300


def validate_pcm_base64(pcm_base64: str) -> tuple[bytes, int]:
    """解码并校验长度：返回 (pcm_bytes, sample_count)。奇数字节/超 300s 抛 ValueError。"""
    raw = base64.b64decode(pcm_base64, validate=True)
    if len(raw) % 2 != 0:
        raise ValueError("pcm_base64 decodes to odd byte length")
    samples = len(raw) // 2
    if not 0 < samples <= MAX_SAMPLES:
        raise ValueError(f"recording must be between 0 and 300 seconds, got {samples} samples")
    return raw, samples


def _text_hash(text: str) -> str:
    return hashlib.sha256((text or "").encode("utf-8")).hexdigest()


class AsrShadowBridge:
    """ASR 影子门面。python_transcribe: fn(params) -> str（主仓 worker.sensevoice 的同步封装）。"""

    def __init__(
        self,
        python_transcribe=None,
        mode=None,
        sidecar_path=None,
        timeout: float = 180.0,
        shadow_log_path=None,
        client=None,
    ) -> None:
        raw = mode if mode is not None else os.environ.get("OPENFIC_RUST_ASR", "off")
        normalized = str(raw).strip().lower()
        self.mode = normalized if normalized in ("off", "shadow", "on") else "off"
        if self.mode != "off" and not callable(python_transcribe):
            raise TypeError("shadow/on 模式必须注入 python_transcribe 可调用对象")
        self._python_transcribe = python_transcribe
        self.timeout = float(timeout)
        if client is not None:
            self._client = client
        else:
            from . import default_sidecar_path

            self._client = SidecarClient(sidecar_path or default_sidecar_path(), timeout=self.timeout)
        log_path = shadow_log_path or os.environ.get("OPENFIC_RUST_SHADOW_LOG")
        self._shadow_log = Path(log_path) if log_path else None
        self._stats_lock = threading.Lock()
        self._stats = {
            "calls": 0, "rust_ok": 0, "rust_errors": 0, "fallbacks": 0,
            "shadow_checked": 0, "shadow_diffs": 0, "python_calls": 0,
        }

    @property
    def stats(self) -> dict:
        with self._stats_lock:
            return dict(self._stats)

    def _bump(self, key: str) -> None:
        with self._stats_lock:
            self._stats[key] += 1

    def _log_event(self, event: dict) -> None:
        if self._shadow_log is None:
            return
        try:
            self._shadow_log.parent.mkdir(parents=True, exist_ok=True)
            with self._shadow_log.open("a", encoding="utf-8") as handle:
                handle.write(json.dumps(event, ensure_ascii=False) + "\n")
        except OSError:
            pass

    def _validate(self, params: dict) -> None:
        lang = str(params.get("language", ""))
        if lang not in SUPPORTED_LANGUAGES:
            raise ValueError(f"unsupported language: {lang}")
        validate_pcm_base64(str(params.get("pcm_base64", "")))

    def _python(self, params: dict) -> str:
        self._bump("python_calls")
        return str(self._python_transcribe(dict(params)) or "").strip()

    def _rust(self, params: dict) -> dict:
        fn = getattr(self._client, "asr_transcribe", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 asr.transcribe")
            return request("asr.transcribe", params, timeout=self.timeout)
        return fn(params, timeout=self.timeout)

    def transcribe(self, params: dict) -> str:
        self._bump("calls")
        params = dict(params or {})
        self._validate(params)
        if self.mode == "off":
            return self._python(params)

        if self.mode == "shadow":
            python_text = self._python(params)
            try:
                resp = self._rust(params)
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不泄漏异常
                self._bump("rust_errors")
                self._log_event({"event": "rust_error", "mode": "shadow", "error": str(exc),
                                 "python_sha256": _text_hash(python_text)})
                return python_text
            self._bump("rust_ok")
            self._bump("shadow_checked")
            rust_text = str(resp.get("text", "") if isinstance(resp, dict) else "").strip()
            if rust_text != python_text:
                self._bump("shadow_diffs")
                self._log_event({
                    "event": "shadow_diff", "mode": "shadow",
                    "python_sha256": _text_hash(python_text), "rust_sha256": _text_hash(rust_text),
                    "python_len": len(python_text), "rust_len": len(rust_text),
                    "elapsed_ms": resp.get("elapsed_ms") if isinstance(resp, dict) else None,
                    "segments": resp.get("segments") if isinstance(resp, dict) else None,
                })
            return python_text

        # on：优先 Rust，失败自动降级 Python
        try:
            resp = self._rust(params)
            self._bump("rust_ok")
            return str(resp.get("text", "") if isinstance(resp, dict) else "").strip()
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({"event": "fallback", "mode": "on", "error": str(exc)})
            return self._python(params)

    def status(self, params: dict) -> dict:
        """独立启停自检：透传 asr.status；off 或不支持时返回状态而不抛异常。"""
        if self.mode == "off":
            return {"ready": False, "note": "mode_off"}
        fn = getattr(self._client, "asr_status", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                return {"ready": False, "note": "unsupported_client"}
            try:
                return request("asr.status", params, timeout=self.timeout)
            except Exception as exc:  # noqa: BLE001
                self._bump("rust_errors")
                return {"ready": False, "error": str(exc)}
        try:
            return fn(params, timeout=self.timeout)
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._log_event({"event": "status_error", "error": str(exc)})
            return {"ready": False, "error": str(exc)}

    def close(self) -> None:
        close = getattr(self._client, "close", None)
        if callable(close):
            close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
