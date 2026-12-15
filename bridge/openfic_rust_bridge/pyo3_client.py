# -*- coding: utf-8 -*-
"""openfic-chunking 的 PyO3 进程内扩展客户端（按文件路径加载，避免依赖 site-packages 安装）。"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import os
import sys
from pathlib import Path

MODULE_NAME = "openfic_chunking_pyo3"
REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def candidate_search_dirs():
    # bridge/_pyo3 优先，便于在已配置 PYTHONPATH 时直接 import
    # __file__ 在 bridge/openfic_rust_bridge/，仓库根为上两级，bridge/_pyo3 在上一级
    yield Path(__file__).resolve().parent.parent / "_pyo3"
    yield REPO_ROOT / "target" / "release"
    yield REPO_ROOT / "target" / "debug"


def find_pyo3_module_path(search_dirs=None):
    """查找 openfic_chunking_pyo3*.pyd（或 .so）。已在 sys.path 时先尝试常规 import。"""
    dirs = [Path(p) for p in search_dirs] if search_dirs is not None else list(candidate_search_dirs())
    for directory in dirs:
        if not directory.exists():
            continue
        for pattern in ("openfic_chunking_pyo3*.pyd", "openfic_chunking_pyo3*.so"):
            matches = sorted(directory.glob(pattern))
            for match in matches:
                if match.is_file():
                    return match
    return None


def default_pyo3_module_path():
    env = os.environ.get("OPENFIC_RUST_PYO3")
    if env:
        return Path(env)
    found = find_pyo3_module_path()
    if found is not None:
        return found
    # 返回期望路径（不存在时由 Pyo3Client 报错）
    exe_suffix = ".pyd" if os.name == "nt" else ".so"
    return REPO_ROOT / "target" / "release" / f"openfic_chunking_pyo3{exe_suffix}"


_LOADED_MODULE = None


def load_pyo3_module(path):
    global _LOADED_MODULE
    if _LOADED_MODULE is not None:
        return _LOADED_MODULE
    if MODULE_NAME in sys.modules:
        _LOADED_MODULE = sys.modules[MODULE_NAME]
        return _LOADED_MODULE
    path = Path(path)
    if path.is_dir():
        found = find_pyo3_module_path([path])
        if found is None:
            raise ImportError(f"目录中未找到 openfic_chunking_pyo3 扩展: {path}")
        path = found
    if not path.exists():
        raise ImportError(f"pyo3 扩展文件不存在: {path}")
    spec = importlib.util.spec_from_file_location(MODULE_NAME, path)
    if spec is None or spec.loader is None:
        loader = importlib.machinery.ExtensionFileLoader(MODULE_NAME, str(path))
        spec = importlib.util.spec_from_loader(MODULE_NAME, loader, origin=str(path))
    if spec is None or spec.loader is None:
        raise ImportError(f"无法加载 pyo3 扩展: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    sys.modules[MODULE_NAME] = module
    _LOADED_MODULE = module
    return module


class Pyo3Client:
    """进程内 PyO3 客户端，接口与 SidecarClient.chunk_split 一致。"""

    def __init__(self, module_path=None):
        self.module_path = Path(module_path) if module_path is not None else default_pyo3_module_path()
        self._module = load_pyo3_module(self.module_path)

    def chunk_split(self, text: str, chunk_size: int, chunk_overlap: int):
        result = self._module.chunk_split(text, int(chunk_size), int(chunk_overlap))
        chunks = list(result["chunks"])
        separator = result["separator"]
        if not all(isinstance(chunk, str) for chunk in chunks):
            raise TypeError("pyo3 返回的 chunks 不是字符串列表")
        return chunks, separator

    def close(self) -> None:
        # 进程内模块无需关闭；保留与 SidecarClient 对齐的接口
        pass
