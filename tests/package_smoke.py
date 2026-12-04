"""Verify crates.io packaging for starling-flock and install/run the unpacked crate."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
MAX_CRATE_BYTES = 10 * 1024 * 1024
REQUIRED_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "LICENSE",
    "README.md",
    "build.rs",
    "examples/local.toml",
    "examples/local.yaml",
    "proto/flock.proto",
    "src/main.rs",
    "web/dist/index.html",
}
OPTIONAL_ALLOWED_FILES = {
    ".cargo_vcs_info.json",
    "Cargo.toml.orig",
}


def check_manifest_versions(tag):
    def load_toml(name):
        with (ROOT / name).open("rb") as handle:
            return tomllib.load(handle)

    package = load_toml("Cargo.toml")["package"]
    name = package["name"]
    version = package["version"]
    if name != "starling-flock":
        raise ValueError(f"Expected package name 'starling-flock', got {name!r}")
    locked, = [
        p for p in load_toml("Cargo.lock")["package"]
        if p["name"] == name and "source" not in p
    ]
    web = json.loads((ROOT / "web/package.json").read_bytes())
    web_lock = json.loads((ROOT / "web/package-lock.json").read_bytes())
    if not all(p["version"] == version for p in (locked, web, web_lock, web_lock["packages"][""])):
        raise ValueError("CLI and dashboard versions disagree across manifests/lockfiles")
    if tag and tag != f"v{version}":
        raise ValueError(f"Release tag {tag!r} does not match manifest version v{version}")
    return name, version


def cargo_target_dir():
    raw = os.environ.get("CARGO_TARGET_DIR")
    if raw:
        return Path(raw).resolve()
    return ROOT / "target"


def verify_file_list(files):
    normalized = {line.strip().replace("\\", "/") for line in files if line.strip()}
    missing = sorted(REQUIRED_FILES - normalized)
    if missing:
        raise RuntimeError(f"Packaged crate is missing required files: {missing}")

    disallowed = sorted(
        path for path in normalized
        if path not in REQUIRED_FILES
        and path not in OPTIONAL_ALLOWED_FILES
        and not (path.startswith("src/") and path.endswith(".rs"))
    )
    if disallowed:
        raise RuntimeError(f"Packaged crate includes disallowed files: {disallowed}")
    return sorted(normalized)


def run_out_of_checkout_smoke(cli, expected_version):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("STARLING_", "OTEL_"))}
    version_out = subprocess.check_output([str(cli), "--version"], text=True, env=env, timeout=15).strip()
    if version_out != f"starling {expected_version}":
        raise RuntimeError(f"Expected 'starling {expected_version}', got {version_out!r}")

    with tempfile.TemporaryDirectory(prefix="starling-crate-smoke-") as tmp:
        work = Path(tmp)
        subprocess.run([str(cli), "init"], cwd=work, env=env, check=True, timeout=15)
        subprocess.run([str(cli), "validate"], cwd=work, env=env, check=True, timeout=15)
        events_path = work / "events.log"
        with events_path.open("w", encoding="utf-8") as stderr_file:
            subprocess.run(
                [str(cli), "demo", "--duration", "1s", "--report", "first-run"],
                cwd=work,
                env=env,
                stderr=stderr_file,
                check=True,
                timeout=45,
            )
        report_html = work / "first-run" / "index.html"
        if not report_html.is_file() or report_html.stat().st_size == 0:
            raise RuntimeError("Missing or empty first-run/index.html from packaged CLI")
        summary = json.loads((work / "first-run" / "summary.json").read_bytes())
        events = []
        for line in events_path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if line.startswith("{"):
                events.append(json.loads(line))
        finished = [e for e in events if e.get("event") == "run_finished"]
        if (
            len(finished) != 1
            or finished[0].get("status") != "completed"
            or finished[0].get("requests", 0) <= 0
            or finished[0].get("requests") != summary["calls"]["count"]
            or finished[0].get("failed") != 0
        ):
            raise RuntimeError(f"Unexpected run_finished event: {finished!r}")
        print(
            f"Smoke check passed from packaged crate: {version_out}, "
            f"{finished[0]['requests']} requests, 0 failed",
            flush=True,
        )


def ensure_clean_git_tree():
    status = subprocess.check_output(
        ["git", "status", "--porcelain"], cwd=ROOT, text=True
    ).strip()
    if status:
        raise RuntimeError(
            "Working tree has uncommitted changes (pass --allow-dirty-tree for local testing):\n"
            + status
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--allow-dirty-tree",
        action="store_true",
        help="allow uncommitted changes in git status when testing locally",
    )
    parser.add_argument(
        "--check-versions-only",
        action="store_true",
        help="verify manifest/lockfile/tag version alignment and exit",
    )
    parser.add_argument(
        "--list-only",
        action="store_true",
        help="verify clean git tree, versions, dashboard asset, and cargo package --list only",
    )
    parser.add_argument("--tag", default="", help="optional release tag to verify (vMAJOR.MINOR.PATCH)")
    parser.add_argument("--release-smoke-dir", type=Path, help="if set, also run tests/release_smoke.py here")
    args = parser.parse_args()

    name, version = check_manifest_versions(args.tag or None)
    print(f"Verified manifests and lockfiles: {name} {version}", flush=True)
    if args.check_versions_only:
        return

    if not args.allow_dirty_tree:
        ensure_clean_git_tree()

    dashboard = ROOT / "web/dist/index.html"
    if not dashboard.is_file() or dashboard.stat().st_size == 0:
        raise SystemExit(
            "Missing web/dist/index.html. Build the dashboard first: "
            "npm --prefix web ci && npm --prefix web run build"
        )

    # Cargo 1.99 treats gitignored files matched by package.include (web/dist/index.html)
    # as uncommitted working-tree files, so --allow-dirty is required even on a clean checkout.
    base_cmd = ["cargo", "package", "--locked", "--allow-dirty"]

    listed = subprocess.check_output([*base_cmd, "--list"], cwd=ROOT, text=True).splitlines()
    verified_files = verify_file_list(listed)
    print(f"Verified cargo package --list ({len(verified_files)} files):", flush=True)
    for path in verified_files:
        print(f"  {path}", flush=True)
    if args.list_only:
        return

    subprocess.run(base_cmd, cwd=ROOT, check=True)
    crate_path = cargo_target_dir() / "package" / f"{name}-{version}.crate"
    if not crate_path.is_file():
        raise RuntimeError(f"Expected packaged archive at {crate_path}")
    size = crate_path.stat().st_size
    if size >= MAX_CRATE_BYTES:
        raise RuntimeError(f".crate archive size {size} bytes exceeds 10 MiB crates.io limit")
    print(f"Packaged {crate_path.name}: {size} bytes ({size / 1024:.1f} KiB)", flush=True)

    with tempfile.TemporaryDirectory(prefix="starling-crate-install-") as tmp:
        tmp_path = Path(tmp)
        extract_dir = tmp_path / "src"
        extract_dir.mkdir()
        with tarfile.open(crate_path, "r:gz") as archive:
            archive.extractall(extract_dir, filter="data")
        crate_root = extract_dir / f"{name}-{version}"
        install_root = tmp_path / "install"
        subprocess.run(
            ["cargo", "install", "--path", str(crate_root), "--locked", "--root", str(install_root)],
            cwd=tmp_path,
            check=True,
        )
        exe_name = "starling.exe" if os.name == "nt" else "starling"
        installed_bin = install_root / "bin" / exe_name
        if not installed_bin.is_file():
            raise RuntimeError(f"Expected installed binary at {installed_bin}")
        run_out_of_checkout_smoke(installed_bin, version)
        if args.release_smoke_dir:
            cmd = [sys.executable, str(ROOT / "tests/release_smoke.py"),
                   str(installed_bin), str(args.release_smoke_dir)]
            if args.tag:
                cmd += ["--tag", args.tag]
            subprocess.run(cmd, cwd=ROOT, check=True)


if __name__ == "__main__":
    main()
