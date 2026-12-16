# -*- coding: utf-8 -*-
"""Phase 5 插件沙箱影子桥接：Python host 结果为准，Rust sidecar 做前置拦截。

off：零 Rust；shadow：Python 回调为准 + Rust 对照（异常只计数）；on：优先 Rust，能力拒绝不降级、传输失败才降级。
环境变量 OPENFIC_RUST_PLUGIN_SANDBOX=off|shadow|on（未知按 off）。
"""
from __future__ import annotations
import hashlib, json, os, threading
from pathlib import Path
from .sidecar_client import SidecarClient, SidecarError
__all__ = ["PluginSandboxBridge"]


def _hash(text):
    return hashlib.sha256(str(text).encode("utf-8")).hexdigest()

class PluginSandboxBridge:
    def __init__(self, python_validate=None, python_invoke=None, mode=None, sidecar_path=None, timeout=30.0, shadow_log_path=None, client=None):
        raw = mode if mode is not None else os.environ.get("OPENFIC_RUST_PLUGIN_SANDBOX", "off")
        n = str(raw).strip().lower()
        self.mode = n if n in ("off", "shadow", "on") else "off"
        if self.mode == "on" and not callable(python_invoke) and not callable(python_validate):
            raise TypeError("on 模式必须注入 python_invoke 或 python_validate")
        self._python_validate = python_validate
        self._python_invoke = python_invoke
        self.timeout = float(timeout)
        if client is not None:
            self._client = client
        else:
            from . import default_sidecar_path
            self._client = SidecarClient(sidecar_path or default_sidecar_path(), timeout=self.timeout)
        logp = shadow_log_path or os.environ.get("OPENFIC_RUST_SHADOW_LOG")
        self._shadow_log = Path(logp) if logp else None
        self._lock = threading.Lock()
        self._stats = {"validate_calls": 0, "invoke_calls": 0, "supervise_calls": 0, "rust_ok": 0, "rust_errors": 0, "rust_denied": 0, "fallbacks": 0, "python_calls": 0, "shadow_checked": 0, "shadow_diffs": 0}

    @property
    def stats(self):
        with self._lock:
            return dict(self._stats)

    def _bump(self, k):
        with self._lock:
            self._stats[k] += 1

    def _log(self, ev):
        if self._shadow_log is None:
            return
        try:
            self._shadow_log.parent.mkdir(parents=True, exist_ok=True)
            with self._shadow_log.open("a", encoding="utf-8") as h:
                h.write(json.dumps(ev, ensure_ascii=False) + "\n")
        except OSError:
            pass

    def _is_denied(self, exc):
        m = str(exc).lower()
        return any(k in m for k in ("capability_denied", "quota_exceeded", "unknown_capability", "path_escape_denied", "network_denied", "permission"))

    def _rust_validate(self, manifest):
        text = manifest if isinstance(manifest, str) else json.dumps(manifest, ensure_ascii=False)
        fn = getattr(self._client, "plugin_validate", None)
        if fn is not None:
            return fn(text, timeout=self.timeout)
        req = getattr(self._client, "request", None)
        if req is None:
            raise SidecarError("sidecar 不支持 plugin.validate")
        return req("plugin.validate", {"manifest_json": text}, timeout=self.timeout)

    def _rust_invoke(self, pid, cap, body):
        fn = getattr(self._client, "plugin_invoke", None)
        params = {"plugin_id": pid, "capability": cap, "payload": body or {}}
        if fn is not None:
            return fn(params, timeout=self.timeout)
        req = getattr(self._client, "request", None)
        if req is None:
            raise SidecarError("sidecar 不支持 plugin.invoke")
        return req("plugin.invoke", params, timeout=self.timeout)

    def _rust_supervise(self, pid, act):
        fn = getattr(self._client, "plugin_supervise", None)
        params = {"plugin_id": pid, "action": act}
        if fn is not None:
            return fn(params, timeout=self.timeout)
        req = getattr(self._client, "request", None)
        if req is None:
            raise SidecarError("sidecar 不支持 plugin.supervise")
        return req("plugin.supervise", params, timeout=self.timeout)

    def _rust_audit(self, pid):
        fn = getattr(self._client, "plugin_audit", None)
        params = {"plugin_id": pid}
        if fn is not None:
            return fn(params, timeout=self.timeout)
        req = getattr(self._client, "request", None)
        if req is None:
            raise SidecarError("sidecar 不支持 plugin.audit")
        return req("plugin.audit", params, timeout=self.timeout)

    def validate(self, manifest):
        self._bump("validate_calls")
        if self.mode == "off":
            if callable(self._python_validate):
                self._bump("python_calls")
                return self._python_validate(manifest)
            return {"valid": True, "mode": "off"}
        if self.mode == "shadow":
            py = None
            if callable(self._python_validate):
                self._bump("python_calls")
                py = self._python_validate(manifest)
            try:
                resp = self._rust_validate(manifest)
            except Exception as exc:
                self._bump("rust_errors")
                self._log({"event": "rust_error", "op": "validate", "error": str(exc)})
                return py if py is not None else {"valid": False, "code": "rust_error"}
            self._bump("rust_ok")
            self._bump("shadow_checked")
            if isinstance(resp, dict) and resp.get("valid") is False:
                self._bump("shadow_diffs")
            return py if py is not None else resp
        try:
            resp = self._rust_validate(manifest)
            self._bump("rust_ok")
            return resp
        except Exception as exc:
            if self._is_denied(exc):
                self._bump("rust_denied")
                raise
            self._bump("rust_errors")
            self._bump("fallbacks")
            if callable(self._python_validate):
                self._bump("python_calls")
                return self._python_validate(manifest)
            raise

    def invoke(self, plugin_id, capability, payload=None):
        self._bump("invoke_calls")
        pid = str(plugin_id or "").strip()
        cap = str(capability or "").strip()
        if not pid or not cap:
            raise ValueError("plugin_id and capability must not be empty")
        body = dict(payload or {})
        if self.mode == "off":
            if callable(self._python_invoke):
                self._bump("python_calls")
                return self._python_invoke(pid, cap, body)
            return {"ok": False, "code": "not_running", "mode": "off"}
        if self.mode == "shadow":
            py = None
            if callable(self._python_invoke):
                self._bump("python_calls")
                py = self._python_invoke(pid, cap, body)
            try:
                resp = self._rust_invoke(pid, cap, body)
            except Exception as exc:
                self._bump("rust_errors")
                if self._is_denied(exc):
                    self._bump("rust_denied")
                self._log({"event": "rust_error", "op": "invoke", "error": str(exc), "plugin_sha256": _hash(pid)})
                return py if py is not None else {"ok": False, "code": "rust_error"}
            self._bump("rust_ok")
            self._bump("shadow_checked")
            return py if py is not None else resp
        try:
            resp = self._rust_invoke(pid, cap, body)
            self._bump("rust_ok")
            return resp
        except Exception as exc:
            if self._is_denied(exc):
                self._bump("rust_denied")
                raise
            self._bump("rust_errors")
            self._bump("fallbacks")
            if callable(self._python_invoke):
                self._bump("python_calls")
                return self._python_invoke(pid, cap, body)
            raise

    def supervise(self, plugin_id, action):
        self._bump("supervise_calls")
        act = str(action or "").strip().lower()
        if act not in ("status", "start", "stop", "restart"):
            raise ValueError(f"unsupported plugin action: {action}")
        if self.mode == "off":
            return {"plugin_id": plugin_id, "action": act, "alive": False, "mode": "off"}
        try:
            resp = self._rust_supervise(str(plugin_id), act)
            self._bump("rust_ok")
            return resp
        except Exception as exc:
            if self._is_denied(exc):
                self._bump("rust_denied")
            raise

    def audit(self, plugin_id):
        if self.mode == "off":
            return {"records": [], "mode": "off"}
        return self._rust_audit(str(plugin_id))

    def close(self):
        c = getattr(self._client, "close", None)
        if callable(c):
            c()