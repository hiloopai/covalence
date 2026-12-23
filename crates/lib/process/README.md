# Process execution

Describe a command with explicit arguments, a working directory and environment
grants. Implement [`Child`] for a running process to expose its pipes, exit
status and cancellation. The command and pipe interfaces work without a
runtime, a sandbox provider or storage.

The default `host` feature includes bounded output collection with Tokio.
On Unix it also includes a process group launcher. Disable default features
to implement the portable interface in another runtime.

- `local::spawn` gives the child only the requested environment. Local
  processes have the authority of the host user.
- `run` drains both output pipes, keeps up to a limit per pipe and kills
  the process on timeout.
- Validating path text does not confine filesystem operations. The caller
  must also control path resolution and symlinks.

```rust
# #[cfg(all(unix, feature = "host"))] {
use std::time::Duration;

use covalence_lib_process::{Argv, Command, Exit, Limits, local, run};

# tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
let command = Command::new(Argv::new(["tr", "a-z", "A-Z"])?);
let limits = Limits { time: Duration::from_secs(10), output: 1 << 20 };
let output = run(local::spawn(&command)?, b"hello", limits).await?;
assert_eq!(output.stdout, b"HELLO");
assert_eq!(output.exit, Exit::Code(0));
# Ok::<(), Box<dyn std::error::Error>>(())
# })?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```
