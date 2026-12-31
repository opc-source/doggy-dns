#!/usr/bin/env python3
"""Check the image variant matrix, Dockerfile defaults and bpf-linker version.

The repository keeps the four published image variants in three places that
must agree:

* `.github/workflows/image.yml` build matrix (`features`, 8 entries = 4
  variants x 2 architectures) and the shell `Validate matrix` step;
* `Dockerfile`'s `ARG FEATURES` default, which must equal the userspace
  variant's feature list so a bare `docker build --target runtime` matches the
  published `:main` image;
* `Dockerfile`'s `ARG BPF_LINKER_VERSION` and the default of the shared
  `.github/actions/setup-bpf/action.yml` version input.

The expected feature list encodes the same rule as `Validate matrix`:
`recursor,profiles` plus `jemalloc`/`xdp` for the variants whose names contain
them (xdp before jemalloc before recursor before profiles).

Run it by hand from the repository root:

    python3 scripts/check_image_matrix.py

Its own unit tests run with the rest of the script suite:

    python3 -m unittest scripts/test_check_image_matrix.py
"""

import argparse
import re
import sys
from pathlib import Path

VARIANTS = ("userspace", "jemalloc", "xdp", "xdp-jemalloc")
ARCHES = ("amd64", "arm64")
EXPECTED_COUNT = len(VARIANTS) * len(ARCHES)


def _unquote(value):
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def expected_features(variant):
    """Mirror `Validate matrix` in image.yml: the features a variant needs."""
    features = ["recursor", "profiles"]
    if "jemalloc" in variant:
        features.insert(0, "jemalloc")
    if "xdp" in variant:
        features.insert(0, "xdp")
    return ",".join(features)


def parse_matrix_entries(workflow_text):
    """Parse the `build` job's matrix `include` list from image.yml."""
    start = workflow_text.index("matrix:")
    end = workflow_text.index("\n    steps:", start)
    block = workflow_text[start:end]
    entries = []
    current = None
    for raw_line in block.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or line == "include:":
            continue
        if line.startswith("- "):
            current = {}
            entries.append(current)
            line = line[2:].strip()
        if current is None or ":" not in line:
            continue
        key, value = line.split(":", 1)
        current[key.strip()] = _unquote(value)
    return entries


def extract_arg(dockerfile_text, name):
    """Read a top-level `ARG NAME=value` default from a Dockerfile."""
    match = re.search(
        rf"^ARG\s+{re.escape(name)}=([^\s#]+)", dockerfile_text, re.MULTILINE
    )
    return match.group(1) if match else None


def extract_action_default(action_text, input_name):
    """Read the `default:` of one composite-action input by name."""
    lines = action_text.splitlines()
    for index, line in enumerate(lines):
        if line.strip() == f"{input_name}:":
            indent = len(line) - len(line.lstrip())
            for follow in lines[index + 1 :]:
                if not follow.strip():
                    continue
                if len(follow) - len(follow.lstrip()) <= indent:
                    break
                if follow.strip().startswith("default:"):
                    return _unquote(follow.split(":", 1)[1])
            break
    return None


def check_workflow(workflow_text):
    errors = []
    entries = parse_matrix_entries(workflow_text)
    if len(entries) != EXPECTED_COUNT:
        errors.append(
            f"image.yml matrix has {len(entries)} entries, expected {EXPECTED_COUNT}"
        )
    seen = set()
    userspace_features = set()
    for index, entry in enumerate(entries):
        variant = entry.get("variant")
        arch = entry.get("arch")
        features = entry.get("features")
        label = f"matrix[{index}] ({variant}, {arch})"
        if variant not in VARIANTS:
            errors.append(f"{label}: unknown variant {variant!r}")
            continue
        if arch not in ARCHES:
            errors.append(f"{label}: unknown arch {arch!r}")
        key = (variant, arch)
        if key in seen:
            errors.append(f"{label}: duplicate variant/arch entry")
        seen.add(key)
        expected = expected_features(variant)
        if features != expected:
            errors.append(
                f"{label}: features {features!r} != expected {expected!r}"
            )
        if variant == "userspace" and features is not None:
            userspace_features.add(features)
    for variant in VARIANTS:
        for arch in ARCHES:
            if (variant, arch) not in seen:
                errors.append(f"image.yml matrix is missing ({variant}, {arch})")
    if len(userspace_features) > 1:
        errors.append(
            f"userspace variants disagree on features: {sorted(userspace_features)}"
        )
    return errors, (userspace_features.pop() if userspace_features else None)


def check_repository(root):
    root = Path(root)
    workflow = (root / ".github/workflows/image.yml").read_text()
    dockerfile = (root / "Dockerfile").read_text()
    action = (root / ".github/actions/setup-bpf/action.yml").read_text()

    errors, userspace_features = check_workflow(workflow)

    docker_features = extract_arg(dockerfile, "FEATURES")
    if docker_features is None:
        errors.append("Dockerfile: missing ARG FEATURES default")
    elif docker_features != userspace_features:
        errors.append(
            "Dockerfile: ARG FEATURES="
            f"{docker_features!r} does not match userspace matrix features "
            f"{userspace_features!r}"
        )

    docker_version = extract_arg(dockerfile, "BPF_LINKER_VERSION")
    action_version = extract_action_default(action, "bpf-linker-version")
    if docker_version is None:
        errors.append("Dockerfile: missing ARG BPF_LINKER_VERSION default")
    if action_version is None:
        errors.append("setup-bpf action: missing bpf-linker-version default")
    if (
        docker_version is not None
        and action_version is not None
        and docker_version != action_version
    ):
        errors.append(
            f"bpf-linker version mismatch: Dockerfile {docker_version!r} vs "
            f"setup-bpf action {action_version!r}"
        )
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
    print("image matrix, Dockerfile features and bpf-linker version are consistent")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
