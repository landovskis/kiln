#!/usr/bin/env python3
"""The reading of Rust source that the gates share: which of its text is code, and which items are built only for tests.

Read with a tokenizer (`code_mask`), not by parsing Rust. Standard library only.
"""

from __future__ import annotations

import re
from typing import List, Optional, Tuple


_RAW = re.compile(r"b?r(#*)\"")


def code_mask(src: str) -> List[bool]:
    """True for each character of Rust code, False inside comments, strings and character literals."""
    mask = [True] * len(src)
    i, n = 0, len(src)

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, n)):
            mask[k] = False

    while i < n:
        c = src[i]
        if src.startswith("//", i):
            end = src.find("\n", i)
            end = n if end < 0 else end
            blank(i, end)
            i = end
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c in "br" and _RAW.match(src, i) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            raw = _RAW.match(src, i)
            close = '"' + raw.group(1)
            end = src.find(close, raw.end())
            end = n if end < 0 else end + len(close)
            blank(i, end)
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i, j + 1)
            i = j + 1
        elif c == "'":
            if i + 1 < n and src[i + 1] == "\\":
                end = src.find("'", i + 2)
                end = n if end < 0 else end + 1
                blank(i, end)
                i = end
            elif i + 2 < n and src[i + 2] == "'":
                blank(i, i + 3)
                i += 3
            else:
                i += 1  # a lifetime
        else:
            i += 1
    return mask


def item_end(src: str, mask: List[bool], start: int) -> int:
    """Where the item that starts at `start` (an attribute, then the item) ends: its closing brace or semicolon."""
    depth, j = 0, start
    while j < len(src):
        if mask[j]:
            ch = src[j]
            if ch in "{[(":
                depth += 1
            elif ch in "}])":
                depth -= 1
                if depth == 0 and ch == "}":
                    return j + 1
            elif ch == ";" and depth == 0:
                return j + 1
        j += 1
    return j


_CFG = re.compile(r"#\[cfg\((.*?)\)\]", re.S)


def _top_args(text: str) -> List[str]:
    args, depth, cur = [], 0, ""
    for ch in text:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            args.append(cur.strip())
            cur = ""
        else:
            cur += ch
    args.append(cur.strip())
    return args


def is_test_cfg(condition: str) -> bool:
    """Exactly `test`, or `all(…)` with `test` among its own arguments: code built only for tests. `any(test, …)` is
    product code (a fake provider built for tests and for a feature), and so is `not(test)`."""
    condition = condition.strip()
    if condition == "test":
        return True
    found = re.fullmatch(r"all\s*\((.*)\)", condition, re.S)
    return bool(found) and "test" in _top_args(found.group(1))


def test_items(src: str, mask: Optional[List[bool]] = None) -> List[Tuple[int, int]]:
    """The spans of the items built only for tests (`is_test_cfg`), from the attribute to the item's end."""
    mask = mask or code_mask(src)
    spans: List[Tuple[int, int]] = []
    for found in _CFG.finditer(src):
        if not mask[found.start()] or not is_test_cfg(found.group(1)):
            continue
        if spans and found.start() < spans[-1][1]:
            continue  # inside an item already counted
        spans.append((found.start(), item_end(src, mask, found.end())))
    return spans
