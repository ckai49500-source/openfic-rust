# -*- coding: utf-8 -*-
"""Phase 2 检索影子桥接：Python 结果为准，对照 Rust sidecar 的 retrieval.search。

约定：嵌入与重排仍由 Python 提供；本桥只做检索的影子对比，不改返回结果。
- search() 返回 Python 检索函数的结果（与主仓 ChunkSearchResult 字段一致的 list[dict]）。
- 每次调用后以相同入参请求 sidecar retrieval.search，按 chunk_id 比较集合与分数容差，
  差异超过容差（默认相对误差 1%）或集合 Recall@K < 0.9 时记录 shadow_diff；异常只计数不抛。
- sidecar 不可用、超时、协议错误时静默降级（返回 Python 结果），不向上层泄漏异常。

环境变量：
- OPENFIC_RUST_RETRIEVAL：off（默认）| shadow | on；未知取值按 off。
- OPENFIC_RUST_SIDECAR：同分块桥接。OPENFIC_RUST_SHADOW_LOG：可选 JSONL 日志（仅哈希/计数）。
"""

from __future__ import annotations

import hashlib
import json
import os
import threading
from pathlib import Path

from .sidecar_client import SidecarClient, SidecarError

__all__ = ["RetrievalShadowBridge", "compare_hits", "DEFAULT_RECALL_AT_K", "SCORE_RTOL"]

DEFAULT_RECALL_AT_K = 0.9
SCORE_RTOL = 0.01
VALID_MODES = ("off", "shadow", "on")


def _scores_close(left, right, rtol: float = SCORE_RTOL) -> bool:
    if left is None and right is None:
        return True
    if left is None or right is None:
        return False
    try:
        a, b = float(left), float(right)
    except (TypeError, ValueError):
        return False
    scale = max(abs(a), abs(b), 1e-12)
    return abs(a - b) / scale <= rtol


def compare_hits(python_hits, rust_hits, *, score_rtol: float = SCORE_RTOL, recall_at_k: float = DEFAULT_RECALL_AT_K) -> dict:
    """比较两组命中：返回 (ok, recall_at_k, score_violations, details)。k 取两组较小长度，空组记 1.0。"""
    py_by_id = {}
    for hit in python_hits or []:
        cid = hit.get("chunk_id") if isinstance(hit, dict) else getattr(hit, "chunk_id", None)
        if cid is not None:
            py_by_id.setdefault(str(cid), hit)
    rs_by_id = {}
    for hit in rust_hits or []:
        cid = hit.get("chunk_id") if isinstance(hit, dict) else getattr(hit, "chunk_id", None)
        if cid is not None:
            rs_by_id.setdefault(str(cid), hit)
    k = min(len(py_by_id), len(rs_by_id))
    if k == 0:
        recall = 1.0 if not py_by_id and not rs_by_id else 0.0
    else:
        py_top = list(py_by_id)[:k]
        rs_top = set(rs_by_id) & set(list(rs_by_id)[:k])
        recall = len(set(py_top) & rs_top) / float(k)
    violations = []
    for cid in py_by_id:
        if cid not in rs_by_id:
            continue
        p_hit, r_hit = py_by_id[cid], rs_by_id[cid]
        for field in ("score", "vector_score", "bm25_score", "rrf_score"):
            p_val = p_hit.get(field) if isinstance(p_hit, dict) else getattr(p_hit, field, None)
            r_val = r_hit.get(field) if isinstance(r_hit, dict) else getattr(r_hit, field, None)
            if not _scores_close(p_val, r_val, score_rtol):
                violations.append({"chunk_id": cid, "field": field, "python": p_val, "rust": r_val})
    ok = recall >= recall_at_k and not violations
    return {
        "ok": ok,
        "recall_at_k": recall,
        "score_violations": violations,
        "python_count": len(py_by_id),
        "rust_count": len(rs_by_id),
        "k": k,
    }


