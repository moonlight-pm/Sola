#!/usr/bin/env python3
"""Antigravity (agy) lifecycle hook bridging edited UI files to `impeccable detect`.

- PostToolUse (write_file|edit_file): queues touched UI file paths in scratch.
- PreInvocation: drains queued UI paths, runs `impeccable detect --json`, and
  injects a compact systemMessage only when non-advisory warnings/errors fire.
Always fails open (`{}`) so tool execution is never blocked.
"""

import json
import os
import subprocess
import sys

UI_EXTS = (".html", ".css", ".scss", ".sass", ".less", ".tsx", ".jsx", ".vue", ".svelte", ".astro")
IMPECCABLE = os.path.expanduser("~/.agents/skills/impeccable/scripts/impeccable")


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj))
    sys.stdout.flush()


def queue_path(payload: dict) -> str:
    art = payload.get("artifactDirectoryPath") or "/tmp"
    d = os.path.join(art, "scratch")
    os.makedirs(d, exist_ok=True)
    return os.path.join(d, ".impeccable_pending.json")


def handle_post_tool(payload: dict) -> dict:
    if payload.get("error"):
        return {}
    tc = payload.get("toolCall") or {}
    args = tc.get("args") or {}
    path = args.get("Path") or args.get("path") or ""
    if not path or not path.lower().endswith(UI_EXTS) or not os.path.isfile(path):
        return {}

    qp = queue_path(payload)
    items = []
    if os.path.isfile(qp):
        try:
            with open(qp, "r", encoding="utf-8") as f:
                items = json.load(f)
        except Exception:
            items = []
    if path not in items:
        items.append(path)
    with open(qp, "w", encoding="utf-8") as f:
        json.dump(items, f)
    return {}


def handle_pre_invocation(payload: dict) -> dict:
    qp = queue_path(payload)
    if not os.path.isfile(qp):
        return {}
    try:
        with open(qp, "r", encoding="utf-8") as f:
            items = json.load(f)
    except Exception:
        items = []
    try:
        os.remove(qp)
    except OSError:
        pass

    files = [p for p in items if isinstance(p, str) and os.path.isfile(p)]
    if not files or not os.path.isfile(IMPECCABLE):
        return {}

    cwd = payload.get("cwd") or (payload.get("workspacePaths") or [None])[0] or os.path.dirname(files[0])
    try:
        proc = subprocess.run(
            [IMPECCABLE, "detect", "--json", *files],
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=10,
        )
    except Exception:
        return {}

    raw = (proc.stdout or "").strip()
    if not raw:
        return {}
    try:
        findings = json.loads(raw)
    except Exception:
        return {}
    if not isinstance(findings, list):
        return {}

    actionable = [f for f in findings if isinstance(f, dict) and not f.get("advisory", False)]
    if not actionable:
        return {}

    lines = [f"Impeccable design detector found {len(actionable)} issue(s) in edited UI files:"]
    for f in actionable[:6]:
        fname = os.path.basename(f.get("file") or "")
        rule = f.get("antipattern") or f.get("name") or "issue"
        sev = f.get("severity") or "warning"
        snip = f.get("snippet") or f.get("description") or ""
        lines.append(f"- [{sev}] {rule} ({fname}): {snip}")
    if len(actionable) > 6:
        lines.append(f"- ...and {len(actionable) - 6} more. Run `{IMPECCABLE} detect` to inspect all.")

    return {
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": "\n".join(lines)
                }
            }
        ]
    }


def main() -> None:
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw) if raw.strip() else {}
        event = payload.get("hookEventName") or (sys.argv[1] if len(sys.argv) > 1 else "")
        if event == "PostToolUse":
            emit(handle_post_tool(payload))
        elif event == "PreInvocation":
            emit(handle_pre_invocation(payload))
        else:
            emit({})
    except Exception:
        emit({})


if __name__ == "__main__":
    main()
