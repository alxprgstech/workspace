#!/usr/bin/env python3
"""Exercise the actual release shell entry point without compiling/signing."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().with_name("build-linux-release.sh")
SHA = "a" * 40


class ReleaseGuards(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "fixture"
        (self.repo / "scripts").mkdir(parents=True)
        (self.repo / "crates/workspace-server/src").mkdir(parents=True)
        (self.repo / "crates/workspace-server/src/storage.rs").write_text("pub const SCHEMA_VERSION: u32 = 12;\n")
        shutil.copyfile(SOURCE, self.repo / "scripts/build-linux-release.sh")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.trace = self.root / "trace"
        for name, script in {
            "git": 'case "$1" in status) exit 0;; rev-parse) printf "%s\\n" "' + SHA + '";; show) echo 1;; *) exit 98;; esac',
            "python3": 'if [ "$1" = "-c" ]; then echo 0.2.0; else printf "%s\\n" "$*" >> "$TRACE"; exit 42; fi',
            "rustc": 'echo "rustc 1.100.0 (synthetic)"',
            "node": 'echo v24.0.0',
            "npm": 'echo npm >> "$TRACE"; exit 99',
            "cargo": 'echo cargo >> "$TRACE"; exit 99',
        }.items():
            f = self.bin / name
            f.write_text("#!/bin/sh\n" + script + "\n")
            f.chmod(0o700)
        self.env = {"PATH": str(self.bin) + ":/usr/bin:/bin", "TRACE": str(self.trace),
                    "LC_ALL": "C", "HOME": str(self.root), "EXPECTED_COMMIT": SHA,
                    "CARGO_TARGET_DIR": str(self.root / "missing-target")}
        self.key = self.root / "synthetic.pk8"
        self.key.write_bytes(b"synthetic missing private key material")
        self.key.chmod(0o600)

    def invoke(self, phase="package", **env):
        return subprocess.run(["bash", str(self.repo / "scripts/build-linux-release.sh"), phase],
                              env={**self.env, **env}, cwd=self.repo, text=True,
                              capture_output=True, timeout=10)

    def assert_rejected(self, outcome, expected):
        self.assertEqual(outcome.returncode, 2, outcome.stderr)
        self.assertIn(expected, outcome.stderr)
        self.assertFalse(self.trace.exists())

    def test_db_checkout_key(self):
        key = self.repo / "key"
        key.write_bytes(b"synthetic")
        key.chmod(0o600)
        self.assert_rejected(self.invoke(PACKAGE_SIGN="true", PACKAGE_KEY=str(key)), "outside repository")

    def test_symlink_key(self):
        link = self.root / "link"
        link.symlink_to(self.key)
        self.assert_rejected(self.invoke(PACKAGE_SIGN="true", PACKAGE_KEY=str(link)), "regular private")

    def test_permissive_mode(self):
        self.key.chmod(0o644)
        self.assert_rejected(self.invoke(PACKAGE_SIGN="true", PACKAGE_KEY=str(self.key)), "private, owned")

    def test_hardlinked_key(self):
        os.link(self.key, self.root / "hardlink")
        self.assert_rejected(self.invoke(PACKAGE_SIGN="true", PACKAGE_KEY=str(self.key)), "single-linked")

    def test_key_not_allowed_in_test_build(self):
        self.assert_rejected(self.invoke(PACKAGE_SIGN="false", PACKAGE_KEY=str(self.key)), "TEST must not use")

    def test_key_not_allowed_in_build(self):
        self.assert_rejected(self.invoke("build", PACKAGE_SIGN="true", PACKAGE_KEY=str(self.key)), "First build")

    def test_valid_key_reaches_missing_provenance(self):
        result = self.invoke(PACKAGE_SIGN="true", PACKAGE_KEY=str(self.key))
        self.assertIn("Build provenance mismatch", result.stderr)
        self.assertFalse(self.trace.exists())

    def test_override(self):
        self.assert_rejected(self.invoke("build", CARGO_ENCODED_RUSTFLAGS="-C\x1ftarget-cpu=native"), "compiler override refused")

    def test_empty_encoded_override(self):
        self.assert_rejected(self.invoke("build", CARGO_ENCODED_RUSTFLAGS=""), "compiler override refused")

    def test_quota_test_failure_stops_compile(self):
        result = self.invoke("build")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertEqual(self.trace.read_text().splitlines(), ["-I -B scripts/test-linux-deployment.py"])


if __name__ == "__main__":
    if os.uname().sysname != "Linux" or os.uname().machine != "x86_64":
        raise SystemExit("Native Linux x86_64 required")
    unittest.main()
