"""Exercise filesystem syscalls as the unprivileged owner of a writable CASFS mount."""

import argparse
import errno
import mmap
import os
import stat
import tempfile
from concurrent.futures import ThreadPoolExecutor


def check_mount(mount):
    if os.getuid() == 0 or not os.path.ismount(mount):
        raise ValueError("run as the application UID on a disposable mounted workspace")
    with tempfile.TemporaryDirectory(dir=mount) as scratch:
        parent = os.fsencode(scratch)
        source = parent + b"/\xff"
        dest = parent + b"/dest"
        os.mkdir(parent + b"/empty")
        os.symlink(b"\xff", parent + b"/link")
        assert os.readlink(parent + b"/link") == b"\xff"
        with open(source, "x+b", buffering=0) as current, open(dest, "x+b", buffering=0) as old:
            owner = current.fileno()
            old.write(b"previous")
            os.fchmod(owner, 0o600)
            assert stat.S_IMODE(os.fstat(owner).st_mode) == 0o644
            os.fchmod(owner, 0o700)
            assert stat.S_IMODE(os.fstat(owner).st_mode) == 0o755
            workers = 4
            size = 4096

            def write_chunk(index):
                data = bytes([index + 1]) * size
                assert os.pwrite(owner, data, index * size) == size
                return data

            with ThreadPoolExecutor(max_workers=workers) as pool:
                expected = b"".join(pool.map(write_chunk, range(workers)))
            assert os.pread(owner, len(expected), 0) == expected
            os.fsync(owner)
            try:
                with mmap.mmap(owner, size, flags=mmap.MAP_SHARED, prot=mmap.PROT_WRITE):
                    raise AssertionError("shared writable mmap unexpectedly succeeded")
            except OSError as error:
                if error.errno not in {errno.ENODEV, errno.ENOSYS, errno.EOPNOTSUPP, errno.EACCES}:
                    raise
                print(f"shared writable mmap rejected: errno {error.errno}", flush=True)
            os.rename(source, dest)
            directory = os.open(parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
            assert os.pread(old.fileno(), 8, 0) == b"previous"
            assert os.stat(dest).st_ino == os.fstat(owner).st_ino
            os.unlink(dest)
            os.ftruncate(owner, 11)
            assert os.pread(owner, 16, 0) == expected[:11]
            assert os.fstat(owner).st_nlink == 0
            with open(dest, "xb") as replacement:
                assert os.fstat(replacement.fileno()).st_ino != os.fstat(owner).st_ino
            assert set(os.listdir(parent)) == {b"dest", b"empty", b"link"}
    print("PASS concurrent writes, rename/replacement, file and directory fsync, modes, symlink, unlink")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mount")
    check_mount(parser.parse_args().mount)
