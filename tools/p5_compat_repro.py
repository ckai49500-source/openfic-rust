# -*- coding: utf-8 -*-
"""Phase 5 主仓插件兼容复现脚本（入库，替代历史会话级临时脚本）。

用法（只读副本，不写主仓）：
  1. 把主仓 backend 的 app/、tests/plugins/、tests/conftest.py、tests/__init__.py、
     tests/model_registry.py、pyproject.toml 复制到 .tmp/p5-compat-repro/（脚本外的准备步）。
  2. 本机需 Python 3.12 解释器（与主仓 backend/.venv 的 cp312 ABI 对齐；可用 uv python install 3.12.16，
     装到 uv 管理目录，不写入本仓库）。
  3. jsonschema 若不在主仓 venv 中，装到 .tmp/p5-deps 临时目录（pip install --target），版本见下。

跑：
  OPENFIC_PY312=C:/.../python.exe  OPENFIC_MAIN_VENV=D:/.../backend/.venv  python tools/p5_compat_repro.py
说明：本脚本只拼装命令行并以 subprocess 调 pytest，不在本机预演；实际复跑请按上文环境说明执行并记录输出。"""
from __future__ import annotations
import os, subprocess, sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
PY = os.environ.get("OPENFIC_PY312", "")
MAIN_VENV = os.environ.get("OPENFIC_MAIN_VENV", "")
DST = REPO / ".tmp" / "p5-compat-repro"
DEPS = REPO / ".tmp" / "p5-deps"
TESTS = ["tests/plugins/test_host.py", "tests/plugins/test_declarative.py", "tests/plugins/test_legacy_regressions.py"]

def main() -> int:
    if not PY or not Path(PY).is_file():
        print("[p5-compat] 未设 OPENFIC_PY312 或文件不存在，请先准备 Python 3.12 解释器")
        return 2
    if not MAIN_VENV:
        print("[p5-compat] 未设 OPENFIC_MAIN_VENV（主仓 backend/.venv 路径）")
        return 2
    if not (DST / "tests").is_dir():
        print(f"[p5-compat] 副本不存在: {DST}，请先按本脚本头部说明准备只读副本")
        return 2
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"
    parts = [str(DEPS), str(Path(MAIN_VENV) / "Lib" / "site-packages"), str(DST)]
    env["PYTHONPATH"] = os.pathsep.join(p for p in parts if Path(p).exists())
    cmd = [PY, "-X", "utf8", "-m", "pytest", *TESTS, "-p", "no:cacheprovider", "-q"]
    print("[p5-compat] run:", " ".join(cmd))
    proc = subprocess.run(cmd, cwd=str(DST), env=env)
    print("[p5-compat] pytest_exit=", proc.returncode)
    return proc.returncode

if __name__ == "__main__":
    raise SystemExit(main())
