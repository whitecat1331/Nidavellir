#!/usr/bin/env python3
"""Generate Nidavellir release notes from the fork's commit history.

Release notes live next to the CD pipeline as two artifacts:

    script/release-notes.html   self-contained page, served by the feed
                                at /releases/{channel}/{version}
    script/release-notes.json   {"title", "release_notes"} — the in-editor
                                Markdown preview payload at .../notes.json

Both are generated for the release currently being published. The release
boundary is the previous `nidavellir-v*` tag: the generator diffs
`git log <prev-tag>..HEAD` on the release branch, so "since the last release"
is unambiguous despite the inherited upstream `v1.5.x…v1.9.0` tags (D1).

Each commit's `Release Notes:` section is the source of truth when present
(the fork's PR hygiene gives one bullet per PR); placeholder bullets (`N/A`,
`No notes`, `Skip`) are dropped. Commits that carry no `Release Notes:`
section are ignored; if no commit in the range carries one, the commit
subjects are used as a fallback so a release never ships empty notes.

The version comes from the first CLI argument, then
`NIDAVELLIR_RELEASE_VERSION`, then the crate version. Run from the repository
root, exactly like `publish-release.py`.
"""

from __future__ import annotations

import html
import json
import os
import re
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
NOTES_HTML = REPO_ROOT / "script" / "release-notes.html"
NOTES_JSON = REPO_ROOT / "script" / "release-notes.json"

TAG_PREFIX = "nidavellir-v"
RELEASE_NOTES_RE = re.compile(r"^(?:#+\s*)?\**release notes\**\s*:\s*\**\s*$", re.IGNORECASE)
BULLET_RE = re.compile(r"^\s*[-*]\s+(.*\S)\s*$")
PLACEHOLDER_RE = re.compile(r"^(n/?a|no notes|skip|none)$", re.IGNORECASE)
SKIP_SUBJECT_PREFIXES = ("merge ", "merge:", "bump version", "v1.", "release ")


def run_git(*args: str) -> str:
    return subprocess.run(
        ["git", *args],
        cwd=REPO_ROOT,
        check=True,
        text=True,
        capture_output=True,
    ).stdout


def current_version() -> str:
    if len(sys.argv) > 1 and sys.argv[1].strip():
        return sys.argv[1].strip()
    env_version = os.environ.get("NIDAVELLIR_RELEASE_VERSION", "").strip()
    if env_version:
        return env_version
    manifest = run_git("show", "HEAD:crates/zed/Cargo.toml")
    match = re.search(r'^version\s*=\s*"([^"]+)"', manifest, re.MULTILINE)
    if not match:
        raise SystemExit(
            "could not determine version: pass it as an argument or set NIDAVELLIR_RELEASE_VERSION"
        )
    return match.group(1)


def _version_key(tag: str) -> tuple:
    core = tag[len(TAG_PREFIX):]
    parts = core.split("-", 1)[0].split(".")
    numbers = tuple(int(part) if part.isdigit() else 0 for part in parts)
    return numbers + (core,)


def release_tags() -> list[str]:
    output = run_git("tag", "--list", f"{TAG_PREFIX}*")
    tags = [line.strip() for line in output.splitlines() if line.strip()]
    return sorted(tags, key=_version_key)


def previous_tag(current_tag: str) -> str | None:
    tags = [tag for tag in release_tags() if tag != current_tag]
    return tags[-1] if tags else None


def commit_range(prev: str | None) -> str:
    if prev:
        return f"{prev}..HEAD"
    # No nidavellir-v* tag exists yet (first tagged release). Bound the range
    # at the last `Bump version` commit so the whole inherited upstream history
    # is not treated as one release's notes.
    output = run_git("log", "--format=%H%x00%s%x1e", "HEAD")
    for raw in output.split("\x1e"):
        entry = raw.strip("\n")
        if not entry:
            continue
        sha, _, subject = entry.partition("\x00")
        if subject.strip().lower().startswith("bump version"):
            return f"{sha.strip()}..HEAD"
    return "HEAD"


