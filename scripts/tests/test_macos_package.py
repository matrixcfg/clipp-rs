"""Exercise Mac package preparation, verification and QA without signing or launching an app."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from scripts.qa import macos


ROOT = Path(__file__).resolve().parents[2]


class MacPackage(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()

    def test_package(self):
        # Use the real install steps, replacing only the build and platform tools.
        links = re.findall(r"\]\((?!https?://)([^)]+)\)", (ROOT / "NOTICE.md").read_text("utf-8"))
        self.assertIn("assets/icons/LICENSE", links)
        files = {link.partition("#")[0] for link in links}
        for file in ("scripts/package-macos.sh", "LICENSE.md", "NOTICE.md", *files):
            self.assertFalse(Path(file).anchor or ".." in Path(file).parts)
            (self.root / file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / file, self.root / file)
        for file in ("packaging/macos/Info.plist", "packaging/macos/test.plist",
                     "scripts/fetch-media-macos.sh", "target/release/clipp-dashboard",
                     "target/media/ffmpeg", "target/media/ffprobe"):
            (self.root / file).parent.mkdir(parents=True, exist_ok=True)
            (self.root / file).touch()
        (self.root / "tools.sh").write_bytes(b"""
uname() { if [[ $1 == -s ]]; then echo Darwin; else echo arm64; fi; }
plutil() {
    case "$1 $2" in
        '-extract CFBundleIdentifier') echo test ;;
        '-extract ClippVersion') echo 1.0.0 ;;
    esac
}
cargo() { :; }
sips() { :; }
iconutil() { :; }
lipo() { echo arm64; }
otool() { echo 'minos 15.0'; }
codesign() { [[ $1 == --verify ]]; }
hdiutil() { [[ $1 == verify ]]; }
node() {
    case $2 in
        version|mac-build-version) echo 1.0.0 ;;
        public-key) echo "$EXPECTED"; return "$NODE_STATUS" ;;
        *) return 1 ;;
    esac
}
""")
        (self.root / "target/release/clipp-engine").write_bytes(b"""#!/bin/bash
case $1 in
    --update-public-key) echo "$EMBEDDED"; exit "$ENGINE_STATUS" ;;
    --check-application) touch checked ;;
    *) exit 1 ;;
esac
""")
        env = dict(os.environ, HOME=str(self.root), BASH_ENV="tools.sh", CARGO_TARGET_DIR="target",
                   EXPECTED="key", EMBEDDED="key", NODE_STATUS="0", ENGINE_STATUS="0")
        script = ["bash", "scripts/package-macos.sh"]
        subprocess.run([*script, "--prepare"], cwd=self.root, env=env, check=True)
        product = self.root / "target/macos/clipp-rs.app"
        product.with_name("prepared.app").rename(product)
        resources = product / "Contents/Resources"
        for link in ("NOTICE.md", *links):
            with self.subTest(link=link):
                file, _, anchor = link.partition("#")
                target = resources / file
                self.assertEqual(target.read_bytes(), (ROOT / file).read_bytes())
                if anchor:
                    headings = target.read_text("utf-8").lower().splitlines()
                    self.assertIn("## " + anchor.replace("-", " "), headings)
        for file in ("assets/fonts/OFL.txt", "assets/logo-notice.txt"):
            self.assertEqual((resources / Path(file).name).read_bytes(), (ROOT / file).read_bytes())

        def verify(success, **changes):
            with self.subTest(success=success, changes=changes):
                checked = self.root / "checked"
                checked.unlink(missing_ok=True)
                result = subprocess.run([*script, "--verify"], cwd=self.root, env={**env, **changes},
                                        capture_output=True)
                self.assertEqual(result.returncode == 0, success, result.stderr)
                self.assertEqual(checked.exists(), success)

        verify(True)
        verify(False, NODE_STATUS="1")
        verify(False, ENGINE_STATUS="1")
        verify(False, EMBEDDED="", EXPECTED="", NODE_STATUS="1", ENGINE_STATUS="1")
        verify(False, EMBEDDED="", EXPECTED="")
        verify(False, EMBEDDED=" ", EXPECTED=" ")
        verify(False, EMBEDDED="different")
        (resources / "assets/icons/LICENSE").unlink(missing_ok=True)
        verify(False)

    def test_failed_setup_removes_only_the_private_runtime(self):
        runtime = self.root / "runtime"
        with patch.object(os, "getuid", return_value=123, create=True), \
                patch.object(macos, "Path", return_value=runtime):
            with self.assertRaises(FileNotFoundError):  # missing FFmpeg
                macos.exercise(self.root, self.root)
            self.assertFalse(runtime.exists())
            with patch.object(macos, "prepare", return_value=("missing", "game")):
                with self.assertRaises(FileNotFoundError):  # missing dashboard
                    macos.exercise(self.root, self.root)
                self.assertFalse(runtime.exists())
            runtime.mkdir()
            with self.assertRaises(FileExistsError):
                macos.exercise(self.root, self.root)
            self.assertTrue(runtime.exists())
