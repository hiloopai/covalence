# Milawa source archive measurements

Measured the tracked [ACL2 Milawa tree](https://github.com/acl2/acl2/tree/3c2063473dc78fcb411df37459412a678740118d/books/projects/milawa/ACL2)
at `3c2063473dc78fcb411df37459412a678740118d`. The sparse checkout contains the sources and tracked
proof reports. The 542 MB `full.events` export requires proof data generated
outside that checkout.

| Metric | Value |
| --- | --- |
| Levels | 11 |
| Files | 1,051 |
| Raw source bytes | 91,422,495 |
| Bytes after exact-file deduplication | 91,372,688 |
| Exact-file deduplication | 49,807 bytes saved (0.0545%) |
| Unique Xorb packs | 1,004 |
| Xorb pack bytes | 18,199,181 |
| Raw / Xorb bytes | 5.0234× (80.09% smaller) |
| Distinct file bytes / Xorb bytes | 5.0207× (includes any chunk deduplication) |
| Split CARv2 manifest | 256,428 bytes |
| Self-contained CARv2 bundle | 18,534,107 bytes |
| Pack and write both CARs, runs A / B | 0.831 s / 0.831 s |
| Verify manifest and external packs, runs A / B | 0.225 s / 0.220 s |
| Verify self-contained bundle, runs A / B | 0.254 s / 0.262 s |

Corpus root `bafyr4iaxo5yp65sp2y2uxzu6w22gkgssv25rb5ixbh6a2asfeqvosiwmta`

| Level | BLAKE3 CID |
| --- | --- |
| 1 | `bafyr4ibx7bs6c2zbnsj2scixqeuohf44qgdtgliqt4npl3uoqv2i4xtlau` |
| 2 | `bafyr4ig5fgfbwzyhtybxhpoumbkbj7gnzjqqu2be64e3q4mux3zw3tudwm` |
| 3 | `bafyr4iduyjeu5g466wy2weliys6din6yxufpfyio3xg2oeyhrck3o3lrli` |
| 4 | `bafyr4ialiyt73dbijubjmmdy6ivkeukopegjxejbjihs6ekwev5j2forwy` |
| 5 | `bafyr4ibawgs3rbe4expjirni3xwqaiynsuz3mtj4mbzmi424o74z5ppyu4` |
| 6 | `bafyr4ibf5tt4q5bclfbaqq3djcvrqcqhr4wx2nxougre2hg4jzseafpnqm` |
| 7 | `bafyr4icajwgowg7gtkiabnjsblgm5ypl5i2nigsmijfangspa6xtjrzwjm` |
| 8 | `bafyr4icmgaw3ucyv3fxgif4hjllwl46a7zjenyfle5uolunvhtlx36huvq` |
| 9 | `bafyr4ib7ogijillbhuhecl7ivk76dvffb6ce2z5hnzp5cni52biw4udtuy` |
| 10 | `bafyr4ifuhssnzpmmtolhkgpj64e7gtlaajfncigq7j3sgcs5gauwbu3ple` |
| 11 | `bafyr4ibluwye72j64z4ytfsy4gc3roeqx6wpjlw6h3mepqqniihhhfsq2a` |

Both release runs wrote the same root and level CIDs. Recursive byte comparison
found identical CARv2 archives and Xorb filenames and bytes. Verification of
each run compared every restored file against the source bytes using both the
split archive and the standalone CARv2 bundle. Wall times are Bash elapsed
times in the same Linux sandbox and include local I/O. The dry run produced
1,005 C3 object rows.

To reproduce, prepare the pinned sparse checkout and follow the
[pack and verify commands](README.md#source-and-proof-archives) twice with
different output paths. Compare the output trees with `diff -r`.

```sh
git clone --depth=1 --filter=blob:none --sparse https://github.com/acl2/acl2.git /tmp/acl2-milawa
git -C /tmp/acl2-milawa fetch --depth=1 origin 3c2063473dc78fcb411df37459412a678740118d
git -C /tmp/acl2-milawa checkout --detach 3c2063473dc78fcb411df37459412a678740118d
git -C /tmp/acl2-milawa sparse-checkout set books/projects/milawa/ACL2
```
