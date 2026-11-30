"""Exercise the fixture launcher's exec and recovery contract without a mount."""

import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import unittest


START = Path(__file__).with_name("start").resolve()


class StartupTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        daemon = self.root / "workspace daemon"
        daemon.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "print(json.dumps([os.getpid(), sys.argv[1:]]), flush=True)\n"
            "sys.stdin.read()\n"
        )
        daemon.chmod(0o700)
        self.state = self.root / "private state"
        self.mount = self.root / "mount point"
        self.state.mkdir(mode=0o700)
        self.mount.mkdir()
        self.env = {
            "PATH": os.defpath,
            "MOUNT_DAEMON": str(daemon),
            "MOUNT_STATE": str(self.state),
            "MOUNT_POINT": str(self.mount),
            "MOUNT_SOCKET": str(self.root / "control socket"),
            "MOUNT_ROLE": "primary",
            "MOUNT_SCOPE": "receipt",
            "MOUNT_ACTION": "fresh",
        }

    def invoke(self, **overrides):
        return subprocess.run(
            [START], env=self.env | overrides, capture_output=True,
            stdin=subprocess.DEVNULL, text=True, timeout=5,
        )

    def test_kill_and_relaunch_use_same_identity_and_state(self):
        sentinel = self.state / "untouched"
        sentinel.write_bytes(b"before")
        with subprocess.Popen([START], env=self.env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as child:
            try:
                pid, fresh = json.loads(child.stdout.readline())
                self.assertEqual(pid, child.pid)
            finally:
                child.kill()
            self.assertEqual(child.wait(timeout=5), -signal.SIGKILL)
        result = self.invoke(MOUNT_ACTION="reopen")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, reopened = json.loads(result.stdout)
        self.assertEqual(fresh, ["create-empty", str(self.state), "0" * 31 + "1",
                                 str(self.mount), self.env["MOUNT_SOCKET"], "65534", "65534"])
        self.assertEqual(reopened, ["open-existing", *fresh[1:]])
        self.assertEqual(sentinel.read_bytes(), b"before")

    def test_full_roles_have_distinct_ids_in_one_store(self):
        for role, digit in [("primary", "1"), ("peer", "2")]:
            for action, op in [("fresh", "create-acceptance"), ("reopen", "open-existing")]:
                result = self.invoke(MOUNT_SCOPE="receipt-full", MOUNT_ROLE=role, MOUNT_ACTION=action)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)[1][:3], [op, str(self.state), "0" * 31 + digit])

    def test_refuse_bad_launch_without_creating_state_or_substituting_daemon(self):
        for changes in [dict(MOUNT_ACTION="reset"), dict(MOUNT_ROLE="peer"), dict(MOUNT_ROLE=""),
                        dict(MOUNT_SCOPE="volatile"), dict(MOUNT_STATE="relative"),
                        dict(MOUNT_STATE=str(self.root / "missing")),
                        dict(MOUNT_DAEMON=str(self.root / "missing daemon"))]:
            with self.subTest(changes=changes):
                result = self.invoke(**changes)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(result.stdout)
        self.assertFalse((self.root / "missing").exists())


if __name__ == "__main__":
    unittest.main()
