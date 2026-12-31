#!/usr/bin/env python3
"""Unit tests for `scripts/check_image_matrix.py`."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_image_matrix as checker  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


def matrix_workflow(entries):
    lines = ["jobs:", "  build:", "    strategy:", "      matrix:", "        include:"]
    for variant, arch, features in entries:
        lines += [
            f"          - variant: {variant}",
            f"            arch: {arch}",
            f"            features: {features}",
        ]
    lines += ["    steps:", "      - run: true", ""]
    return "\n".join(lines)


def default_entries():
    return [
        (variant, arch, checker.expected_features(variant))
        for variant in checker.VARIANTS
        for arch in checker.ARCHES
    ]


class ExpectedFeaturesTests(unittest.TestCase):
    def test_variant_rule_matches_the_workflow(self):
        self.assertEqual(checker.expected_features("userspace"), "recursor,profiles")
        self.assertEqual(
            checker.expected_features("jemalloc"), "jemalloc,recursor,profiles"
        )
        self.assertEqual(checker.expected_features("xdp"), "xdp,recursor,profiles")
        self.assertEqual(
            checker.expected_features("xdp-jemalloc"),
            "xdp,jemalloc,recursor,profiles",
        )


class WorkflowCheckTests(unittest.TestCase):
    def test_matching_eight_entries_pass(self):
        errors, userspace = checker.check_workflow(matrix_workflow(default_entries()))
        self.assertEqual(errors, [])
        self.assertEqual(userspace, "recursor,profiles")

    def test_feature_drift_is_reported(self):
        entries = default_entries()
        entries[0] = (entries[0][0], entries[0][1], "recursor")
        errors, _ = checker.check_workflow(matrix_workflow(entries))
        self.assertTrue(any("features" in error for error in errors), errors)

    def test_missing_cell_is_reported(self):
        errors, _ = checker.check_workflow(matrix_workflow(default_entries()[:-1]))
        self.assertTrue(any("7 entries" in error for error in errors), errors)
        self.assertTrue(any("missing" in error for error in errors), errors)

    def test_duplicate_cell_is_reported(self):
        entries = default_entries()
        entries[-1] = entries[0]
        errors, _ = checker.check_workflow(matrix_workflow(entries))
        self.assertTrue(any("duplicate" in error for error in errors), errors)

    def test_the_real_workflow_passes(self):
        text = (ROOT / ".github/workflows/image.yml").read_text()
        errors, userspace = checker.check_workflow(text)
        self.assertEqual(errors, [])
        self.assertEqual(userspace, "recursor,profiles")


class RepositoryCheckTests(unittest.TestCase):
    def write_fixture(self, root, *, features="recursor,profiles", version="v0.12.0",
                      action_version="v0.12.0", entries=None):
        workflow = matrix_workflow(entries or default_entries())
        (root / ".github/workflows").mkdir(parents=True)
        (root / ".github/actions/setup-bpf").mkdir(parents=True)
        (root / ".github/workflows/image.yml").write_text(workflow)
        (root / "Dockerfile").write_text(
            f"ARG FEATURES={features}\nARG BPF_LINKER_VERSION={version}\n"
        )
        (root / ".github/actions/setup-bpf/action.yml").write_text(
            "inputs:\n"
            "  bpf-linker-version:\n"
            "    description: tag\n"
            "    required: false\n"
            f"    default: {action_version}\n"
        )

    def test_consistent_fixture_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.write_fixture(root)
            self.assertEqual(checker.check_repository(root), [])

    def test_dockerfile_features_must_match_userspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.write_fixture(root, features="recursor")
            errors = checker.check_repository(root)
            self.assertTrue(
                any("ARG FEATURES" in error for error in errors), errors
            )

    def test_bpf_linker_versions_must_match(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.write_fixture(root, version="v0.11.0", action_version="v0.12.0")
            errors = checker.check_repository(root)
            self.assertTrue(
                any("bpf-linker version mismatch" in error for error in errors), errors
            )

    def test_the_real_repository_passes(self):
        self.assertEqual(checker.check_repository(ROOT), [])


if __name__ == "__main__":
    unittest.main()
