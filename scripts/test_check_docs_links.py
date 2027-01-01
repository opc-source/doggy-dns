#!/usr/bin/env python3
"""Unit tests for `scripts/check_docs_links.py`."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_docs_links as checker  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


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
    def test_relative_targets_and_directories_resolve(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs" / "nested").mkdir(parents=True)
            (root / "docs" / "nested" / "page.md").write_text(
                "[up](../guide.md#section) [dir](.) [img](image.png)\n"
            )
            (root / "docs" / "guide.md").write_text("## Section\n\n[home](../README.md)\n")
            (root / "docs" / "nested" / "image.png").write_bytes(b"")
            (root / "README.md").write_text("[guide](docs/guide.md)\n")
            self.assertEqual(checker.check_repository(root), [])

    def test_broken_relative_target_is_reported_with_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "README.md").write_text("[missing](docs/missing.md)\n")
            errors = checker.check_repository(root)
            self.assertEqual(len(errors), 1, errors)
            self.assertIn("README.md", errors[0])
            self.assertIn("docs/missing.md", errors[0])

    def test_superpowers_files_are_excluded_from_live_scan(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs" / "superpowers" / "specs").mkdir(parents=True)
            (root / "docs" / "superpowers" / "specs" / "old.md").write_text(
                "[broken](missing.md)\n"
            )
            (root / "docs" / "live.md").write_text("[ok](superpowers/specs/old.md)\n")
            self.assertEqual(checker.check_repository(root), [])

    def test_anchors_resolve_to_headings_and_duplicate_suffixes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "docs" / "guide.md").write_text(
                "# Guide\n\n## Resolvers (native / forward / recursive)\n\n"
                "## Limitations & notes\n\n## Same\n\n## Same\n"
            )
            (root / "README.md").write_text(
                "[a](docs/guide.md#guide)\n"
                "[b](docs/guide.md#resolvers-native--forward--recursive)\n"
                "[c](docs/guide.md#limitations--notes)\n"
                "[d](docs/guide.md#same-1)\n"
                "[local](#overview)\n"
                "## Overview\n"
            )
            self.assertEqual(checker.check_repository(root), [])

    def test_missing_anchor_is_reported_with_source_and_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "docs" / "guide.md").write_text("# Guide\n")
            (root / "README.md").write_text(
                "[bad](docs/guide.md#missing)\n[local](#nope)\n"
            )
            errors = checker.check_repository(root)
            self.assertEqual(len(errors), 2, errors)
            self.assertTrue(any("docs/guide.md#missing" in e for e in errors), errors)
            self.assertTrue(any("README.md" in e and "#nope" in e for e in errors), errors)

    def test_headings_inside_fences_do_not_create_anchors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "docs" / "guide.md").write_text(
                "```markdown\n# Fake\n```\n# Real\n"
            )
            (root / "README.md").write_text(
                "[fake](docs/guide.md#fake)\n[real](docs/guide.md#real)\n"
            )
            errors = checker.check_repository(root)
            self.assertEqual(len(errors), 1, errors)
            self.assertIn("docs/guide.md#fake", errors[0])

    def test_links_escaping_the_repository_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            root.mkdir()
            (root / "docs").mkdir()
            (root / "docs" / "guide.md").write_text(
                "[escape](../../outside.md)\n"
            )
            (root / "README.md").write_text("[ok](docs/guide.md)\n")
            errors = checker.check_repository(root)
            self.assertEqual(len(errors), 1, errors)
            self.assertIn("docs/guide.md", errors[0])
            self.assertIn("escapes repository root", errors[0])


class LiveDocsTests(unittest.TestCase):
    def test_live_docs_have_no_broken_relative_links(self):
        self.assertEqual(checker.check_repository(ROOT), [])

    def test_fixed_hot_reload_spec_links_resolve(self):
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
