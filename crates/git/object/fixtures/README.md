# Git fixtures

Sanitized test fixture packs, shared by the tests of the Git crates through
`covalence_git_object::testing::fixture`.

| File | Holds |
| --- | --- |
| `oracle-trees.pack`, `.idx` | 3 commits and their 74 trees, no blobs: 77 objects |
| `oracle-full.pack`, `.idx` | the same commits and trees with their 147 blobs: 224 objects, including deltas |

The fixture is derived from the public [Covalence repository], licensed
CC0-1.0 OR MIT OR Apache-2.0. A blob and a commit message use a placeholder mirror name.
The affected trees and commits were rehashed. The fixture commits are:

- `ba95e0398f7564cf4b11f909f3cc3c0088da17b5`, a merge
- `891b7f48f0d4af07b458ee26e5f8551c9dc927e0`, its second parent
- `0a248af1142b4075de514e3bee44760f1db9c865`, the parent of both, a root commit

Stock Git answers, for these three commits:

- 2 distinct root trees: `8f55893b56379b502efe5934f226ec82096f0dfc` and
  `a5fe27ae635fb0842ac21bc39b09b9c364301862` (the merge and its second parent
  share the first)
- 74 distinct directory trees, roots included
- 1 tree at path `crates`: `793ba2d050d0976afaeea7b758a35a9a6b760d4f`

`covalence_git_object::testing::oracle` has these as constants.

## Regenerating

With Git 2.47.3, import the fixture objects into a temporary repository and
repack them:

```sh
fixture=/path/to/crates/git/object/fixtures
git init fixture-repack
cd fixture-repack
git index-pack --stdin < "$fixture/oracle-full.pack"
commits="ba95e0398f7564cf4b11f909f3cc3c0088da17b5 891b7f48f0d4af07b458ee26e5f8551c9dc927e0 0a248af1142b4075de514e3bee44760f1db9c865"
git rev-list --no-walk --objects --filter=blob:none $commits | cut -d' ' -f1 |
    git pack-objects --threads=1 --window=10 --depth=50 oracle-trees
git rev-list --no-walk --objects $commits | cut -d' ' -f1 |
    git pack-objects --threads=1 oracle-full
```

Another Git version may choose other deltas and so write other bytes; the
objects are the same.

[Covalence repository]: https://github.com/hiloopai/covalence
