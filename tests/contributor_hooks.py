"""Exercise the opt-in Git hook in a disposable repository, never in the caller's index."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def main():
    with tempfile.TemporaryDirectory(prefix="starling-hook-") as tmp:
        repo = Path(tmp) / "repo"
        repo.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith("GIT_")}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="Fixture", GIT_COMMITTER_NAME="Fixture",
                   GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid",
                   PRE_COMMIT_HOME=str(Path(tmp) / "hook-cache"))

        def run(*args, failures=()):
            result = subprocess.run(args, cwd=repo, env=env, text=True, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, timeout=120)
            if not failures and result.returncode:
                raise RuntimeError(result.stdout)
            if failures and (not result.returncode or
                             any(f"hook id: {hook}" not in result.stdout for hook in failures)):
                raise RuntimeError(f"Expected rejection by {failures}:\n{result.stdout}")
            return result.stdout.strip()

        run("git", "init", "-q")
        for name in (".pre-commit-config.yaml", ".gitignore", ".gitattributes", "rust-toolchain.toml"):
            shutil.copyfile(ROOT / name, repo / name)
        (repo / "src").mkdir()
        (repo / "examples").mkdir()
        (repo / "changelog.d").mkdir()
        (repo / "Cargo.toml").write_bytes(b'[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2024"\n')
        (repo / "src/lib.rs").write_bytes(b"pub const VALUE: u8 = 1;\n")
        allowlisted_examples = (
            ("examples/README.md", b"# Public examples\n"),
            ("examples/local.yaml", b"name: fixture\n"),
            ("examples/local.toml", b'name = "fixture"\n'),
            ("examples/case-assertions.yaml", b"name: case-assertions\n"),
            ("examples/performance-gate.yaml", b"name: performance-gate\n"),
        )
        for rel_path, content in allowlisted_examples:
            (repo / rel_path).write_bytes(content)
        (repo / "changelog.d/report.fixed.md").write_bytes(b"The report opens offline.\n")
        (repo / ".env.example").write_bytes(b"STARLING_TELEMETRY=stderr\n")
        hook = shutil.which("pre-commit")
        runner = [hook] if hook else [sys.executable, "-m", "pre_commit"]
        run(*runner, "validate-config")
        run(*runner, "install")
        run("git", "add", ".")
        staged = set(run("git", "diff", "--cached", "--name-only").splitlines())
        missing = [rel_path for rel_path, _ in allowlisted_examples if rel_path not in staged]
        if missing:
            raise RuntimeError(f"Allowlisted public examples were not staged: {missing}")
        if ".env.example" not in staged:
            raise RuntimeError("Allowlisted .env.example was not staged")
        run("git", "commit", "-qm", "Valid public change")
        base = run("git", "rev-parse", "HEAD")

        (repo / "src/lib.rs").write_bytes(b"pub const VALUE:u8=2;\n")
        (repo / "assets").mkdir()
        (repo / "assets/source.png").write_bytes(b"\x89PNG\r\n\x1a\n")
        (repo / "examples/personal.yaml").write_bytes(b"name: local-only\n")
        (repo / "examples/private-fixture.yaml").write_bytes(b"name: private-local\n")
        (repo / ".env").write_bytes(b"TOKEN=synthetic-not-real\n")
        (repo / ".env.local").write_bytes(b"TOKEN=synthetic-local\n")
        (repo / "changelog.d/wrong.md").write_bytes(b"Bad fragment name.\n")
        (repo / "note.txt").write_bytes(b"Trailing space \n")
        (repo / "key.txt").write_bytes(b"-----BEGIN " + b"PRIVATE KEY-----\nnot a real key\n")
        run("git", "add", ".")
        run("git", "check-ignore", "--quiet", "assets/source.png")
        run("git", "check-ignore", "--quiet", "examples/personal.yaml")
        run("git", "check-ignore", "--quiet", "examples/private-fixture.yaml")
        run("git", "check-ignore", "--quiet", ".env")
        run("git", "check-ignore", "--quiet", ".env.local")
        run(
            "git",
            "add",
            "--force",
            "examples/personal.yaml",
            "examples/private-fixture.yaml",
            "assets/source.png",
            ".env",
            ".env.local",
        )
        # A clean working copy must not disguise the unformatted staged blob.
        working = b"pub const VALUE: u8 = 2;\n"
        (repo / "src/lib.rs").write_bytes(working)
        rejection = run("git", "commit", "-qm", "Invalid change",
                        failures=("staged-diff", "rustfmt", "local-only-paths", "private-key-header", "fragment-name"))
        normalized_rejection = rejection.replace("\\", "/")
        for blocked in (
            "assets/source.png",
            "examples/personal.yaml",
            "examples/private-fixture.yaml",
            ".env",
            ".env.local",
        ):
            if blocked not in normalized_rejection:
                raise RuntimeError(f"The hook did not flag the force-added path {blocked}")
        if run("git", "rev-parse", "HEAD") != base or (repo / "src/lib.rs").read_bytes() != working:
            raise RuntimeError("The rejected commit changed HEAD or failed to restore unstaged work")
        print("Valid commit accepted; all five checks rejected bad staged files; unstaged work preserved.")


if __name__ == "__main__":
    main()
