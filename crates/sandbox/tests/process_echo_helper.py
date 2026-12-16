# -*- coding: utf-8 -*-
"""Phase 5 进程沙箱测试子进程（帧协议插件替身）。

协议与 ProcessSandbox 约定一致：4 字节大端长度 + JSON；
- method=plugin.invoke 且 payload.mode=echo 时回 {"ok": true, "echo": payload}；
- payload.mode=hang 时不回包（触发超时 kill）；
- payload.mode=alloc 时分配大字节串并 hold（触发内存上限，须配合小 memory_bytes）。
"""
from __future__ import annotations
import json, struct, sys, time

def read_exact(stream, n):
    data = b""
    while len(data) < n:
        chunk = stream.read(n - len(data))
        if not chunk:
            return None
        data += chunk
    return data

def main() -> int:
    inp = sys.stdin.buffer
    out = sys.stdout.buffer
    hold = []
    while True:
        header = read_exact(inp, 4)
        if header is None:
            return 0
        (length,) = struct.unpack(">I", header)
        payload = json.loads(read_exact(inp, length).decode("utf-8"))
        params = payload.get("params") or {}
        inner = params.get("payload") or {}
        mode = inner.get("mode", "echo") if isinstance(inner, dict) else "echo"
        if mode == "hang":
            time.sleep(60)
            continue
        if mode == "alloc":
            hold.append(bytearray(64 * 1024 * 1024))
            time.sleep(2)
            resp = {"ok": True, "allocated_mb": 64}
        else:
            resp = {"ok": True, "echo": inner}
        body = json.dumps(resp).encode("utf-8")
        out.write(struct.pack(">I", len(body)) + body)
        out.flush()


if __name__ == '__main__':
    raise SystemExit(main())