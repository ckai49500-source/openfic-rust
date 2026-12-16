# -*- coding: utf-8 -*-
"""openfic-sidecar 的 Python stdio 客户端：长度前缀帧 + 超时/异常即失效重连。"""

from __future__ import annotations

import json
import queue
import struct
import subprocess
import threading
from pathlib import Path

PROTOCOL_VERSION = 1
MAX_FRAME_BYTES = 16 * 1024 * 1024


class SidecarError(RuntimeError):
    """sidecar 启动、通信、超时或协议错误。"""


def _read_exact(stream, size: int) -> bytes:
    chunks = []
    remaining = size
    while remaining > 0:
        piece = stream.read(remaining)
        if not piece:
            break
        chunks.append(piece)
        remaining -= len(piece)
    return b"".join(chunks)


class SidecarClient:
    """串行请求的持久 sidecar 客户端；任何失败都会终止进程，下一次调用自动重连。"""

    def __init__(self, executable, timeout: float = 2.0, startup_timeout: float = 5.0) -> None:
        self.executable = Path(executable)
        self.timeout = float(timeout)
        self.startup_timeout = max(self.timeout, float(startup_timeout))
        self._proc = None
        self._stdin = None
        self._stdout = None
        self._reader = None
        self._queue: "queue.Queue" = queue.Queue()
        self._lock = threading.Lock()
        self._ready = False

    def _spawn(self) -> None:
        if not self.executable.exists():
            raise SidecarError(f"sidecar 可执行文件不存在: {self.executable}")
        try:
            proc = subprocess.Popen(
                [str(self.executable)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
        except OSError as exc:
            raise SidecarError(f"无法启动 sidecar: {exc}") from exc
        self._proc = proc
        self._stdin = proc.stdin
        self._stdout = proc.stdout
        self._queue = queue.Queue()
        self._reader = threading.Thread(
            target=self._read_loop, args=(proc, self._queue), name="openfic-sidecar-reader", daemon=True
        )
        self._reader.start()
        self._write({
            "protocol_version": PROTOCOL_VERSION,
            "client": "openfic-rust-bridge/0.1.0",
        })
        ready = self._read_frame(self.startup_timeout)
        if (
            not isinstance(ready, dict)
            or ready.get("protocol_version") != PROTOCOL_VERSION
            or "chunk.split" not in ready.get("methods", [])
        ):
            raise SidecarError(f"握手失败或协议不兼容: {ready!r}")
        self._ready = True

    @staticmethod
    def _read_loop(proc, events: "queue.Queue") -> None:
        try:
            while True:
                header = _read_exact(proc.stdout, 4)
                if len(header) < 4:
                    break
                (length,) = struct.unpack(">I", header)
                if length > MAX_FRAME_BYTES:
                    raise SidecarError("sidecar 响应帧超过 16MiB 上限")
                payload = _read_exact(proc.stdout, length)
                if len(payload) < length:
                    break
                events.put(json.loads(payload.decode("utf-8")))
        except Exception as exc:  # noqa: BLE001 - 交给请求线程转成 SidecarError
            events.put(SidecarError(f"sidecar 读取失败: {exc}"))
        finally:
            events.put(None)

    def _read_frame(self, timeout: float):
        try:
            item = self._queue.get(timeout=timeout)
        except queue.Empty as exc:
            raise SidecarError(f"sidecar 响应超时({timeout}s)") from exc
        if item is None:
            raise SidecarError("sidecar 已关闭连接")
        if isinstance(item, Exception):
            raise item
        return item

    def _write(self, obj) -> None:
        payload = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        if len(payload) > MAX_FRAME_BYTES:
            raise SidecarError("请求帧超过 16MiB 上限")
        try:
            self._stdin.write(struct.pack(">I", len(payload)) + payload)
            self._stdin.flush()
        except (BrokenPipeError, OSError, ValueError) as exc:
            raise SidecarError(f"写入 sidecar 失败: {exc}") from exc

    def _ensure_spawn(self) -> None:
        if not self._ready or self._proc is None or self._proc.poll() is not None:
            self.reset()
            self._spawn()

    def request(self, method: str, params, timeout: float | None = None):
        """通用串行请求：失败即重置进程并抛 SidecarError（检索长查询可传更长 timeout）。"""
        with self._lock:
            try:
                self._ensure_spawn()
                self._write({"method": method, "params": params})
                response = self._read_frame(self.timeout if timeout is None else float(timeout))
                if isinstance(response, dict) and "code" in response and "message" in response and "hits" not in response:
                    raise SidecarError(f"sidecar 错误 {response.get('code')}: {response.get('message')}")
                return response
            except Exception:
                self.reset()
                raise

    def chunk_split(self, text: str, chunk_size: int, chunk_overlap: int):
        response = self.request(
            "chunk.split",
            {"text": text, "chunk_size": chunk_size, "chunk_overlap": chunk_overlap},
        )
        if isinstance(response, dict) and "chunks" in response and "separator" in response:
            chunks = response["chunks"]
            if not isinstance(chunks, list) or not all(isinstance(c, str) for c in chunks):
                self.reset()
                raise SidecarError("sidecar 响应 chunks 格式错误")
            return chunks, response["separator"]
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def retrieval_search(self, params: dict, timeout: float | None = None) -> list[dict]:
        response = self.request("retrieval.search", params, timeout=timeout)
        if isinstance(response, dict) and isinstance(response.get("hits"), list):
            return response["hits"]
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def asr_transcribe(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("asr.transcribe", params, timeout=timeout)
        if isinstance(response, dict) and "text" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def asr_status(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("asr.status", params, timeout=timeout)
        if isinstance(response, dict) and "ready" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def runtime_notify(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("runtime.notify", params, timeout=timeout)
        if isinstance(response, dict) and "notifications" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def runtime_event(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("runtime.event", params, timeout=timeout)
        if isinstance(response, dict) and "events" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def runtime_supervise(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("runtime.supervise", params, timeout=timeout)
        if isinstance(response, dict) and "alive" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def runtime_watchdog_scan(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("runtime.watchdog_scan", params, timeout=timeout)
        if isinstance(response, dict) and "expired_job_ids" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def runtime_status(self, params: dict | None = None, timeout: float | None = None) -> dict:
        response = self.request("runtime.status", params or {}, timeout=timeout)
        if isinstance(response, dict) and "ready" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def plugin_validate(self, manifest_json: str, timeout: float | None = None) -> dict:
        response = self.request("plugin.validate", {"manifest_json": manifest_json}, timeout=timeout)
        if isinstance(response, dict) and "plugin_id" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def plugin_invoke(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("plugin.invoke", params, timeout=timeout)
        if isinstance(response, dict) and "result" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def plugin_supervise(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("plugin.supervise", params, timeout=timeout)
        if isinstance(response, dict) and "alive" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def plugin_audit(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("plugin.audit", params, timeout=timeout)
        if isinstance(response, dict) and "records" in response:
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    def retrieval_ensure(self, params: dict, timeout: float | None = None) -> dict:
        response = self.request("retrieval.ensure", params, timeout=timeout)
        if isinstance(response, dict) and response.get("status") == "ready":
            return response
        self.reset()
        raise SidecarError(f"sidecar 响应格式错误: {response!r}")

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    def is_alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def reset(self) -> None:
        proc = self._proc
        stdin = self._stdin
        stdout = self._stdout
        self._proc = None
        self._stdin = None
        self._stdout = None
        self._ready = False
        for stream in (stdin, stdout):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        if proc is not None:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=2)
            except Exception:  # noqa: BLE001 - 清理阶段忽略等待失败
                pass

    def close(self) -> None:
        with self._lock:
            self.reset()
