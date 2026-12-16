"""The tested binary or image chooses the numeric cache format suffix."""

import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import image_smoke  # noqa: E402
import perf_ab  # noqa: E402


class PinTests(unittest.TestCase):
    @patch("image_smoke.runtime_command")
    def test_image_pin_must_be_unambiguous(self, command):
        command.return_value.stdout = "dns_cache_v123\n"
        image_smoke.check_pinned_map(None, "test")
        for listing in ["", "dns_cache_vN", "dns_cache_v2.old", "dns_cache_v1\ndns_cache_v2"]:
            with self.subTest(listing=listing):
                command.return_value.stdout = listing
                with self.assertRaises(image_smoke.SmokeFailure):
                    image_smoke.check_pinned_map(None, "test")

    def test_benchmark_cleans_only_its_versioned_pins(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root) / "perf"
            directory.mkdir()
            keep = {"dns_cache_vN", "other_v12", "dns_cache_v12_backup"}
            for name in keep | {"dns_cache_v9", "dns_cache_v123"}:
                (directory / name).touch()
            with patch.object(perf_ab, "PIN_DIR", directory):
                perf_ab.clear_pinned_cache()
                self.assertEqual({p.name for p in directory.iterdir()}, keep)



if __name__ == "__main__":
    unittest.main()
