# -*- coding: utf-8 -*-
"""P1-4 协议健壮性巡检（Python 故障注入，独立于 Rust 集成测试）。

用法:
    python tools/ipc_fault_check.py [--sidecar PATH] [--python-chunking PATH]

覆盖: 流水线请求、非法参数/未知方法后连接存活、未握手/坏 hello/版本不匹配、
坏 JSON、超大帧头、EOF 正常退出、大报文与 stdout 纯净性。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CHUNKING = os.environ.get(
    "OPENFIC_CHUNKING_PY",
    r"D:\小说阅读器\创作平台\backend\app\retrieval\internal\indexing\chunking.py",
)
MAX_FRAME_BYTES = 16 * 1024 * 1024


def load_chunking(path: Path):
    spec = importlib.util.spec_from_file_location("openfic_chunking_py_ipc", path)
    if spec is None or spec.loader is None:
        raise SystemExit(f"无法加载分块模块: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def resolve_sidecar(arg: str | None) -> Path:
    if arg:
        path = Path(arg)
        if not path.exists():
            raise SystemExit(f"找不到 sidecar: {path}")
        return path
    exe = "openfic-sidecar.exe" if os.name == "nt" else "openfic-sidecar"
    path = REPO_ROOT / "target" / "debug" / exe
    if not path.exists():
        subprocess.run(["cargo", "build", "--quiet", "-p", "openfic-sidecar"], cwd=REPO_ROOT, check=True)
    if not path.exists():
        raise SystemExit(f"sidecar 未生成: {path}")
    return path


class Conn:
    def __init__(self, path: Path):
        self.proc = subprocess.Popen(
            [str(path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
        self.queue: "queue.Queue" = queue.Queue()
        self._thread = threading.Thread(target=self._reader, daemon=True)
        self._thread.start()

    def _reader(self) -> None:
        try:
            while True:
                header = self.proc.stdout.read(4)
                if len(header) < 4:
                    break
                (length,) = struct.unpack(">I", header)
                payload = self.proc.stdout.read(length)
                if len(payload) < length:
                    break
                self.queue.put(json.loads(payload.decode("utf-8")))
        except Exception as exc:  # noqa: BLE001 - 把解析错误交给断言
            self.queue.put({"__reader_error__": repr(exc)})
        finally:
            self.queue.put(None)

    def send_raw(self, payload: bytes) -> None:
        self.proc.stdin.write(struct.pack(">I", len(payload)) + payload)
        self.proc.stdin.flush()

    def send_obj(self, obj) -> None:
        self.send_raw(json.dumps(obj, ensure_ascii=False).encode("utf-8"))

    def recv(self, timeout: float = 10.0):
        try:
            item = self.queue.get(timeout=timeout)
        except queue.Empty:
            raise AssertionError("等待 sidecar 响应超时")
        if item is None:
            raise AssertionError("sidecar 提前关闭 stdout")
        return item

    def hello(self) -> dict:
        self.send_obj({"protocol_version": 1, "client": "ipc-fault-check"})
        ready = self.recv()
        assert ready.get("protocol_version") == 1 and "chunk.split" in ready.get("methods", []), ready
        return ready

    def close_stdin(self) -> None:
        try:
            self.proc.stdin.close()
        except OSError:
            pass

    def wait_exit(self, timeout: float = 5.0) -> int:
        try:
            return self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            raise AssertionError("sidecar 未在预期时间内退出")

    def kill(self) -> None:
        self.proc.kill()
        self.proc.wait()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sidecar", default=None)
    parser.add_argument("--python-chunking", default=DEFAULT_CHUNKING)
    args = parser.parse_args()
    sidecar = resolve_sidecar(args.sidecar)
    module = load_chunking(Path(args.python_chunking))
    checks: list[tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str = "") -> None:
        checks.append((name, ok, detail))
        print(f"[{'PASS' if ok else 'FAIL'}] {name}{(' :: ' + detail) if detail else ''}")

    # 1. 流水线请求 + 与 Python 结果比对 + stdout 纯净性
    try:
        c = Conn(sidecar)
        c.hello()
        texts = ["第一段\n第二段\n\n第三段", "她笑了😂，說：「這樣也好。」\n門外傳來腳步聲🚶\n\n他沒有回頭。", ""]
        params = [{"text": t, "chunk_size": 12, "chunk_overlap": 3} for t in texts]
        for p in params:
            c.send_obj({"method": "chunk.split", "params": p})
        c.send_obj({"method": "health", "params": None})
        c.send_obj({"method": "version", "params": None})
        outputs = [c.recv() for _ in range(5)]
        same = True
        for p, out in zip(params, outputs[:3]):
            expected = module.RecursiveCharacterChunker(
                chunk_size=p["chunk_size"], chunk_overlap=p["chunk_overlap"]
            ).split_text(p["text"])
            if out.get("chunks") != expected:
                same = False
        record("流水线 5 帧按序响应且 chunk.split 与 Python 一致", same and outputs[3].get("status") == "ok" and outputs[4].get("protocol_version") == 1)
        c.close_stdin()
        code = c.wait_exit()
        extra = []
        while not c.queue.empty():
            item = c.queue.get_nowait()
            if item is not None:
                extra.append(item)
        record("EOF 后正常退出且 stdout 无多余字节", code == 0 and not extra, f"exit={code} extra={extra[:2]}")
    except AssertionError as exc:
        record("流水线/EOF 场景", False, str(exc))

    # 2. 非法参数/未知方法后连接仍存活
    try:
        c = Conn(sidecar)
        c.hello()
        bad = [
            {"method": "chunk.split", "params": {"text": "x"}},
            {"method": "chunk.split", "params": {"text": "x", "chunk_size": -1, "chunk_overlap": 0}},
            {"method": "chunk.split", "params": {"text": "x", "chunk_size": 1.5, "chunk_overlap": 0}},
            {"method": "chunk.split", "params": {"text": "x", "chunk_size": "5", "chunk_overlap": 0}},
            {"method": "nope", "params": None},
        ]
        for item in bad:
            c.send_obj(item)
        errs = [c.recv() for _ in bad]
        codes = [e.get("code") for e in errs]
        want = ["invalid_params", "invalid_params", "invalid_params", "invalid_params", "unknown_method"]
        c.send_obj({"method": "health", "params": None})
        alive = c.recv().get("status") == "ok"
        record("非法参数/未知方法返回错误码且连接存活", codes == want and alive, f"codes={codes} alive={alive}")
        c.close_stdin()
        record("非法请求后关闭仍 exit 0", c.wait_exit() == 0)
    except AssertionError as exc:
        record("非法参数场景", False, str(exc))

    # 3. 握手前请求 / 坏 hello / 版本不匹配
    for label, first, expect_code, expect_exit in [
        ("未握手直接请求", {"method": "health", "params": None}, "handshake_required", 1),
        ("坏 hello", {"protocol_version": "bad", "client": "x"}, "invalid_hello", 1),
        ("版本不匹配", {"protocol_version": 999, "client": "x"}, "version_mismatch", 0),
    ]:
        c = Conn(sidecar)
        c.send_obj(first)
        err = c.recv()
        code = c.wait_exit()
        record(f"握手异常: {label} -> {expect_code}", err.get("code") == expect_code and code == expect_exit, f"code={code}")

    # 4. 坏 JSON / 超大帧头 / 0xFFFFFFFF 帧头
    for label, payload in [("坏 JSON 帧", b"{not json"), ("超大帧头(仅头部)", None), ("0xFFFFFFFF 帧头", b"\xff\xff\xff\xff")]:
        try:
            c = Conn(sidecar)
            c.hello()
            if payload is None:
                c.proc.stdin.write(struct.pack(">I", MAX_FRAME_BYTES + 1))
                c.proc.stdin.flush()
            elif payload == b"\xff\xff\xff\xff":
                c.proc.stdin.write(payload)
                c.proc.stdin.flush()
            else:
                c.send_raw(payload)
            err = c.recv()
            ok = err.get("code") == "invalid_frame"
            record(f"帧异常: {label}", ok, f"message={str(err.get('message'))[:60]}")
            c.close_stdin()
        except AssertionError as exc:
            record(f"帧异常: {label}", False, str(exc))

    # 5. 大报文（约 140KB 文本，低于 16MiB 帧上限）与 Python 结果一致
    try:
        c = Conn(sidecar)
        c.hello()
        big_text = ("她推开门，屋里没有开灯。\n\n远处传来钟声！\n" * 2500).strip()
        c.send_obj({"method": "chunk.split", "params": {"text": big_text, "chunk_size": 800, "chunk_overlap": 100}})
        out = c.recv(timeout=30.0)
        expected = module.RecursiveCharacterChunker(chunk_size=800, chunk_overlap=100).split_text(big_text)
        record("大报文(~140KB 文本)分块与 Python 一致", out.get("chunks") == expected, f"chunks={len(out.get('chunks', []))}")
        c.close_stdin()
        record("大报文后正常退出", c.wait_exit() == 0)
    except AssertionError as exc:
        record("大报文场景", False, str(exc))

    # 6. 握手前直接 EOF / 握手后直接 EOF / 强制 kill
    try:
        c = Conn(sidecar)
        c.close_stdin()
        code = c.wait_exit()
        record("握手前 EOF 干净退出且无输出", code == 0 and c.queue.get_nowait() is None, f"exit={code}")
    except AssertionError as exc:
        record("握手前 EOF 场景", False, str(exc))
    try:
        c = Conn(sidecar)
        c.hello()
        c.close_stdin()
        code = c.wait_exit()
        record("握手后 EOF 干净退出", code == 0, f"exit={code}")
    except AssertionError as exc:
        record("握手后 EOF 场景", False, str(exc))
    try:
        c = Conn(sidecar)
        c.hello()
        c.kill()
        record("强制 kill 不挂起", True)
    except Exception as exc:  # noqa: BLE001
        record("强制 kill 不挂起", False, repr(exc))

    failed = [name for name, ok, _ in checks if not ok]
    print(f"SUMMARY: {len(checks) - len(failed)}/{len(checks)} passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
