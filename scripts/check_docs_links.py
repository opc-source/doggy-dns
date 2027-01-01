#!/usr/bin/env python3
"""Check relative Markdown links in the live docs.

Live docs are README.md, AGENTS.md, CONTRIBUTING.md and docs/**, excluding
the historical design records under docs/superpowers/ (except the specific
hot-reload spec checked by the unit suite). Each relative link target must
exist on disk, stay inside the repository, and for Markdown targets its
`#anchor` must match a heading (GitHub-style slug) or explicit HTML anchor.
External URLs are ignored. Fenced code blocks and inline code spans are
skipped so command examples are not scanned.

Run it by hand from the repository root:

    python3 scripts/check_docs_links.py

Its own unit tests run with the rest of the script suite:

    python3 -m unittest scripts/test_check_docs_links.py
"""

import argparse
import re
import sys
from pathlib import Path
from urllib.parse import unquote

LIVE_ROOT_DOCS = ("README.md", "AGENTS.md", "CONTRIBUTING.md")
EXCLUDED_PREFIX = "docs/superpowers"
LINK_PATTERN = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
INLINE_CODE_PATTERN = re.compile(r"(`+)[^`\n]*?\1(?!`)")
FENCE_PATTERN = re.compile(r"^\s*(`{3,}|~{3,})(.*)$")
HEADING_PATTERN = re.compile(r"^#{1,6}\s+(.*?)(?:\s+#+)?\s*$")
EXPLICIT_ANCHOR_PATTERN = re.compile(
    r"""<a\s+(?:id|name)\s*=\s*["']([^"']+)["']""", re.IGNORECASE
)


def strip_fenced_blocks(text):
    """Drop fenced code blocks, preserving the remaining Markdown lines."""
    output = []
    fence = None
    for line in text.splitlines():
        match = FENCE_PATTERN.match(line)
        if fence is None:
            if match:
                marker = match.group(1)
                fence = (marker[0], len(marker))
                continue
            output.append(line)
        elif match:
            marker, rest = match.group(1), match.group(2)
            if marker[0] == fence[0] and len(marker) >= fence[1] and not rest.strip():
                fence = None
    return "\n".join(output)


def strip_code_blocks(text):
    """Drop fenced code blocks and inline code spans before scanning links."""
    return INLINE_CODE_PATTERN.sub("", strip_fenced_blocks(text))


def heading_slug(heading):
    """GitHub-style heading slug: strip markup/punctuation, spaces to '-'."""
    text = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    text = re.sub(r"<[^>]+>", "", text)
    normalized = re.sub(r"[^\w\s-]", "", text.strip().lower())
    return re.sub(r"\s", "-", normalized)


def document_anchors(text):
    """Return GitHub heading slugs and explicit HTML anchors in document order."""
    anchors = []
    used = set()
    for line in strip_fenced_blocks(text).splitlines():
        match = HEADING_PATTERN.match(line)
        if match:
            base = heading_slug(match.group(1))
            slug = base
            suffix = 1
            while slug in used:
                slug = f"{base}-{suffix}"
                suffix += 1
            used.add(slug)
            anchors.append(slug)
        anchors.extend(EXPLICIT_ANCHOR_PATTERN.findall(line))
    return anchors


def extract_targets(text):
    """Yield raw link targets from Markdown text with code removed."""
    for match in LINK_PATTERN.finditer(strip_code_blocks(text)):
        raw = match.group(1).strip()
        if not raw:
            continue
        if raw.startswith("<") and ">" in raw:
            raw = raw[1 : raw.index(">")]
        else:
            raw = raw.split()[0]
        yield raw


def is_external(target):
    lowered = target.lower()
    return (
        not target
        or target.startswith("//")
        or lowered.startswith(("http://", "https://", "mailto:", "tel:", "data:", "javascript:"))
    )


def resolve_target(doc_path, target, root):
    path = unquote(target.split("#", 1)[0].split("?", 1)[0])
    if not path:
        return None
    if path.startswith("/"):
        candidate = root / path.lstrip("/")
    else:
        candidate = doc_path.parent / path
    return Path(candidate).resolve(strict=False)


def anchors_for(path, cache):
    if path not in cache:
        try:
            cache[path] = set(document_anchors(path.read_text(encoding="utf-8")))
        except OSError:
            cache[path] = set()
    return cache[path]


def check_file(doc_path, root, anchors_cache=None):
    """Return error strings for one Markdown file."""
    errors = []
    cache = {} if anchors_cache is None else anchors_cache
    text = doc_path.read_text(encoding="utf-8")
    root_resolved = Path(root).resolve()
    try:
        relative = doc_path.resolve().relative_to(root_resolved)
    except ValueError:
        relative = doc_path
    for target in extract_targets(text):
        if is_external(target):
            continue
        if "#" in target:
            path_part, fragment = target.split("#", 1)
            fragment = unquote(fragment)
        else:
            path_part, fragment = target, None
        if path_part.strip():
            resolved = resolve_target(doc_path, target, root)
            if resolved is None:
                continue
            if not resolved.is_relative_to(root_resolved):
                errors.append(f"{relative}: link escapes repository root {target!r}")
                continue
            if not resolved.exists():
                errors.append(f"{relative}: broken relative link {target!r}")
                continue
        else:
            if fragment is None:
                continue
            resolved = doc_path.resolve()
        if (
            fragment
            and resolved.is_file()
            and resolved.suffix.lower() == ".md"
            and fragment not in anchors_for(resolved, cache)
        ):
            try:
                target_relative = resolved.relative_to(root_resolved)
            except ValueError:
                target_relative = resolved
            errors.append(
                f"{relative}: broken anchor {target!r} "
                f"(missing #{fragment} in {target_relative})"
            )
    return errors


def live_doc_files(root):
    root = Path(root)
    files = [root / name for name in LIVE_ROOT_DOCS if (root / name).is_file()]
    docs = root / "docs"
    if docs.is_dir():
        for path in sorted(docs.rglob("*.md")):
            relative = path.relative_to(root).as_posix()
            if relative.startswith(EXCLUDED_PREFIX + "/"):
                continue
            files.append(path)
    return files


def check_repository(root):
    root = Path(root)
    errors = []
    anchors_cache = {}
    for path in live_doc_files(root):
        errors.extend(check_file(path, root, anchors_cache))
    return errors


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="repository root (default: parent of scripts/)",
    )
    args = parser.parse_args(argv)
    errors = check_repository(args.root)
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1
    print("live docs relative links are valid")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
