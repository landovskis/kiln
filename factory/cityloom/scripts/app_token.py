#!/usr/bin/env python3
"""An installation token of CityLoom's GitHub App (about an hour), for GH_TOKEN.

    app_token.py    prints the token

The App is `app` of .github/issue-flow.json, in the checkout this is run from. .claude/agents/integrate.md opens the integration pull request as the App,
never as the person, so that the person can approve it. Exit 0 on success; 1 with every problem listed otherwise.
Standard library and the openssl command only.
"""

from __future__ import annotations

import base64
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Callable, List, Optional, Tuple


class ConfigError(Exception):
    def __init__(self, problems: List[str]):
        super().__init__("; ".join(problems))
        self.problems = problems


def load_app(root: Optional[Path] = None) -> dict:
    """`app` of the issue flow of the checkout at `root`, else of the one in the working directory."""
    path = (Path.cwd() if root is None else Path(root)) / ".github" / "issue-flow.json"
    try:
        app = json.loads(path.read_text(encoding="utf-8"))["app"]
        app_id, installation, key = app.get("id"), app.get("installationId"), app.get("privateKeyPath")
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as why:
        raise ConfigError([f"cannot read `app` of {path}: {why!r}"]) from why
    problems: List[str] = []
    for name, value in (("app.id", app_id), ("app.installationId", installation)):
        if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
            problems.append(f"{name} must be a whole number above 0")
    if not isinstance(key, str) or not key.startswith("/"):
        problems.append("app.privateKeyPath must be an absolute path")
    if problems:
        raise ConfigError(problems)
    return app


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _json_part(value: dict) -> str:
    return _b64url(json.dumps(value, separators=(",", ":")).encode("utf-8"))


def app_jwt(app_id: int, key_path: str, now: Optional[int] = None) -> str:
    """A GitHub App JWT: RS256, backdated 60 seconds for clock drift, valid ten minutes less the backdating."""
    now = int(time.time()) if now is None else now
    signing_input = f"{_json_part({'alg': 'RS256', 'typ': 'JWT'})}.{_json_part({'iat': now - 60, 'exp': now + 540, 'iss': app_id})}"
    signed = subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", key_path], input=signing_input.encode("ascii"), capture_output=True
    )
    if signed.returncode != 0:
        raise ConfigError([f"cannot sign with the App's private key {key_path}: {signed.stderr.decode().strip()}"])
    return f"{signing_input}.{_b64url(signed.stdout)}"


Post = Callable[[str, dict], Tuple[int, str]]


def _post(url: str, headers: dict) -> Tuple[int, str]:
    request = urllib.request.Request(url, data=b"", headers=headers, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            return answer.status, answer.read().decode("utf-8")
    except urllib.error.HTTPError as answer:
        return answer.code, answer.read().decode("utf-8", "replace")


def installation_token(app: dict, post: Post = _post, now: Optional[int] = None) -> str:
    key_path = app["privateKeyPath"]
    if not Path(key_path).is_file():
        raise ConfigError([f"cannot read the App's private key at {key_path}"])
    jwt = app_jwt(app["id"], key_path, now)
    status, body = post(
        f"https://api.github.com/app/installations/{app['installationId']}/access_tokens",
        {
            "Authorization": f"Bearer {jwt}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "cityloom-integrate",
        },
    )
    if status != 201:
        raise ConfigError([f"GitHub refused to mint an installation token: HTTP {status} {body[:200]}"])
    token = json.loads(body).get("token")
    if not isinstance(token, str):
        raise ConfigError(["GitHub's answer has no token"])
    return token


def main(argv: Optional[List[str]] = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if argv:
        print("usage: app_token.py", file=sys.stderr)
        return 1
    try:
        print(installation_token(load_app()))
    except ConfigError as error:
        for problem in error.problems:
            print(problem, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
