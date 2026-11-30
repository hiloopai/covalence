"""An outside reader must see chmod take effect even after a successful open."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from mounted_timestamps import mounted


def run(uid, group, code, cwd, *, supplementary=()):
    subprocess.run([sys.executable, '-I', '-c', code], cwd=cwd, user=uid, group=group,
                   extra_groups=supplementary, check=True, timeout=10)


if __name__ == '__main__':
    owner, other = 65534, 65533
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        state = root / 'state'; state.mkdir(mode=0o700)
        with mounted(Path(sys.argv[1]).resolve(), root, state, False, create_op='create-empty-worker') as m:
            run(owner, owner, "import os; os.umask(0o077); open('f','wb').write(b'x'); "
                "assert os.stat('f').st_mode & 0o777 == 0o600", m)
            read = "assert open('f','rb').read() == b'x'"
            denied = "try: open('f','rb')\nexcept PermissionError as e: assert e.errno == 13\nelse: raise AssertionError('opened private inode')"
            run(other, other, denied, m)
            run(owner, owner, "import os; os.chmod('f', 0o640)", m)
            run(other, owner, read, m)
            run(other, other, read, m, supplementary=[owner])
            run(other, other, denied, m)
            run(owner, owner, "import os; os.chmod('f', 0o604)", m)
            # Matching the group class excludes the other class, even if it grants more.
            run(other, other, denied, m, supplementary=[owner])
            run(other, other, read, m)
            run(owner, owner, "import os; os.chmod('f', 0o600)", m)
            run(other, other, denied, m, supplementary=[owner])
            run(other, other, denied, m)
            run(owner, owner, """
import os
import subprocess

with open('program', 'w') as program:
    program.write('#!/bin/sh\\nprintf worker-exec\\n')
os.chmod('program', 0o600)
try:
    subprocess.check_output(['./program'])
except PermissionError:
    pass
else:
    raise AssertionError('executed a file without the execute bit')
os.chmod('program', 0o700)
assert subprocess.check_output(['./program']) == b'worker-exec'
""", m)
