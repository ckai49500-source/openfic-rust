# -*- coding: utf-8 -*-
"""Phase 4 后台运行时影子桥接（P4-1/P4-2 首期）：Python 编排仍是真源，Rust 只透传计数。

约定（与主仓 BackgroundTransport/ZmqBackgroundTransport 对齐）：
- DB（background_jobs）仍是真源，scan 兜底不变；本桥接不写 DB、不 claim、不推进状态机；
- shadow 模式：只把通知转发给 Rust sidecar 计数并比对条数，不影响 Python 通知结果；
- on 模式：通知优先走 Rust sidecar（runtime.notify），失败静默降级 Python transport，不泄漏异常；
- off 模式：零 Rust 调用。

环境变量：
- OPENFIC_RUST_RUNTIME：off（默认）| shadow | on；未知取值按 off。
- OPENFIC_RUST_SIDECAR：同分块/检索/ASR 桥接。
- OPENFIC_RUST_SHADOW_LOG：可选 JSONL（仅 job_id 哈希与计数，不记录 payload 正文）。

参数（dict）：
  job_id（与 transport.messages.JobNotification 对齐）；python_notify 可选回调 fn(job_id) -> None。
"""

from __future__ import annotations

import hashlib
import json
import os
import threading
from pathlib import Path

from .sidecar_client import SidecarClient, SidecarError

__all__ = ["RuntimeShadowBridge"]


def _job_hash(job_id: str) -> str:
    return hashlib.sha256(str(job_id).encode("utf-8")).hexdigest()


class RuntimeShadowBridge:
    """运行时通知影子门面。python_notify: fn(job_id) -> None（主仓 transport.notify_job 封装）。"""

    def __init__(
        self,
        python_notify=None,
        mode=None,
        sidecar_path=None,
        timeout: float = 2.0,
        shadow_log_path=None,
        client=None,
    ) -> None:
        raw = mode if mode is not None else os.environ.get("OPENFIC_RUST_RUNTIME", "off")
        normalized = str(raw).strip().lower()
        self.mode = normalized if normalized in ("off", "shadow", "on") else "off"
        if self.mode != "off" and not callable(python_notify):
            raise TypeError("shadow/on 模式必须注入 python_notify 可调用对象")
        self._python_notify = python_notify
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
            "shadow_checked": 0, "python_notifies": 0,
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

    def _validate(self, job_id: str) -> str:
        text = str(job_id or "").strip()
        if not text:
            raise ValueError("job_id must not be empty")
        return text

    def _python(self, job_id: str) -> None:
        self._bump("python_notifies")
        self._python_notify(job_id)

    def _rust(self, job_id: str) -> dict:
        fn = getattr(self._client, "runtime_notify", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.notify")
            return request("runtime.notify", {"job_id": job_id}, timeout=self.timeout)
        return fn({"job_id": job_id}, timeout=self.timeout)

    def notify(self, job_id: str) -> None:
        """通知 worker 有新 job（DB 已提交后调用）；失败语义见模块 docstring。"""
        self._bump("calls")
        job_id = self._validate(job_id)
        if self.mode == "off":
            self._python(job_id)
            return

        if self.mode == "shadow":
            self._python(job_id)
            try:
                resp = self._rust(job_id)
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不泄漏异常
                self._bump("rust_errors")
                self._log_event({"event": "rust_error", "mode": "shadow", "error": str(exc),
                                 "job_sha256": _job_hash(job_id)})
                return
            self._bump("rust_ok")
            self._bump("shadow_checked")
            return

        # on：优先 Rust，失败降级 Python（不泄漏异常；DB scan 仍会兜底）
        try:
            self._rust(job_id)
            self._bump("rust_ok")
            return
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({"event": "rust_error", "mode": "on", "error": str(exc),
                             "job_sha256": _job_hash(job_id)})
            self._python(job_id)

    def status(self) -> dict:
        """查询外壳状态；off 时短路，不触达 sidecar。"""
        if self.mode == "off":
            return {"ready": False, "mode": "off"}
        fn = getattr(self._client, "runtime_status", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.status")
            return request("runtime.status", {}, timeout=self.timeout)
        return fn({}, timeout=self.timeout)