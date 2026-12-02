# Milawa source archive measurements

Measured the tracked [ACL2 Milawa tree](https://github.com/acl2/acl2/tree/3c2063473dc78fcb411df37459412a678740118d/books/projects/milawa)
at `3c2063473dc78fcb411df37459412a678740118d`. The sparse checkout contains
the sources and tracked proof reports. The 542 MB `full.events` export and the
13 `Proofs/*.events` stage files require proof data generated outside that
checkout.

## Upstream pins

| Revision | Date | `books/projects/milawa` tree | `ACL2/` tree |
| --- | --- | --- | --- |
| `3c2063473dc78fcb411df37459412a678740118d` (measured) | 2026-11-30 | `17f0134ef8026fe376e6f4e79d8fb842f42a12c6` | `a891930fe214920005b4b215af446e70d004f0ec` |
| `bc6f4f49e81a0711214a8d91f0d06e0e084d2204` (ACL2 8.7) | 2026-03-23 | `05786ceeeedbc184ce6327a949c2787fd19148fa` | `099132c3f67dd1f7a3f785a8c5edae94e3745125` |

ACL2 8.7 is an ancestor of the measured revision. Between them, four files
under `books/projects/milawa` differ, with 5 insertions and 8 deletions:

- `ACL2/Makefile` changes a Bash-only redirect.
- `ACL2/interface/acl2-customization.lsp` and
  `ACL2/tactics/acl2-customization.lsp` change how the shared customization
  file is loaded.
- `ACL2/tactics/theory-change.lisp` fixes the arguments of two warning
  messages and a repeated word in an error message.

Nothing under `ACL2/bootstrap/` differs, including `export.lisp` and the
stage books.

## Stage layout

At both revisions, `export.lisp` reads `utilities.events`, `logic.events`,
`level2.events` through `level11.events` and `user.events` in that order. In
every `bootstrap/levelN/levelN.lisp`, `%install-new-proofp` comes after the
level's proofs. Only `%switch-builder` and limit settings, which save no
events, come between it and `%finish`. The stage file therefore ends with
`(SWITCH LEVELN.PROOFP)` and `(FINISH "levelN")`. The export drops `FINISH`,
so the SWITCH is the last exported event of the stage. `user.events` follows
the tenth SWITCH. See
[README.md](README.md#stage-files-and-levels) for how levels map to stages.

[silmaril-lean#6639](https://github.com/hiloopai/silmaril-lean/pull/6639)
agrees. Its ACL2 8.7 build regenerated all 1,239 Level 8 commands, #9391
through #10629. The last two are the fidelity `VERIFY` #10628 and the
`SWITCH` #10629. Its
[`level8.json`](https://github.com/hiloopai/silmaril-lean/blob/ad3d4dfe62d0d751f1c3b52a948d1a2a577df0e1/tools/milawa-bootstrap/level8.json)
pins SHA-256 digests for the regenerated stage.

## Source archive

The source is the whole `books/projects/milawa` directory, measured with the
stage-aware grouping.

| Metric | Value |
| --- | --- |
| Levels | 11 |
| Files | 1,068 |
| Raw source bytes | 91,632,638 |
| Bytes after exact-file deduplication | 91,582,831 |
| Exact-file deduplication | 49,807 bytes saved (0.0544%) |
| Unique Xorb packs | 1,020 |
| Xorb pack bytes | 18,283,760 |
| Raw / Xorb bytes | 5.0117× (80.05% smaller) |
| Distinct file bytes / Xorb bytes | 5.0090× (includes any chunk deduplication) |
| Split CARv2 manifest | 265,461 bytes |
| Self-contained CARv2 bundle | 18,628,970 bytes |
| C3 objects | 1,021 (1,020 packs and the manifest), 18,549,221 bytes, largest 546,968 bytes |
| Pack and write both CARs, runs A / B | 0.499 s / 0.511 s |
| Verify manifest and external packs, runs A / B | 0.124 s / 0.131 s |
| Verify self-contained bundle, runs A / B | 0.140 s / 0.144 s |

Corpus root `bafyr4igrpnbgk6iallhxtxd3skjxwahe66fpdycsgsjjnggywlmjtbje4q`

| Level | BLAKE3 CID |
| --- | --- |
| 1 | `bafyr4iaigakvc34x7fui7h5wixdkdr4d4subhvwopjq4mfrt2twezkai34` |
| 2 | `bafyr4iagejahar7ikovzezivhlu6s6o7pn22wcxbw4fcxdvdtqg6ubvxgm` |
| 3 | `bafyr4ihzgdrwbdrspxayah2nxikmmmvftc45mbvnd5nnqh4uvsqoc4fvru` |
| 4 | `bafyr4iajljd5vfavlr6alr7h4tzlfux44wmqnquxsyya2f7hjf7rmvegka` |
| 5 | `bafyr4ickb4geuiawghqcp6vgor5xws6knid4fmdvj4qyvys5vozh4zcr6u` |
| 6 | `bafyr4ifpb4gqpuhwi32sd5mmvkg2ylswt264xdlj4ivpfu3cufte4ezmtu` |
| 7 | `bafyr4idnx2dbox4haxl5df2pwnmd7q5ocu2p3giiv5uypk2bbpko4zlrza` |
| 8 | `bafyr4ia747vsgxcx5vo3w6ln27j27aby2ft7xogvdc5uymwuvd5a5vimqm` |
| 9 | `bafyr4ihu645zegqgwdiloexrbjcjhlqqm6yjhavbiyjh25tfas4rbuynmi` |
| 10 | `bafyr4ickzuemceeesorgle62j4h4nvcyhzmsxi6yooiurh7pgzqyg6ncvu` |
| 11 | `bafyr4idivwfdq6ptq5zug3j3wvgmw5vgfdrods4bax7xnilbzqhvhubysm` |

| Artifact | Digest |
| --- | --- |
| `manifest.car` raw BLAKE3 CID | `bafkr4iamn4omabncxdqdnflkvod4rs2t7agb447cfogtjzqjgqmcwhuume` |
| `manifest.car` R2 key | `blake3/brxrzqafuk4oanuvnkvypsglkp4ayhtt4ivy2nhgbe2bqky6srqq/bytes` |
| `manifest.car` SHA-256 | `a7100b43c7ad0bf2346623736fe127179bce3bf08957edec38c2cec382328826` |
| `bundle.car` SHA-256 | `c0917ee83a7d5f8d5a0a9cb0c0be6a53eb18c8888af8f0a6c9557df7b52a2847` |
| SHA-256 of the sorted Xorb CID list, one per line | `a502f43fb4e75da39afe6dd35b66950ebee7a2674ea88f041fbcd25ca80cf9e9` |

## Level 11 user files

The previous grouping put `bootstrap/user/` in Level 1. Those five files hold
the user theory checked under Level 11, so they now go into Level 11. The
previous grouping also rejected the whole `milawa` directory because it did
not strip the `ACL2/` prefix, which left levels 2 through 11 empty. For
comparison, the `ACL2/` subdirectory packs as follows:

| `ACL2/` subdirectory | Before | After |
| --- | --- | --- |
| Root | `bafyr4iaxo5yp65sp2y2uxzu6w22gkgssv25rb5ixbh6a2asfeqvosiwmta` | `bafyr4ih3z4lw7ij23shy6dikktgwtswshgy2r3z453a7drg6gmiok4zxiy` |
| Level 1 | `bafyr4ibx7bs6c2zbnsj2scixqeuohf44qgdtgliqt4npl3uoqv2i4xtlau` | `bafyr4ic26zr3zxzf7axz4jyvkhvaojtqkitqamcanfi7yj2udbexpabd2i` |
| Level 11 | `bafyr4ibluwye72j64z4ytfsy4gc3roeqx6wpjlw6h3mepqqniihhhfsq2a` | `bafyr4ifvvm2gfvqql2cg26fvssbnigw2p7k6lem4fykl7pobcihtvv3cge` |
| `manifest.car` SHA-256 | `ac9a404ac241d6ce36491b0fa7dba21745756e50554239c2373e019d62f44a57` | `75681876cbf5034f836a664f15b31780b4ae6b5a31370e09ee0d7579d06a8c9f` |
| `bundle.car` SHA-256 | `dd528ce79f2b29305ab54e5b37dfb7d010b8c78a315a12999f5e4abb0ca41921` | `b984d10988f127c7a311324a06fc2eabb0985e32425b1c85cb77d1b9129fd30a` |

Levels 2 through 10 keep their CIDs. Both groupings give 1,051 files,
91,422,495 raw bytes and the same 1,004 Xorb pack files. The manifest stays
256,428 bytes and the bundle 18,534,107 bytes. The before root was rebuilt
and matched the earlier measurement.

## Reproducibility

Both release runs wrote the same root and level CIDs for each source.
Recursive byte comparison found identical CARv2 archives and Xorb filenames
and bytes. A third run without `--bundle` wrote the same `manifest.car` and
packs. Verification of each run compared every restored file against the
source bytes using both the split archive and the standalone CARv2 bundle.
`publish-verify` checked every key, size and local digest, and both runs gave
byte-identical reports. Wall times are Bash elapsed times in the same Linux
sandbox and include local I/O.

On 2026-12-01, `publish-verify --online` read all 1,021 keys from
`https://cas.autoresearch.inc` in 215 s. Every key returned 404, so the
report listed 1,021 `missing` and no `published` objects. The archive has not
been uploaded.

To reproduce, prepare the pinned sparse checkout and follow the
[pack and verify commands](README.md#source-and-proof-archives) twice with
different output paths. Compare the output trees with `diff -r`.

```sh
git clone --filter=blob:none --no-checkout --sparse https://github.com/acl2/acl2.git /tmp/acl2-milawa
git -C /tmp/acl2-milawa sparse-checkout set books/projects/milawa
git -C /tmp/acl2-milawa fetch origin 3c2063473dc78fcb411df37459412a678740118d
git -C /tmp/acl2-milawa checkout --detach 3c2063473dc78fcb411df37459412a678740118d
git -C /tmp/acl2-milawa rev-parse HEAD:books/projects/milawa  # 17f0134e…
```

## Historical downloads

Probed on 2026-12-01 with 15-second timeouts. All names resolved in DNS.

| URL | Result |
| --- | --- |
| `http://www.cs.utexas.edu/~jared/milawa/Web/`, linked from the upstream `README` | 404 after an HTTPS redirect |
| `http://www.cs.utexas.edu/users/jared/milawa/Web/checking.html`, linked from `final-checks.sh` | 404 after two redirects |
| `https://www.kookamara.com/jared/milawa/` | 200, project page |
| `https://www.cl.cam.ac.uk/~mom22/jitawa/` | 200, Jitawa page linking its zip files |
| `https://www.cl.cam.ac.uk/~mom22/jitawa/milawa-proofs.zip` | 200, 136,620 bytes, last modified 2011-11-23 |
| `events-beta2.7z` under `cl.cam.ac.uk/~mom22/jitawa/`, `cl.cam.ac.uk/~mom22/` and `kookamara.com/jared/milawa/` | 404 |
| `https://cas.autoresearch.inc/` | 404 `Block not found` from the live C3 Worker |

`milawa-proofs.zip` has SHA-256
`a7d57a98c0d52b0dfcf522c271b9eada117471ce2fc18c8880965d4227c29a64` and 19
entries. They are HOL4 scripts, a `README` and two `core.lisp` variants, with no
event or proof files. No probed URL serves the historical event archive.
Historical download provenance therefore remains unresolved. Regenerate the
stage files from a pinned ACL2 revision and pin their SHA-256 digests, as
silmaril-lean#6639 does for Level 8.
