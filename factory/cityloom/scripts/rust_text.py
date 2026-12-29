#!/usr/bin/env python3
"""The reading of Rust source that the gates share: which of its text is code, and which items are built only for tests.

Read with a tokenizer (`code_mask`), not by parsing Rust. Standard library only.
"""

from __future__ import annotations

import re
from typing import List, Optional, Tuple


_RAW = re.compile(r"[bc]?r(#*)\"")  # r"..", br"..", cr".." (C strings: Rust 1.77)


def code_mask(src: str, strings: bool = True) -> List[bool]:
    """True for each character of Rust code, False inside comments, strings and character literals (with `strings` False,
    only inside comments: a string is read as it is, but never as a comment)."""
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
        elif c in "bcr" and _RAW.match(src, i) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            raw = _RAW.match(src, i)
            close = '"' + raw.group(1)
            end = src.find(close, raw.end())
            end = n if end < 0 else end + len(close)
            if strings:
                blank(i, end)
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            if strings:
                blank(i, j + 1)
            i = j + 1
        elif c == "'":
            if i + 1 < n and src[i + 1] == "\\":
                end = src.find("'", i + 2)
                end = n if end < 0 else end + 1
                if strings:
                    blank(i, end)
                i = end
            elif i + 2 < n and src[i + 2] == "'":
                if strings:
                    blank(i, i + 3)
                i += 3
            else:
                i += 1  # a lifetime
        else:
            i += 1
    return mask


def without_comments(src: str) -> str:
    """The source with every comment blanked (its newlines kept, so the text keeps its length and lines) and strings left as
    they are: what a rule that reads code and its string arguments must read, so that a comment cannot hide, nor feign, a name."""
    mask = code_mask(src, strings=False)
    return "".join(c if keep or c == "\n" else " " for c, keep in zip(src, mask))


def item_end(src: str, mask: List[bool], start: int) -> int:
    """Where the item that starts at `start` (an attribute, then the item) ends: its closing brace or semicolon. Never
    past the block it is in: a closing bracket that nothing in the item opened ends it, before the bracket (a field of a
    struct, which has no `;` of its own, ends where the struct does)."""
    depth, j = 0, start
    while j < len(src):
        if mask[j]:
            ch = src[j]
            if ch in "{[(":
                depth += 1
            elif ch in "}])":
                if depth == 0:
                    return j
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


def leading_attributes(src: str, mask: List[bool], pos: int, end: Optional[int] = None) -> Tuple[List[str], int]:
    """The attributes (`#[…]`, `#![…]`) that start at `pos` or after the blanks and comments there, each as written, and
    where the first thing that is none of those starts."""
    end = len(src) if end is None else end
    found: List[str] = []
    while pos < end:
        if src[pos].isspace():
            pos += 1
        elif not mask[pos] and src[pos] == "/":  # a comment
            while pos < end and not mask[pos]:
                pos += 1
        elif mask[pos] and src[pos] == "#" and re.match(r"#\s*!?\s*\[", src[pos : pos + 16]):
            start, depth = pos, 0
            pos = src.index("[", pos)
            while pos < end:
                if mask[pos] and src[pos] in "[]":
                    depth += 1 if src[pos] == "[" else -1
                pos += 1
                if depth == 0:
                    break
            found.append(src[start:pos])
        else:
            break
    return found, pos


# What an attribute can be on and still be on an item: not a statement, an expression, nor a field of a struct or of a
# struct literal (`#[cfg(test)] return true;`, `#[cfg(test)] let x = 4;`, `#[cfg(test)] field: 1,`), which stay in the
# product's code whatever the attribute says.
_ITEM = re.compile(
    r"""(?:pub(?:\s*\([^)]*\))?\s+)?
        (?:(?:default|unsafe|async|const|extern(?:\s+"[^"]*")?)\s+)*
        (?:(?:fn|mod|impl|use|struct|enum|trait|type|static|const|union|macro_rules\s*!|macro|extern\s+crate)\b(?!\s*:)
          |extern(?:\s+"[^"]*")?\s*\{)""",
    re.X,
)


def test_items(src: str, mask: Optional[List[bool]] = None, items_only: bool = False) -> List[Tuple[int, int]]:
    """The spans of the code built only for tests (`is_test_cfg`), from the attribute to its end, which is the end of its
    block at the latest (`item_end`). By default whatever the attribute is on: an item, a statement, an expression or a
    field. With `items_only`, items alone (`_ITEM`): a `#[cfg(test)]` on a statement, an expression or a field (`#[cfg(test)]
    return true;`) is then product code, which is how the tests gate reads a branch that may change only tests."""
    mask = mask or code_mask(src)
    spans: List[Tuple[int, int]] = []
    for found in _CFG.finditer(src):
        if not mask[found.start()] or not is_test_cfg(found.group(1)):
            continue
        if items_only and not _ITEM.match(src, leading_attributes(src, mask, found.end())[1]):
            continue
        if spans and found.start() < spans[-1][1]:
            continue  # inside an item already counted
        spans.append((found.start(), item_end(src, mask, found.end())))
    return spans
