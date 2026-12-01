# Object file tools

Object file tools for Covalence, with initial ELF conventions.

[ELF (Executable and Linking Format)](https://gabi.xinuos.com/elf/)
contains headers, sections, segments, symbols and relocations. Instruction
sets such as x86 and RISC-V are separate from this container format.

The facade re-exports [`object`](https://docs.rs/object/) as
`covalence_lib_object::object`, with its upstream `all` feature enabled. This
includes reading, writing, building, compression and WebAssembly support.
It adds no parser, validation layer, filesystem access or Python bindings.
The facade is initially unpublished; workspace consumers can use the shared
`covalence-lib-object` dependency.

## Crate boundaries

`covalence-lib-object` centralizes the upstream dependency and exposes its API.
The planned `covalence-object` family owns shared inspection conventions and
Covalence data types: `covalence-object-elf` for ELF, with other format crates
added when needed. The umbrella can dispatch and re-export format APIs;
backends should depend on shared contracts rather than on that umbrella.

Format crates can use specialist parsers for some operations and `object` for
others. For ELF, `elf` is useful for raw header/table inspection and an
independent parser comparison. `object` supplies cross-format abstractions,
relocation helpers, decompression and writing. Selecting the parser should be
explicit per operation; a parsing error must not silently trigger fallback to
a more permissive backend. Parsing the same bytes twice does not establish
that both parsers interpret them identically.

## Input trust

Use this facade to inspect trusted artifacts, as specified by
[`object`'s security policy](https://github.com/gimli-rs/object#security).
Upstream aims to provide memory safety and documents limited protection
against denial of service.

A future ingestion API for hostile files must prevent memory corruption,
arbitrary code execution and unauthorized effects outside the parsing process.
Resource exhaustion, hangs and process termination are acceptable under that
contract. Callers can use resource budgets and separate workers to meet their
availability requirements. Review enabled dependencies and adapters before
relying on them at the ingestion boundary. Parsing alone also leaves a
platform loader's behavior unspecified.

[`elf`](https://docs.rs/elf/) (`rust-elf`) is an alternative read backend.
Its byte-slice parser uses safe Rust and is fuzz tested. Evaluate backends
using API coverage, code review and corpus tests.

Keep the ingestion API bytes-first and separate from execution and file I/O.
Do not execute or dynamically load parsed binaries, follow embedded paths,
or fetch external references implicitly. Preserve that boundary through
Python bindings and any optional decompression or debug-information helpers.
Test malformed records and arithmetic overflow, and fuzz the public boundary
for memory-safety defects; crashes and resource exhaustion are acceptable
failure modes under this contract.

The longer-term API should return Covalence-owned metadata and byte ranges.
Keep full-featured `object` available for read/write tooling.

## Rust usage

```no_run
use covalence_lib_object::object::{self, Object, ObjectSection};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let bytes = std::fs::read("artifact.o")?;
let file = object::File::parse(bytes.as_slice())?;
if file.format() != object::BinaryFormat::Elf {
    return Err("expected ELF".into());
}
for section in file.sections() {
    let name = section.name_bytes()?;
    let data = section.data()?;
    println!("{name:?}: {} file bytes", data.len());
}
# Ok(())
# }
```

Callers choose supported architectures, byte order and object kinds. Preserve
section identities: relocatable objects can give multiple sections the same
address. File offsets, section offsets and virtual addresses are distinct.
A symbol's section-relative extent in a relocatable object must not be
interpreted as an executable's virtual address. Zero-size symbols do not
supply a function boundary. `SHT_NOBITS` describes memory without file bytes.
Relocation extraction records evidence; it does not apply relocations or prove
instruction semantics.

## Python convention and future API

For existing **trusted-artifact** scripts, use
[`pyelftools`](https://github.com/eliben/pyelftools) directly. It provides ELF
and DWARF inspection without a native binding. Keep a stream alive while its
`ELFFile` is in use:

```python
from io import BytesIO
from elftools.elf.elffile import ELFFile

elf = ELFFile(BytesIO(data))  # data is the trusted artifact's bytes
text = elf.get_section_by_name(".text")
text_bytes = None if text is None else text.data()
```

Scripts install `pyelftools` separately from the Covalence wheel.

The longer-term Python API should call the same Rust ingestion path,
with Covalence-owned types, shared errors and standard data structures wherever
applicable. It should accept bytes first, keep parsing separate from file I/O,
and specify ownership, integer widths, raw names, offsets and error
mapping. Avoid exposing backend objects or inventing a second Python parser.

## Helpers worth extracting later

Start with checked symbol-byte ranges and relocations within a symbol's owning
section. Define behavior for undefined, absolute, common and zero-size symbols,
invalid section references, aliases and ranges that overflow or exceed file
bytes. Return all candidates for duplicate names rather than silently choosing
one. Preserve raw relocation types, targets and explicit versus implicit addends.

Keep function-boundary inference, executable-section selection, disassembly,
control-flow recovery, relocation application and Lean source generation in
consumers until they have a shared contract. A lossless syntax tree that retains
padding and unknown bytes has a different contract from a semantic object-file
reader; do not replace one with the other.

The enabled WebAssembly reader is available for tooling, but WebAssembly
validation and execution conventions remain separate future work.
