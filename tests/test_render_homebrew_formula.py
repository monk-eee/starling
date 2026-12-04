import contextlib
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from render_homebrew_formula import TARGETS, main, parse_checksums, render_formula


def sample_checksums():
    return {
        "aarch64-apple-darwin": "a" * 64,
        "x86_64-apple-darwin": "b" * 64,
        "aarch64-unknown-linux-gnu": "c" * 64,
        "x86_64-unknown-linux-gnu": "d" * 64,
    }


def format_sha256sums(version, digests):
    return "\n".join(
        f"{digest}  starling-{version}-{target}.tar.gz"
        for target, digest in digests.items()
    ) + "\n"


class HomebrewFormulaRendererChecks(unittest.TestCase):
    def test_parses_all_four_targets_and_renders_expected_formula(self):
        digests = sample_checksums()
        raw = format_sha256sums("0.5.1", {k: v.upper() for k, v in digests.items()})
        parsed = parse_checksums(raw, "0.5.1")
        self.assertEqual(parsed, digests)

        formula = render_formula("0.5.1", "monk-eee/starling", parsed)
        self.assertNotIn("\r", formula)
        self.assertIn('class Starling < Formula\n', formula)
        self.assertIn('  homepage "https://github.com/monk-eee/starling"\n', formula)
        self.assertIn('  version "0.5.1"\n', formula)
        self.assertIn('  license "MIT"\n', formula)
        for target, digest in digests.items():
            url = f"https://github.com/monk-eee/starling/releases/download/v0.5.1/starling-0.5.1-{target}.tar.gz"
            self.assertIn(f'      url "{url}"\n      sha256 "{digest}"\n', formula)
        self.assertIn('  on_macos do\n    on_arm do\n', formula)
        self.assertIn('    on_intel do\n', formula)
        self.assertIn('  on_linux do\n    on_arm do\n', formula)
        self.assertIn('  def install\n    bin.install "starling"\n  end\n', formula)
        self.assertIn('assert_match version.to_s, shell_output("#{bin}/starling --version")', formula)
        self.assertIn('system bin/"starling", "demo", "--duration", "1s", "--report", testpath/"smoke"', formula)
        self.assertIn('assert_path_exists testpath/"smoke/index.html"', formula)

    def test_accepts_binary_mode_asterisk_and_dot_slash_prefix(self):
        digests = sample_checksums()
        lines = [
            f"{digests['aarch64-apple-darwin']} *starling-0.5.1-aarch64-apple-darwin.tar.gz",
            f"{digests['x86_64-apple-darwin']}  ./starling-0.5.1-x86_64-apple-darwin.tar.gz",
            f"{digests['aarch64-unknown-linux-gnu']}  starling-0.5.1-aarch64-unknown-linux-gnu.tar.gz",
            f"{digests['x86_64-unknown-linux-gnu']}  starling-0.5.1-x86_64-unknown-linux-gnu.tar.gz",
        ]
        self.assertEqual(parse_checksums("\n".join(lines), "0.5.1"), digests)

    def test_rejects_missing_target(self):
        for omitted in TARGETS:
            digests = {k: v for k, v in sample_checksums().items() if k != omitted}
            with self.assertRaisesRegex(ValueError, omitted):
                parse_checksums(format_sha256sums("0.5.1", digests), "0.5.1")

    def test_rejects_malformed_checksums_duplicates_and_bad_metadata(self):
        digests = sample_checksums()
        bad_lines = [
            "not-a-sha  starling-0.5.1-aarch64-apple-darwin.tar.gz",
            f"{'a' * 63}  starling-0.5.1-aarch64-apple-darwin.tar.gz",
            f"{'g' * 64}  starling-0.5.1-aarch64-apple-darwin.tar.gz",
            f"{'a' * 64}  subdir/starling-0.5.1-aarch64-apple-darwin.tar.gz",
        ]
        for line in bad_lines:
            with self.assertRaises(ValueError):
                parse_checksums(line + "\n", "0.5.1")

        dup = format_sha256sums("0.5.1", digests) + f"{'f' * 64}  starling-0.5.1-aarch64-apple-darwin.tar.gz\n"
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            parse_checksums(dup, "0.5.1")

        for bad_version in ("v0.5.1", "0.5", "0.5.1-rc.1", ""):
            with self.assertRaises(ValueError):
                parse_checksums(format_sha256sums("0.5.1", digests), bad_version)

        for bad_repo in ("monk-eee", "monk-eee/starling/extra", "../evil", "bad repo/name"):
            with self.assertRaises(ValueError):
                render_formula("0.5.1", bad_repo, digests)

    def test_cli_writes_lf_only_file_and_reports_errors(self):
        digests = sample_checksums()
        with TemporaryDirectory(prefix="starling-brew-test-") as tmp:
            root = Path(tmp)
            checksums = root / "SHA256SUMS.txt"
            checksums.write_text(format_sha256sums("0.5.1", digests), encoding="utf-8")
            out = root / "Formula" / "starling.rb"

            rc = main([
                "--version", "0.5.1",
                "--repo", "monk-eee/starling",
                "--checksums", str(checksums),
                "--output", str(out),
            ])
            self.assertEqual(rc, 0)
            raw_bytes = out.read_bytes()
            self.assertNotIn(b"\r", raw_bytes)
            self.assertTrue(raw_bytes.endswith(b"\nend\n"))

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                missing_rc = main([
                    "--version", "0.5.1",
                    "--checksums", str(root / "missing.txt"),
                    "--output", str(out),
                ])
            self.assertEqual(missing_rc, 1)
            self.assertIn("error:", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
