# -*- coding: utf-8 -*-
"""Phase 4 后台运行时影子桥接（P4-1～P4-3 首期）：Python 编排仍是真源，Rust 只做监督/透传/观测。

与主仓 app/background 的对齐口径：
- DB（background_jobs，默认 sqlite、可配 postgresql）仍是真源；本桥接不写 DB、不 claim、不推进状态机；
- shadow 模式：通知/事件双发并逐条比对（计数与 job 序），差异落日志，不影响 Python 结果；
- on 模式：优先 Rust；失败降级 Python，且本桥接在 on 下不保证通知必达（靠主仓 scan 兜底）；
- off 模式：零 Rust 调用。主仓只读，适配器写在本包（不改创作平台代码）。

环境变量：
- OPENFIC_RUST_RUNTIME：off（默认）| shadow | on；未知取值按 off。
- OPENFIC_RUST_SIDECAR：同分块/检索/ASR 桥接。
- OPENFIC_RUST_SHADOW_LOG：可选 JSONL（仅 job_id 哈希与计数，不记录 payload 正文）。

参数（dict）：notify 的 job_id（与 JobNotification 对齐）；publish_event 的信封 dict
（type/job_id/job_type/item_id/item_type/subject_type/subject_id/payload/created_at/project_revision）。
"""

from __future__ import annotations

import hashlib
import json


acquire = __import__("asyncio").__dict__.get("sleep")  # placeholder removed below

import asyncio
import os
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .sidecar_client import SidecarClient, SidecarError

__all__ = ["RuntimeShadowBridge", "RuntimeStdioTransport", "SidecarSupervisor", "JobNotification", "BackgroundEventMessage"]


@dataclass(frozen=True)
class JobNotification:
    job_id: str


@dataclass(frozen=True)
class BackgroundEventMessage:
    type: str
    job_id: str
    job_type: str
    item_id: str | None
    item_type: str | None
    subject_type: str | None
    subject_id: str | None
    payload: dict[str, Any]
    created_at: str
    project_revision: int | None = None


def _job_hash(job_id: str) -> str:
    return hashlib.sha256(str(job_id).encode("utf-8")).hexdigest()


def _validated_job_id(job_id: Any) -> str:
    text = str(job_id or "").strip()
    if not text:
        raise ValueError("job_id must not be empty")
    return text


class RuntimeStdioTransport:
    """与主仓 BackgroundTransport 同签名的桥接适配器（写在本包，主仓只读不改）。

    首期实现 notify_job/receive_job 同步队列语义；事件 publish_event 只透传计数，
    receive_event 返回已透传信封的副本（poll 语义见 receive_event docstring），
    不接管 DB 状态机。start/stop 只管理桥接生命周期，不启停 sidecar 进程本身之外的资源。
    """

    def __init__(self, bridge: "RuntimeShadowBridge") -> None:
        self._bridge = bridge
        self._queue: asyncio.Queue[JobNotification] = asyncio.Queue()
        self._events: asyncio.Queue[BackgroundEventMessage] = asyncio.Queue()
        self._started = False

    async def start(self) -> None:
        self._started = True

    async def stop(self) -> None:
        self._started = False
        self._bridge.close()

    async def notify_job(self, message: JobNotification) -> None:
        job_id = _validated_job_id(message.job_id)
        self._bridge.notify(job_id)
        await self._queue.put(JobNotification(job_id=job_id))

    async def receive_job(self, timeout_ms: int) -> JobNotification | None:
        if timeout_ms <= 0:
            return await self._queue.get()
        try:
            return await asyncio.wait_for(self._queue.get(), timeout=timeout_ms / 1000.0)
        except asyncio.TimeoutError:
            return None

    async def publish_event(self, message: BackgroundEventMessage) -> None:
        job_id = _validated_job_id(message.job_id)
        if not str(message.type or "").strip():
            raise ValueError("event type must not be empty")
        self._bridge.publish_event({
            "type": message.type,
            "job_id": job_id,
            "job_type": message.job_type or "unknown",
            "item_id": message.item_id,
            "item_type": message.item_type,
            "subject_type": message.subject_type,
            "subject_id": message.subject_id,
            "payload": message.payload or {},
            "created_at": message.created_at,
            "project_revision": message.project_revision,
        })
        await self._events.put(message)

    async def receive_event(self, timeout_ms: int) -> BackgroundEventMessage | None:
        """poll 语义：超时内取一条已透传事件；无事件返回 None（与 ZMQ poll 对齐）。"""
        if timeout_ms <= 0:
            return await self._events.get()
        try:
            return await asyncio.wait_for(self._events.get(), timeout=timeout_ms / 1000.0)
        except asyncio.TimeoutError:
            return None


