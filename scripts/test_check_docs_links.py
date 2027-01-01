#!/usr/bin/env python3
"""Unit tests for `scripts/check_docs_links.py`."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_docs_links as checker  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def write_repo(files: dict[str, str]):
    tmp = tempfile.TemporaryDirectory()
    root = Path(tmp.name)
    for name, content in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if name.endswith(".png"):
            path.write_bytes(b"")
        else:
            path.write_text(content)
    return tmp, root


class LinkExtractionTests(unittest.TestCase):
    def test_ignores_fenced_blocks_and_inline_code(self):
        text = (
            "See [docs](docs/a.md) and `[code](missing.md)`.\n"
            "```markdown\n[inside](missing-too.md)\n```\n"
            "[after](docs/b.md) and ![img](img/c.png)\n"
        )
        self.assertEqual(
            list(checker.extract_targets(text)),
            ["docs/a.md", "docs/b.md", "img/c.png"],
        )

    def test_handles_angle_targets_titles_fragments_and_queries(self):
        text = (
            "[a](<docs/a b.md#part>)\n"
            "[b](docs/c.md \"title\")\n"
            "[c](https://example.com/x)\n"
            "[d](#local)\n"
        )
        self.assertEqual(
            list(checker.extract_targets(text)),
            ["docs/a b.md#part", "docs/c.md", "https://example.com/x", "#local"],
        )

    def test_inline_code_does_not_span_lines_or_hide_later_links(self):
        text = "`unclosed\n[link](missing.md)\nand `closed`\n"
        self.assertEqual(list(checker.extract_targets(text)), ["missing.md"])

    def test_heading_anchors_use_github_slugs_and_ignored_fences(self):
        text = (
            "# Title\n"
            "## Resolvers (native / forward / recursive)\n"
            "```markdown\n## Fake\n```\n"
            "## Same\n## Same\n"
        )
        self.assertEqual(
            list(checker.document_anchors(text)),
            ["title", "resolvers-native--forward--recursive", "same", "same-1"],
        )

    def test_duplicate_slug_skips_existing_explicit_suffix(self):
        text = "## Same\n## Same-1\n## Same\n"
        self.assertEqual(
            list(checker.document_anchors(text)),
            ["same", "same-1", "same-2"],
        )

    def test_fence_length_must_match_opening(self):
        text = (
            "````markdown\n"
            "```\n"
            "[inside](missing.md)\n"
            "# Fake\n"
            "```\n"
            "````\n"
            "[after](ok.md)\n"
            "# Real\n"
        )
        self.assertEqual(list(checker.extract_targets(text)), ["ok.md"])
        self.assertEqual(list(checker.document_anchors(text)), ["real"])

    def test_heading_slugs_strip_markdown_links_and_html(self):
        text = "## [Guide](docs/x.md)\n## <b>Bold</b> & More\n"
        self.assertEqual(
            list(checker.document_anchors(text)),
            ["guide", "bold--more"],
        )


class RepositoryCheckTests(unittest.TestCase):
    def test_resolves_relative_links_anchors_and_excludes_superpowers(self):
        tmp, root = write_repo(
            {
                "README.md": (
                    "[guide](docs/guide.md)\n"
                    "[a](docs/guide.md#guide)\n"
                    "[b](docs/guide.md#resolvers-native--forward--recursive)\n"
                    "[c](docs/guide.md#limitations--notes)\n"
                    "[d](docs/guide.md#same-1)\n"
                    "[local](#overview)\n"
                    "## Overview\n"
                ),
                "docs/guide.md": (
                    "# Guide\n\n## Resolvers (native / forward / recursive)\n\n"
                    "## Limitations & notes\n\n## Same\n\n## Same\n"
                    "[up](../README.md#overview) [dir](.)\n"
                ),
                "docs/nested/image.png": "",
                "docs/nested/page.md": "[guide](../guide.md#guide) [img](image.png)\n",
                "docs/superpowers/specs/old.md": "[broken](missing.md)\n",
            }
        )
        self.addCleanup(tmp.cleanup)
        self.assertEqual(checker.check_repository(root), [])

    def test_broken_escaping_and_missing_anchor_links_report_source(self):
        tmp, root = write_repo(
            {
                "README.md": "[bad](docs/missing.md)\n[local](#nope)\n",
                "docs/guide.md": "# Guide\n\n[out](../../outside.md)\n",
                "docs/fence.md": "```markdown\n# Fake\n```\n# Real\n",
            }
        )
        self.addCleanup(tmp.cleanup)
        errors = checker.check_repository(root)
        self.assertEqual(len(errors), 3, errors)
        self.assertTrue(any("README.md" in e and "docs/missing.md" in e for e in errors))
        self.assertTrue(any("README.md" in e and "#nope" in e for e in errors))
        self.assertTrue(
            any("docs/guide.md" in e and "escapes repository root" in e for e in errors)
        )

    def test_headings_inside_fences_do_not_create_anchors(self):
        tmp, root = write_repo(
            {
                "README.md": "[fake](docs/guide.md#fake)\n[real](docs/guide.md#real)\n",
                "docs/guide.md": "```markdown\n# Fake\n```\n# Real\n",
            }
        )
        self.addCleanup(tmp.cleanup)
        errors = checker.check_repository(root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/guide.md#fake", errors[0])


class LiveDocsTests(unittest.TestCase):
    def test_live_docs_have_no_broken_relative_links(self):
        self.assertEqual(checker.check_repository(ROOT), [])
        spec = (
            ROOT
            / "docs"
            / "superpowers"
            / "specs"
            / "2026-12-18-config-hot-reload-design.md"
        )
        self.assertEqual(checker.check_file(spec, ROOT), [])


if __name__ == "__main__":
    unittest.main()