def commits(range_spec: str) -> list[tuple[str, str, str]]:
    output = run_git("log", "--reverse", "--format=%h%x00%s%x00%b%x1e", range_spec)
    result: list[tuple[str, str, str]] = []
    for raw in output.split("\x1e"):
        entry = raw.strip("\n")
        if not entry:
            continue
        parts = entry.split("\x00", 2)
        if len(parts) != 3:
            continue
        sha, subject, body = parts
        result.append((sha.strip(), subject.strip(), body))
    return result


def extract_bullets(body: str) -> list[str]:
    lines = body.splitlines()
    bullets: list[str] = []
    in_section = False
    for line in lines:
        if RELEASE_NOTES_RE.match(line.strip()):
            in_section = True
            continue
        if in_section:
            match = BULLET_RE.match(line)
            if match:
                bullet = match.group(1).strip()
                if not PLACEHOLDER_RE.match(bullet):
                    bullets.append(bullet)
            elif line.strip() and not line.startswith((" ", "\t")):
                # Another heading ended the Release Notes section.
                break
    return bullets


def collect_notes(range_spec: str) -> tuple[list[str], bool]:
    """Return (bullets, used_fallback). Bullets are Markdown lines."""
    bullets: list[str] = []
    for _, _, body in commits(range_spec):
        bullets.extend(extract_bullets(body))
    if bullets:
        return bullets, False
    fallback: list[str] = []
    for _, subject, _ in commits(range_spec):
        lowered = subject.lower()
        if not subject or any(lowered.startswith(prefix) for prefix in SKIP_SUBJECT_PREFIXES):
            continue
        fallback.append(subject)
    return fallback, True


def render_markdown(version: str, bullets: list[str]) -> str:
    lines = [f"# Nidavellir {version}", ""]
    if bullets:
        lines.extend(f"- {bullet}" for bullet in bullets)
    else:
        lines.append("No user-facing changes in this release.")
    lines.append("")
    return "\n".join(lines)


def render_html(version: str, markdown: str) -> str:
    body_lines: list[str] = []
    list_open = False
    for line in markdown.splitlines():
        stripped = line.strip()
        if not stripped:
            if list_open:
                body_lines.append("</ul>")
                list_open = False
            continue
        if stripped.startswith("# "):
            body_lines.append(f"<h1>{html.escape(stripped[2:].strip())}</h1>")
        elif stripped.startswith("## "):
            body_lines.append(f"<h2>{html.escape(stripped[3:].strip())}</h2>")
        elif stripped.startswith("- "):
            if not list_open:
                body_lines.append("<ul>")
                list_open = True
            body_lines.append(f"<li>{html.escape(stripped[2:].strip())}</li>")
        else:
            body_lines.append(f"<p>{html.escape(stripped)}</p>")
    if list_open:
        body_lines.append("</ul>")

    return "\n".join(
        [
            "<!DOCTYPE html>",
            '<html lang="en">',
            "<head>",
            '<meta charset="utf-8">',
            "<title>Nidavellir release notes — " + html.escape(version) + "</title>",
            "<style>",
            "body { font-family: system-ui, -apple-system, sans-serif; margin: 2em auto; max-width: 48em; line-height: 1.5; padding: 0 1em; }",
            "h1 { margin-bottom: 0.2em; }",
            "li { margin: 0.35em 0; }",
            "</style>",
            "</head>",
            "<body>",
            *body_lines,
            "</body>",
            "</html>",
            "",
        ]
    )


def main() -> None:
    version = current_version()
    current_tag = f"{TAG_PREFIX}{version}"
    prev = previous_tag(current_tag)
    range_spec = commit_range(prev)

    bullets, used_fallback = collect_notes(range_spec)
    markdown = render_markdown(version, bullets)
    page = render_html(version, markdown)

    NOTES_HTML.write_text(page, encoding="utf-8")
    NOTES_JSON.write_text(
        json.dumps({"title": version, "release_notes": markdown}, indent=2)
        + "\n",
        encoding="utf-8",
    )
    print(
        f"generated {NOTES_HTML.relative_to(REPO_ROOT)} and "
        f"{NOTES_JSON.relative_to(REPO_ROOT)} for {version} "
        f"({len(bullets)} notes, range {range_spec}"
        f"{', subject fallback' if used_fallback else ''})",
        flush=True,
    )


if __name__ == "__main__":
    main()
