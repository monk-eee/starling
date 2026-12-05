"""Render the Homebrew formula for Starling from a release SHA256SUMS.txt file."""

import argparse
from pathlib import Path
import re
import sys

DESCRIPTION = "MCP workload runner, conformance checker, and live performance dashboard"
LICENSE = "MIT"
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
CHECKSUM_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})[ \t]+\*?(?:\./)?([^\s/]+)$")


def validate_version(version):
    if not VERSION_RE.fullmatch(version):
        raise ValueError(f"Invalid release version {version!r}: expected MAJOR.MINOR.PATCH without leading 'v'")
    return version


def validate_repo(repo):
    if not REPO_RE.fullmatch(repo) or ".." in repo.split("/"):
        raise ValueError(f"Invalid GitHub repository {repo!r}: expected 'owner/name'")
    return repo


def parse_checksums(text, version):
    """Parse SHA256SUMS.txt content and return a target -> lowercase sha256 map."""
    validate_version(version)
    expected_files = {f"starling-{version}-{target}.tar.gz": target for target in TARGETS}
    seen_files = set()
    by_target = {}

    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        match = CHECKSUM_LINE_RE.fullmatch(line)
        if not match:
            raise ValueError(f"Malformed checksum line {line_no}: {raw_line!r}")
        digest, filename = match.group(1).lower(), match.group(2)
        if filename in seen_files:
            raise ValueError(f"Duplicate checksum entry for {filename!r} on line {line_no}")
        seen_files.add(filename)
        target = expected_files.get(filename)
        if target is not None:
            by_target[target] = digest

    missing = [target for target in TARGETS if target not in by_target]
    if missing:
        raise ValueError(
            f"Missing checksums for required release targets ({version}): {', '.join(missing)}"
        )
    return by_target


def render_formula(version, repo, checksums):
    """Render Formula/starling.rb text with LF line endings."""
    validate_version(version)
    validate_repo(repo)

    missing = [target for target in TARGETS if target not in checksums]
    if missing:
        raise ValueError(f"Missing checksums for targets: {', '.join(missing)}")
    normalized = {}
    for target in TARGETS:
        digest = checksums[target]
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
            raise ValueError(f"Invalid SHA-256 digest for {target!r}: {digest!r}")
        normalized[target] = digest.lower()

    base_url = f"https://github.com/{repo}/releases/download/v{version}"

    def archive_url(target):
        return f"{base_url}/starling-{version}-{target}.tar.gz"

    lines = [
        "class Starling < Formula",
        f'  desc "{DESCRIPTION}"',
        f'  homepage "https://github.com/{repo}"',
        f'  version "{version}"',
        f'  license "{LICENSE}"',
        "",
        "  on_macos do",
        "    on_arm do",
        f'      url "{archive_url("aarch64-apple-darwin")}"',
        f'      sha256 "{normalized["aarch64-apple-darwin"]}"',
        "    end",
        "    on_intel do",
        f'      url "{archive_url("x86_64-apple-darwin")}"',
        f'      sha256 "{normalized["x86_64-apple-darwin"]}"',
        "    end",
        "  end",
        "",
        "  on_linux do",
        "    on_arm do",
        f'      url "{archive_url("aarch64-unknown-linux-gnu")}"',
        f'      sha256 "{normalized["aarch64-unknown-linux-gnu"]}"',
        "    end",
        "    on_intel do",
        f'      url "{archive_url("x86_64-unknown-linux-gnu")}"',
        f'      sha256 "{normalized["x86_64-unknown-linux-gnu"]}"',
        "    end",
        "  end",
        "",
        "  def install",
        '    bin.install "starling"',
        "  end",
        "",
        "  test do",
        '    assert_match version.to_s, shell_output("#{bin}/starling --version")',
        '    system bin/"starling", "demo", "--duration", "1s", "--report", testpath/"smoke"',
        '    assert_path_exists testpath/"smoke/index.html"',
        "  end",
        "end",
        "",
    ]
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version (MAJOR.MINOR.PATCH)")
    parser.add_argument(
        "--repo",
        default="monk-eee/starling",
        help="GitHub repository slug (default: monk-eee/starling)",
    )
    parser.add_argument("--checksums", required=True, type=Path, help="Path to SHA256SUMS.txt")
    parser.add_argument("--output", required=True, type=Path, help="Output path for Formula/starling.rb")
    args = parser.parse_args(argv)

    try:
        checksum_text = args.checksums.read_text(encoding="utf-8")
        by_target = parse_checksums(checksum_text, args.version)
        formula = render_formula(args.version, args.repo, by_target)
    except (OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write(formula)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
