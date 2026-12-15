# -*- coding: utf-8 -*-
"""通过 GitHub Git Data API 推送当前分支（绕开本机 git push 网络限制）。

用法:
    python tools/push_via_api.py --dry-run          # 只做本地对象重建校验，不联网、不需要 token
    GITHUB_TOKEN=... python tools/push_via_api.py   # 真正推送（仅快进，绝不 force）

鉴权: 从环境变量 GITHUB_TOKEN（或 GH_TOKEN）读取，不落盘、不回显。
      经典 PAT 需 repo 权限；fine-grained PAT 需本仓库 Contents: Read and write。
约束: 按本地提交原样重建 blob/tree/commit；每个对象返回 SHA 必须与本地一致才更新 ref。
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CURL = shutil.which("curl.exe") or shutil.which("curl") or "curl"
IDENT_RE = re.compile(r"^(.*) <([^>]*)> (\d+) ([+-]\d{4})$")


class ApiError(Exception):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(f"HTTP {status}: {message}")
        self.status = status
        self.message = message


def die(msg: str, code: int = 1) -> None:
    print(f"[push-api] 失败: {msg}", file=sys.stderr)
    raise SystemExit(code)


def git(*args: str, binary: bool = False):
    proc = subprocess.run(["git", "-C", str(REPO_ROOT), *args], capture_output=True)
    if proc.returncode != 0:
        die(f"git {' '.join(args)} 出错: {proc.stderr.decode('utf-8', 'replace').strip()}")
    out = proc.stdout
    return out if binary else out.decode("utf-8")


def api(method: str, path: str, token: str | None, payload: dict | None = None, timeout: int = 90):
    """调用 GitHub API。token 只经 stdin 传给 curl（--header @-），不出现在命令行。"""
    url = "https://api.github.com" + path
    args = [
        CURL, "-sS", "--ssl-no-revoke", "-m", str(timeout), "-X", method,
        "-H", "User-Agent: openfic-rust-push-helper",
        "-H", "Accept: application/vnd.github+json",
        "-H", "X-GitHub-Api-Version: 2022-11-28",
    ]
    stdin = b""
    tmp = None
    if token:
        args += ["--header", "@-"]
        stdin = f"Authorization: Bearer {token}\r\n".encode("utf-8")
    if payload is not None:
        fd, tmp = tempfile.mkstemp(prefix="openfic-push-", suffix=".json")
        with os.fdopen(fd, "wb") as fh:
            fh.write(json.dumps(payload, ensure_ascii=False).encode("utf-8"))
        args += ["--data-binary", "@" + tmp]
    args += ["-o", "-", "-w", "\n%{http_code}", url]
    try:
        proc = subprocess.run(args, input=stdin, capture_output=True)
    finally:
        if tmp:
            os.unlink(tmp)
    if proc.returncode != 0:
        die(f"{method} {path} 网络错误: {proc.stderr.decode('utf-8', 'replace').strip()}")
    raw = proc.stdout
    sep = raw.rfind(b"\n")
    if sep < 0:
        die(f"{method} {path} 响应异常（无状态码）")
    body = raw[:sep].decode("utf-8", "replace")
    code_txt = raw[sep + 1:].decode("ascii", "replace").strip()
    status = int(code_txt) if code_txt.isdigit() else 0
    try:
        data = json.loads(body) if body.strip() else None
    except json.JSONDecodeError:
        data = None
    if not 200 <= status < 300:
        message = data.get("message") if isinstance(data, dict) else body[:200].strip()
        raise ApiError(status, message or "unknown")
    return data


def blob_sha(data: bytes) -> str:
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def parse_ls_tree(raw: bytes) -> list[tuple[str, str, str, str]]:
    entries = []
    for record in raw.split(b"\0"):
        if not record:
            continue
        meta, path = record.split(b"\t", 1)
        mode, typ, sha = meta.decode("ascii").split(" ")
        entries.append((mode, typ, sha, path.decode("utf-8")))
    return entries


def compute_tree_sha(entries: list[tuple[str, str, str, str]]) -> str:
    """按 git 规则重建嵌套 tree 对象并计算 SHA-1（用于校验 API 载荷）。"""
    root: dict = {}
    for mode, typ, sha, path in entries:
        parts = path.split("/")
        node = root
        for part in parts[:-1]:
            node = node.setdefault(part, {})
        node[parts[-1]] = (mode, typ, sha)

    def build(node: dict) -> str:
        items = []
        for name, value in node.items():
            name_bytes = name.encode("utf-8")
            if isinstance(value, dict):
                sub_sha = build(value)
                key = name_bytes + b"/"
                body = b"40000 " + name_bytes + b"\0" + bytes.fromhex(sub_sha)
            else:
                mode, _typ, sha = value
                key = name_bytes
                body = mode.encode("ascii") + b" " + name_bytes + b"\0" + bytes.fromhex(sha)
            items.append((key, body))
        items.sort(key=lambda item: item[0])
        raw = b"".join(body for _, body in items)
        return hashlib.sha1(b"tree %d\0" % len(raw) + raw).hexdigest()

    return build(root)


def parse_ident(line: str) -> tuple[dict, str]:
    match = IDENT_RE.match(line)
    if not match:
        die(f"无法解析身份行: {line!r}")
    name, email, epoch_s, tz = match.groups()
    epoch = int(epoch_s)
    sign = 1 if tz[0] == "+" else -1
    offset = timedelta(hours=sign * int(tz[1:3]), minutes=sign * int(tz[3:5]))
    local = datetime.fromtimestamp(epoch, timezone(offset))
    date = local.strftime("%Y-%m-%dT%H:%M:%S") + tz[:3] + ":" + tz[3:]
    return {"name": name, "email": email, "date": date}, line


def parse_commit(sha: str) -> dict:
    raw = git("cat-file", "commit", sha, binary=True)
    if hashlib.sha1(b"commit %d\0" % len(raw) + raw).hexdigest() != sha:
        die(f"本地 commit 对象校验异常: {sha}")
    head, sep, message_bytes = raw.partition(b"\n\n")
    if not sep:
        die(f"commit {sha} 缺少消息体")
    lines = head.decode("utf-8").split("\n")
    tree = ""
    parents: list[str] = []
    author: dict | None = None
    committer: dict | None = None
    author_line = ""
    committer_line = ""
    for line in lines:
        if line.startswith("tree "):
            tree = line[5:]
        elif line.startswith("parent "):
            parents.append(line[7:])
        elif line.startswith("author "):
            author, author_line = parse_ident(line[7:])
        elif line.startswith("committer "):
            committer, committer_line = parse_ident(line[10:])
        else:
            die(f"commit {sha} 含未支持的头字段（如 gpgsig/encoding），无法保证 SHA 一致: {line.split(' ', 1)[0]}")
    if not tree or author is None or committer is None:
        die(f"commit {sha} 头字段不完整")
    message = message_bytes.decode("utf-8")
    rebuilt = (
        f"tree {tree}\n"
        + "".join(f"parent {p}\n" for p in parents)
        + f"author {author_line}\ncommitter {committer_line}\n\n"
        + message
    ).encode("utf-8")
    if hashlib.sha1(b"commit %d\0" % len(rebuilt) + rebuilt).hexdigest() != sha:
        die(f"commit {sha} 本地重建 SHA 不一致")
    return {
        "sha": sha,
        "tree": tree,
        "parents": parents,
        "author": author,
        "committer": committer,
        "message": message,
    }


def collect_objects(remote_sha: str, head: str) -> tuple[list[dict], dict[str, bytes], dict[str, list]]:
    commit_shas = git("rev-list", "--reverse", f"{remote_sha}..{head}").split()
    commits: list[dict] = []
    blobs: dict[str, bytes] = {}
    trees: dict[str, list] = {}
    for sha in commit_shas:
        commit = parse_commit(sha)
        entries = parse_ls_tree(git("ls-tree", "-r", "-z", sha, binary=True))
        computed = compute_tree_sha(entries)
        if computed != commit["tree"]:
            die(f"commit {sha} 的 tree 重建校验失败: 本地={commit['tree']} 重建={computed}")
        trees[sha] = entries
        for _mode, typ, bsha, _path in entries:
            if typ == "blob" and bsha not in blobs:
                data = git("cat-file", "blob", bsha, binary=True)
                if blob_sha(data) != bsha:
                    die(f"blob {bsha} 本地校验失败")
                blobs[bsha] = data
        commits.append(commit)
    return commits, blobs, trees


def main() -> None:
    parser = argparse.ArgumentParser(description="通过 GitHub Git Data API 快进推送当前分支")
    parser.add_argument("--dry-run", action="store_true", help="只做本地对象重建校验，不联网")
    parser.add_argument("--branch", default=None, help="目标分支（默认当前分支）")
    parser.add_argument("--remote-sha", default=None, help="dry-run 时的远端基线 SHA（默认 origin/<branch>）")
    args = parser.parse_args()

    head = git("rev-parse", "HEAD").strip()
    branch = args.branch or git("rev-parse", "--abbrev-ref", "HEAD").strip()
    remote_url = git("remote", "get-url", "origin").strip()
    match = re.match(r"^https?://github\.com/([^/]+)/([^/]+?)(?:\.git)?$", remote_url)
    if not match:
        die(f"无法从 origin 解析 GitHub owner/repo: {remote_url}")
    owner, repo = match.groups()

    if args.dry_run:
        remote_sha = args.remote_sha or git("rev-parse", f"origin/{branch}").strip()
    else:
        token = (os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or "").strip()
        if not token:
            die("未设置 GITHUB_TOKEN 环境变量。请通过私密输入框提供具备该仓库写权限的 PAT。", 2)
        try:
            ref = api("GET", f"/repos/{owner}/{repo}/git/ref/heads/{branch}", token)
        except ApiError as err:
            die(f"读取远端分支 {branch} 失败: {err}")
        remote_sha = ref["object"]["sha"]

    if remote_sha == head:
        print(f"[push-api] 远端 {branch} 已是 {head}，无需推送。")
        return
    check = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "cat-file", "-e", f"{remote_sha}^{{commit}}"],
        capture_output=True,
    )
    if check.returncode != 0:
        die(f"远端存在本地没有的提交 {remote_sha}，请先同步后再推送（不做强制推送）。")
    ancestor = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "merge-base", "--is-ancestor", remote_sha, head],
        capture_output=True,
    )
    if ancestor.returncode != 0:
        die(f"远端 {remote_sha} 不是本地 HEAD 的祖先，非快进，拒绝推送。")

    commits, blobs, trees = collect_objects(remote_sha, head)
    if not commits:
        print("[push-api] 没有需要推送的新提交。")
        return
    print(
        f"[push-api] 待推送 {len(commits)} 个提交 {remote_sha[:7]}..{head[:7]}；"
        f"新 blob {len(blobs)} 个，tree {len(trees)} 个（本地重建校验通过）"
    )
    if args.dry_run:
        for commit in commits:
            print(f"[push-api]   commit {commit['sha']} tree={commit['tree']} parents={len(commit['parents'])}")
        print("[push-api] dry-run OK（未联网、未修改任何远端状态）")
        return

    # 创建 blob，校验返回 SHA 与本地一致
    for bsha, data in blobs.items():
        resp = api(
            "POST",
            f"/repos/{owner}/{repo}/git/blobs",
            token,
            {"content": base64.b64encode(data).decode("ascii"), "encoding": "base64"},
        )
        if resp.get("sha") != bsha:
            die(f"blob SHA 不一致: 本地={bsha} 远端={resp.get('sha')}")
        print(f"[push-api] blob {bsha[:12]} 已创建")

    # 按从旧到新创建 tree / commit
    for commit in commits:
        entries = trees[commit["sha"]]
        tree_payload = [
            {"path": path, "mode": mode, "type": typ, "sha": sha}
            for mode, typ, sha, path in entries
        ]
        resp = api(
            "POST",
            f"/repos/{owner}/{repo}/git/trees",
            token,
            {"tree": tree_payload},
        )
        if resp.get("sha") != commit["tree"]:
            die(f"tree SHA 不一致: 本地={commit['tree']} 远端={resp.get('sha')}")
        resp = api(
            "POST",
            f"/repos/{owner}/{repo}/git/commits",
            token,
            {
                "message": commit["message"],
                "tree": commit["tree"],
                "parents": commit["parents"],
                "author": commit["author"],
                "committer": commit["committer"],
            },
        )
        if resp.get("sha") != commit["sha"]:
            die(f"commit SHA 不一致: 本地={commit['sha']} 远端={resp.get('sha')}")
        print(f"[push-api] commit {commit['sha'][:12]} 已创建")

    # 仅快进更新 ref
    api(
        "PATCH",
        f"/repos/{owner}/{repo}/git/refs/heads/{branch}",
        token,
        {"sha": head, "force": False},
    )
    verified = api("GET", f"/repos/{owner}/{repo}/git/ref/heads/{branch}", token)
    final_sha = verified["object"]["sha"]
    if final_sha != head:
        die(f"推送后校验失败: 远端={final_sha} 期望={head}")
    subprocess.run(
        ["git", "-C", str(REPO_ROOT), "update-ref", f"refs/remotes/origin/{branch}", head],
        capture_output=True,
    )
    print(f"[push-api] PUSH OK {branch} -> {final_sha}")


if __name__ == "__main__":
    main()
