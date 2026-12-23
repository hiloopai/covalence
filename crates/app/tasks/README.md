# Tasks, turns and verified histories

A task names a harness, its inputs and a sandbox environment. A
[content identifier (CID)](https://dasl.ing/cid.html) names a block in
a content-addressed store (CAS). Records use [DASL](https://dasl.ing/)
values and [DRISL](https://dasl.ing/drisl.html), a deterministic CBOR
profile. Reusing a root retries the same task. A fresh nonce names another
run. Never place credentials in linked configuration or input records.

`ResolvedTask::load` checks the specification and the environment. The
host must authorize the root, the input blocks and the sandbox policy.

## Recording a turn

The default `history` feature supports durable storage. Use
`history::History` to append domain changes to the standard Covalence
event index. The index supplies ordered rows, a cursor, the latest link
per subject, pinned roots and verified replay. The task identity is the
subject. Disable the feature for records and in-memory projections alone.

- Request ready with a deadline, then confirm it with a settlement.
- Begin one numbered turn at a time. Finish it with an optional result.
- Renew a lease only after the provider confirms the extension.
- Increment the wake generation on each resume. A settlement for a previous
  generation cannot confirm the new request.
- Closing interrupts any active turn and overtakes any pending request.

The host owns publishing the new index root, coordinating concurrent writers
and performing provider operations. Times use Chrono UTC instants.
Canonical record decoding rejects a timestamp that would encode differently.

```rust
# #[cfg(feature = "history")] {
use covalence_app_tasks::{TaskId, event::{Event, Goal}, history::History};
use covalence_cas_history::events::EventIndex;
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_lib_dasl::Value;

let store = MemoryCas::default().into_dyn();
let id = TaskId::new(Value::Integer(1).cid()?)?;
let mut log = History::open(store.clone(), id, None)?;
let head = log.append(&Event::Requested {
    root: id, state: Goal::Ready, epoch: 0, reason: None,
    expires_at: Some("2027-01-01T00:00:00Z".parse()?),
})?;
assert_eq!(History::open(store, id, Some(head))?.index().position(), 1);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```
