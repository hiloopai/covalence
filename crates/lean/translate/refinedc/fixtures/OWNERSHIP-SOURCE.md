# Ownership syntax receipt

The authored `owned-byte.attributes` fixture adapts the documented RefinedC
ownership syntax; it is not an upstream annotation excerpt. The C function body
is separately represented by `RefinedCOwnedByte.program`.

Source inspected: the public `dkxb/refinedc` mirror, exact file commit
`52ff4f4e5ded4bd7aa22144e2c2fa42b2c7e6b60`,
[`tutorial/t01_basic.c`](https://github.com/dkxb/refinedc/blob/52ff4f4e5ded4bd7aa22144e2c2fa42b2c7e6b60/tutorial/t01_basic.c).
The complete retrieved file has SHA-256
`604ef6c7788f22863fbf51150270608eac8e6bf896f577df8b967c656996fa77`.
This receipt is distinct from the official revision used for the scalar fixtures.
The original official raw-file host was unavailable during this extension.

Lines 550–559 explain that `&own<T>` is an owned pointer refined by a `loc`, and
that ownership is returned explicitly in `ensures` at the same location. Lines
563–568 contain the following initializer (BSD-3-Clause; see
[LICENSE.RefinedC](LICENSE.RefinedC), RefinedC developers and contributors):

```c
[[rc::parameters("p : loc")]]
[[rc::args("p @ &own<uninit<i32>>")]]
[[rc::ensures("own p : {1} @ int<i32>")]]
void init_int(int* out) {
    *out = 1;
}
```

The supported authored example changes the pointee to an initialized singleton
`int<u8>`, adds integer ghost `n`, changes the post-value to `n+1`, and requires
`n < 255`. It retains the same location and the void-result annotation convention.
The tool deliberately rejects the upstream initializer's uninitialized/wider cell;
its syntax is evidence for the ownership forms, not a claim that that function is
supported. This is a manually chosen flat C1 interpretation, not a proof that the
Rust parser or emitted contract agrees with RefinedC's parser or Iris semantics.