class RetrievalShadowBridge:
    """检索影子门面。python_search 形如 fn(params: dict) -> list[dict]。"""

    def __init__(
        self,
        python_search,
        mode=None,
        sidecar_path=None,
        timeout: float = 10.0,
        shadow_log_path=None,
        client=None,
    ) -> None:
        raw = mode if mode is not None else os.environ.get("OPENFIC_RUST_RETRIEVAL", "off")
        normalized = str(raw).strip().lower()
        self.mode = normalized if normalized in VALID_MODES else "off"
        if not callable(python_search):
            raise TypeError("python_search 必须可调用：fn(params) -> list[dict]")
        self._python_search = python_search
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
            "recall_sum": 0.0,
        }

    @property
    def stats(self) -> dict:
        with self._stats_lock:
            out = dict(self._stats)
        checked = out.get("shadow_checked", 0)
        out["avg_recall_at_k"] = (out.pop("recall_sum", 0.0) / checked) if checked else None
        return out

    def _bump(self, key: str, delta: float = 1) -> None:
        with self._stats_lock:
            self._stats[key] = self._stats.get(key, 0) + delta

    @staticmethod
    def _params_hash(params: dict) -> str:
        raw = json.dumps(params, ensure_ascii=False, sort_keys=True, default=str)
        return hashlib.sha256(raw.encode("utf-8")).hexdigest()

    def _log_event(self, event: dict) -> None:
        if self._shadow_log is None:
            return
        try:
            self._shadow_log.parent.mkdir(parents=True, exist_ok=True)
            with self._shadow_log.open("a", encoding="utf-8") as handle:
                handle.write(json.dumps(event, ensure_ascii=False) + "\n")
        except OSError:
            pass

    def _python(self, params: dict):
        self._bump("python_calls")
        result = self._python_search(dict(params))
        return list(result) if result is not None else []

    def _rust_search(self, params: dict):
        fn = getattr(self._client, "retrieval_search", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 retrieval.search")
            response = request("retrieval.search", params, timeout=self.timeout)
            if isinstance(response, dict) and isinstance(response.get("hits"), list):
                return response["hits"]
            raise SidecarError(f"sidecar 响应格式错误: {response!r}")
        return fn(params, timeout=self.timeout)

    def search(self, params: dict) -> list[dict]:
        self._bump("calls")
        params = dict(params or {})
        if self.mode == "off":
            return self._python(params)

        if self.mode == "shadow":
            python_hits = self._python(params)
            try:
                rust_hits = self._rust_search(params)
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不泄漏异常
                self._bump("rust_errors")
                self._log_event({"event": "rust_error", "mode": "shadow", "error": str(exc), "params_sha256": self._params_hash(params)})
                return python_hits
            self._bump("rust_ok")
            self._bump("shadow_checked")
            cmp = compare_hits(python_hits, rust_hits)
            self._bump("recall_sum", float(cmp["recall_at_k"]))
            if not cmp["ok"]:
                self._bump("shadow_diffs")
                self._log_event({
                    "event": "shadow_diff", "mode": "shadow",
                    "recall_at_k": cmp["recall_at_k"],
                    "score_violations": cmp["score_violations"][:10],
                    "python_count": cmp["python_count"], "rust_count": cmp["rust_count"],
                    "params_sha256": self._params_hash(params),
                })
            return python_hits

        # on：优先 Rust，任何异常降级回 Python 且不泄漏
        try:
            rust_hits = self._rust_search(params)
            self._bump("rust_ok")
            return rust_hits
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({"event": "fallback", "mode": "on", "error": str(exc), "params_sha256": self._params_hash(params)})
            return self._python(params)

    def ensure(self, params: dict) -> dict:
        """透传 retrieval.ensure（建表/索引）；off 或客户端不支持时返回状态而不抛异常。"""
        if self.mode == "off":
            return {"status": "skipped_off"}
        fn = getattr(self._client, "retrieval_ensure", None)
        if fn is None:
            return {"status": "unsupported"}
        try:
            return fn(params, timeout=self.timeout)
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._log_event({"event": "ensure_error", "error": str(exc), "params_sha256": self._params_hash(params)})
            return {"status": "error", "error": str(exc)}

    def close(self) -> None:
        close = getattr(self._client, "close", None)
        if callable(close):
            close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
