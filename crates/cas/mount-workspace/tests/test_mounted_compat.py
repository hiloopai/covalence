"""Mutation checks for the retained-FD assertions on a local filesystem."""

import hashlib
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import mounted_compat as cases


class OldDescriptorTests(unittest.TestCase):
    def discard_after(self, path, operation):
        with cases.fd(path, os.O_RDWR) as handle:
            operation()
            self.assertEqual(os.fstat(handle).st_nlink, 0)
            os.ftruncate(handle, 0)
            self.assertEqual(os.pread(handle, 1, 0), b"")

    def check_case(self, fixture, target, method, mutation):
        with tempfile.TemporaryDirectory() as directory:
            fixture(Path(directory))
        with tempfile.TemporaryDirectory() as directory, patch.object(target, method, mutation):
            with self.assertRaises(cases.ContractError) as failure:
                fixture(Path(directory))
        self.assertEqual(failure.exception.signature, "old-fd-original-bytes")
        detail = failure.exception.args[0]
        self.assertEqual(detail["expected_sha256"], hashlib.sha256(cases.OLD_BYTES).hexdigest())
        self.assertEqual(detail["actual_sha256"], hashlib.sha256(b"").hexdigest())
        self.assertEqual(detail["actual_bytes_read"], 0)

    def test_unlink_recreate_detects_discard(self):
        unlink = Path.unlink

        def mutate(path):
            self.discard_after(path, lambda: unlink(path))

        self.check_case(cases.unlink_recreate, Path, "unlink", mutate)

    def test_rename_over_open_target_detects_discard(self):
        replace = os.replace

        def mutate(source, target):
            self.discard_after(target, lambda: replace(source, target))

        self.check_case(cases.rename_open_target, os, "replace", mutate)


if __name__ == "__main__":
    unittest.main()
