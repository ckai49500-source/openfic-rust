# -*- coding: utf-8 -*-
"""生成合成边界用例（fixtures/synthetic/*.txt）。

所有用例均为**合成文本**，不含任何真实稿件，可安全提交到公开仓库。
字节级确定性：重复运行得到完全相同的文件。
"""

from __future__ import annotations

import argparse
from pathlib import Path

PARAGRAPHS = [
    "她推开门，屋里没有开灯。",
    "窗帘缝里透进一线光。",
    "他站在门口，没有动。",
    "远处传来钟声。",
    "她回头看了他一眼。",
    "他终于开口。",
]

CASES: dict[str, bytes] = {
    "empty": b"",
    "single_paragraph_short": "她推开门，屋里没有开灯。".encode("utf-8"),
    "single_newline_paragraphs": "\n".join(PARAGRAPHS).encode("utf-8"),
    "double_newline_paragraphs": "\n\n".join(PARAGRAPHS).encode("utf-8"),
    "mixed_separators": "第一段\n第二段\n\n第三段\n\n\n第四段".encode("utf-8"),
    "crlf_paragraphs": "\r\n".join(PARAGRAPHS).encode("utf-8"),
    "long_paragraph": ("他站在门口，手里的钥匙已经攥得发潮。" * 20).encode("utf-8"),
    "overlap_boundary": "段落A内容\n\n段落B内容".encode("utf-8"),
    "cjk_emoji": "她笑了😂，說：「這樣也好。」\n門外傳來腳步聲🚶\n\n他沒有回頭。".encode("utf-8"),
    "trailing_whitespace": "第一段  \n\t第二段\t\n\n  第三段  ".encode("utf-8"),
    "blank_lines_only": "\n\n\n   \n\n".encode("utf-8"),
    # 覆盖配置钳制：chunk_overlap(99) 超过 chunk_size(5)，Python 侧钳制为 chunk_size-1=4
    "config_clamp": "段落一\n段落二".encode("utf-8"),
}


def main() -> None:
    parser = argparse.ArgumentParser(description="生成合成边界用例")
    parser.add_argument(
        "--out",
        default=str(Path(__file__).resolve().parent.parent / "fixtures" / "synthetic"),
        help="输出目录（默认 fixtures/synthetic）",
    )
    args = parser.parse_args()

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)

    for name, data in CASES.items():
        target = out_dir / f"{name}.txt"
        target.write_bytes(data)
        print(f"  + {target.name} ({len(data)} bytes)")

    print(f"已生成 {len(CASES)} 个合成用例 -> {out_dir}")


if __name__ == "__main__":
    main()
