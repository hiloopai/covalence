# Control wire vectors

`v1.tsv` contains complete byte strings, including every zero byte. On success
compare the entire reply; on failure compare errno and require an empty body.
To extract a request: `awk -F '\t' '$1=="snap-3" {print $3}' v1.tsv | xxd -r -p`.
`batches.tsv` contains complete upload bodies without a socket envelope.

The vectors run in order on a synthetic backend with all control bits, a
writable root, revision 8 and fixed test CIDs. They test encoding rather than
tree semantics or durability. To run against live data, substitute the actual
origin and cut identifiers. Handle values 42/45/46 represent registered
destination/batch/second batch; 43/44 represent the returned child workspace
and ticket. Substitute the daemon's values at their respective offsets (even
on replay). Handle 99 has not been registered. `wrong-uid`, `wrong-mount`,
`revoked-replay`, `immutable` and `no-cap` vary the authenticated context;
those conditions are never encoded in the input frame.