class RuntimeShadowBridge:
    """通知/事件影子门面。python_notify/python_event 回调缺省即不调用 Python 侧（off 需注入）。"""

    def __init__(
        self,
        python_notify=None,
        mode=None,
        sidecar_path=None,
        timeout: float = 2.0,
        shadow_log_path=None,
        client=None,
        python_event=None,
    ) -> None:
        raw = mode if mode is not None else os.environ.get("OPENFIC_RUST_RUNTIME", "off")
        normalized = str(raw).strip().lower()
        self.mode = normalized if normalized in ("off", "shadow", "on") else "off"
        if self.mode != "off" and not callable(python_notify):
            raise TypeError("shadow/on 模式必须注入 python_notify 可调用对象")
        self._python_notify = python_notify
        self._python_event = python_event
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
            "shadow_checked": 0, "shadow_diffs": 0, "python_notifies": 0,
            "python_events": 0, "shadow_events_checked": 0, "shadow_event_diffs": 0,
            "watchdog_scans": 0, "expired_found": 0
        }
        self._seq_lock = threading.Lock()
        self._py_seq: list[str] = []
        self._rs_seq: list[str] = []
        self._py_event_seq: list[str] = []
        self._rs_event_seq: list[str] = []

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

    def _record_seq(self, py: list[str], rs: list[str], job_id: str, rust_ok: bool) -> None:
        with self._seq_lock:
            py.append(job_id)
            if rust_ok:
                rs.append(job_id)

    def _check_seq(self, kind: str) -> None:
        with self._seq_lock:
            py = list(self._py_seq) if kind == "notify" else list(self._py_event_seq)
            rs = list(self._rs_seq) if kind == "notify" else list(self._rs_event_seq)
        if py != rs:
            self._bump("shadow_diffs" if kind == "notify" else "shadow_event_diffs")
            self._log_event({"event": "shadow_diff", "kind": kind, "py_count": len(py),
                             "rs_count": len(rs)})

    def _python(self, job_id: str) -> None:
        self._bump("python_notifies")
        if callable(self._python_notify):
            self._python_notify(job_id)

        pass

    def _rust(self, job_id: str) -> dict:
        fn = getattr(self._client, "runtime_notify", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.notify")
            return request("runtime.notify", {"job_id": job_id}, timeout=self.timeout)
        return fn({"job_id": job_id}, timeout=self.timeout)

    def notify(self, job_id: str) -> None:
        """通知 worker 有新 job（DB 已提交后调用）；on 失败降级 Python，必达靠 scan。"""
        self._bump("calls")
        job_id = _validated_job_id(job_id)
        if self.mode == "off":
            self._python(job_id)
            return
        if self.mode == "shadow":
            self._python(job_id)
            try:
                self._rust(job_id)
                ok = True
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不泄漏异常
                self._bump("rust_errors")
                self._log_event({"event": "rust_error", "mode": "shadow",
                                 "error": str(exc), "job_sha256": _job_hash(job_id)})
                ok = False
            if ok:
                self._bump("rust_ok")
                self._bump("shadow_checked")
            self._record_seq(self._py_seq, self._rs_seq, job_id, ok)
            self._check_seq("notify")
            return
        try:
            resp = self._rust(job_id)
            self._bump("rust_ok")
            with self._seq_lock:
                self._rs_seq.append(job_id)
            return resp if isinstance(resp, dict) else {}
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({"event": "rust_error", "mode": "on", "error": str(exc),
                             "job_sha256": _job_hash(job_id)})
            self._python(job_id)
            with self._seq_lock:
                self._py_seq.append(job_id)

    def publish_event(self, envelope: dict) -> dict:
        """透传事件信封（不解析 payload、不写 DB）；shadow 双发比对条数与 job 序。"""
        env = dict(envelope or {})
        job_id = _validated_job_id(env.get("job_id"))
        if not str(env.get("type") or "").strip():
            raise ValueError("event type must not be empty")
        if self.mode == "off":
            self._bump("python_events")
            if callable(self._python_event):
                self._python_event(env)
            return {}
        params = {
            "type": str(env.get("type")),
            "job_id": job_id,
            "job_type": str(env.get("job_type") or "unknown"),
            "payload": env.get("payload") or {},
        }
        if self.mode == "shadow":
            self._bump("python_events")
            if callable(self._python_event):
                self._python_event(env)
            try:
                resp = self._rust_event(params)
                ok = True
            except Exception as exc:  # noqa: BLE001 - 影子模式绝不泄漏异常
                self._bump("rust_errors")
                self._log_event({"event": "rust_event_error", "mode": "shadow",
                                 "error": str(exc), "job_sha256": _job_hash(job_id)})
                ok = False
            if ok:
                self._bump("rust_ok")
                self._bump("shadow_events_checked")
            self._record_seq(self._py_event_seq, self._rs_event_seq, job_id, ok)
            self._check_seq("event")
            return resp if ok else {}
        try:
            resp = self._rust_event(params)
            self._bump("rust_ok")
            with self._seq_lock:
                self._rs_event_seq.append(job_id)
            return resp
        except Exception as exc:  # noqa: BLE001
            self._bump("rust_errors")
            self._bump("fallbacks")
            self._log_event({"event": "rust_event_error", "mode": "on", "error": str(exc),
                             "job_sha256": _job_hash(job_id)})
            self._bump("python_events")
            if callable(self._python_event):
                self._python_event(env)
            with self._seq_lock:
                self._py_event_seq.append(job_id)
            return {}

    def _rust_event(self, params: dict) -> dict:
        fn = getattr(self._client, "runtime_event", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.event")
            return request("runtime.event", params, timeout=self.timeout)
        return fn(params, timeout=self.timeout)

    def supervise(self, action: str) -> dict:
        """真实进程监督（option A）：委托 SidecarSupervisor 启停子进程，不走 Rust 进程内标记。"""
        act = str(action or "").strip().lower()
        if act not in ("status", "stop", "restart", "start"):
            raise ValueError(f"unsupported runtime action: {action}")
        if self.mode == "off":
            return {"action": act, "alive": act != "stop", "restarts": 0, "mode": "off"}
        sup = self._supervisor()
        if act == "status":
            return sup.status()
        if act == "stop":
            return sup.stop()
        if act == "restart":
            return sup.restart()
        return sup.start()

    def _supervisor(self) -> "SidecarSupervisor":
        sup = self.__dict__.get("_supervisor_obj")
        if sup is None:
            sup = SidecarSupervisor(self._client)
            self.__dict__["_supervisor_obj"] = sup
        return sup

    def watchdog_scan(self, jobs: list[dict], now_unix_ms: int = 0, concurrency: int = 0, timeout_seconds: int = 0) -> dict:
        """只读观测：检出过期 running（不写 DB）；off 时本地纯函数复刻返回。"""
        if self.mode == "off":
            now = int(now_unix_ms or 0)
            expired = [str(j.get("job_id")) for j in jobs
                       if str(j.get("status")) == "running"
                       and int(j.get("lease_expires_at_unix_ms") or 0) > 0
                       and now > 0 and int(j.get("lease_expires_at_unix_ms") or 0) < now]
            running = sum(1 for j in jobs if str(j.get("status")) == "running")
            return {"expired_job_ids": expired, "running": running,
                    "concurrency_limited": running > 1, "mode": "off"}
        fn = getattr(self._client, "runtime_watchdog_scan", None)
        params = {"now_unix_ms": int(now_unix_ms or 0), "concurrency": int(concurrency or 0), "timeout_seconds": int(timeout_seconds or 0), "jobs": list(jobs or [])}
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.watchdog_scan")
            resp = request("runtime.watchdog_scan", params, timeout=self.timeout)
        else:
            resp = fn(params, timeout=self.timeout)
        self._bump("watchdog_scans")
        expired = resp.get("expired_job_ids") if isinstance(resp, dict) else []
        if isinstance(expired, list):
            self._bump("expired_found")
            self._stats = {**self._stats, "expired_found": self._stats["expired_found"]}
        return resp if isinstance(resp, dict) else {}

    def status(self) -> dict:
        """查询外壳状态（真实存活）；off 时短路，不触达 sidecar。"""
        if self.mode == "off":
            return {"ready": False, "mode": "off", "alive": False}
        sup_status = self._supervisor().status()
        alive = bool(sup_status.get("alive"))
        if not alive:
            return {"ready": False, "alive": False, "pid": None,
                    "restarts": sup_status.get("restarts", 0), "mode": self.mode}
        fn = getattr(self._client, "runtime_status", None)
        if fn is None:
            request = getattr(self._client, "request", None)
            if request is None:
                raise SidecarError("sidecar 客户端不支持 runtime.status")
            resp = request("runtime.status", {}, timeout=self.timeout)
        else:
            resp = fn({}, timeout=self.timeout)
        if isinstance(resp, dict):
            return {**resp, "alive": True, "pid": sup_status.get("pid"),
                    "restarts": sup_status.get("restarts", 0)}
        return {"ready": True, "alive": True, "pid": sup_status.get("pid"),
                "restarts": sup_status.get("restarts", 0), "mode": self.mode}

    def close(self) -> None:
        close = getattr(self._client, "close", None)
        if callable(close):
            close()


class SidecarSupervisor:
    """真实进程监督（option A）：经 SidecarClient 启停 sidecar 子进程，status 反映真实存活。

    - status/stop/restart 均为进程级：stop 结束子进程；restart 杀旧拉新（pid 变化可验）；
    - shutdown 语义：stop 后不再自动拉起，直到显式 start/restart；
    - timeout_seconds 仅透传到 watchdog_scan，执行仍由 Python service 负责。
    """

    def __init__(self, client: SidecarClient) -> None:
        self._client = client
        self._restarts = 0
        self._started = False

    @property
    def restarts(self) -> int:
        return self._restarts

    def _alive(self) -> bool:
        checker = getattr(self._client, "is_alive", None)
        if callable(checker):
            return bool(checker())
        proc = getattr(self._client, "_proc", None)
        return proc is not None and proc.poll() is None

    def _pid(self) -> int | None:
        getter = getattr(self._client, "pid", None)
        if isinstance(getter, int):
            return getter
        if callable(getter):
            return getter()
        proc = getattr(self._client, "_proc", None)
        return proc.pid if proc is not None else None

    def start(self) -> dict:
        if not self._alive():
            self._client.request("runtime.status", {}, timeout=10.0)
        self._started = True
        return {"action": "start", "alive": self._alive(), "pid": self._pid(), "restarts": self._restarts}

    def status(self) -> dict:
        alive = self._alive()
        return {"action": "status", "alive": alive, "pid": self._pid() if alive else None, "restarts": self._restarts}

    def stop(self) -> dict:
        self._client.reset()
        self._started = False
        return {"action": "stop", "alive": False, "pid": None, "restarts": self._restarts}

    def restart(self) -> dict:
        self._client.reset()
        self._restarts += 1
        self._client.request("runtime.status", {}, timeout=10.0)
        self._started = True
        return {"action": "restart", "alive": self._alive(), "pid": self._pid(), "restarts": self._restarts}

    def shutdown(self) -> dict:
        return self.stop()
