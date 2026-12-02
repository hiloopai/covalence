use covalence_lib_dasl::Value;
use covalence_lib_object::object::{
    self, Architecture, Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget,
    SectionFlags, SymbolKind,
};
use covalence_wasm_analyzer::BlockId;
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
use std::collections::{BTreeMap, HashMap};

use crate::pipeline::{Error, PipelineStore, integer, record};

pub(crate) struct Artifact {
    pub path: String,
    pub cid: BlockId,
    pub arch: String,
    pub metadata: BlockId,
    pub len: u64,
    pub functions: Vec<Function>,
}

pub(crate) struct Function {
    pub symbol: String,
    pub section: String,
    section_index: usize,
    pub address: u64,
    pub offset: u64,
    pub size: u64,
    pub section_end: u64,
    pub alignment: u64,
    pub ir: BlockId,
    pub text: BlockId,
    pub digest: String,
    pub edges: Vec<Edge>,
}

pub(crate) struct Edge {
    pub site: u64,
    pub target: CallTarget,
    pub kind: &'static str,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CallTarget {
    pub symbol: String,
    location: Option<(usize, u64)>,
}

impl CallTarget {
    fn from_symbol<'data>(symbol: impl ObjectSymbol<'data>) -> Self {
        Self {
            symbol: String::from_utf8_lossy(symbol.name_bytes().unwrap_or_default()).into_owned(),
            location: symbol
                .section_index()
                .map(|section| (section.0, symbol.address())),
        }
    }

    pub fn local(&self, locations: &HashMap<(usize, u64, &str), usize>) -> Option<usize> {
        let (section, address) = self.location?;
        locations.get(&(section, address, &self.symbol)).copied()
    }
}

impl Artifact {
    pub fn locations(&self) -> HashMap<(usize, u64, &str), usize> {
        self.functions
            .iter()
            .enumerate()
            .map(|(index, function)| {
                (
                    (
                        function.section_index,
                        function.address,
                        function.symbol.as_str(),
                    ),
                    index,
                )
            })
            .collect()
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidElf(message.into())
}

pub(crate) fn extract(
    store: &PipelineStore,
    path: String,
    cid: BlockId,
) -> Result<Artifact, Error> {
    let elf = store.read(cid)?;
    let file = object::File::parse(&*elf).map_err(|error| invalid(error.to_string()))?;
    if file.format() != object::BinaryFormat::Elf {
        return Err(invalid("artifact is not ELF"));
    }
    let arch = file.architecture();
    let relocatable = file.kind() == object::ObjectKind::Relocatable;
    let alignment = if arch == Architecture::Aarch64 { 4 } else { 1 };
    let mut functions = Vec::new();
    let mut sections = Vec::new();
    let mut targets = BTreeMap::new();
    for sym in file.symbols().chain(file.dynamic_symbols()) {
        if sym.kind() == SymbolKind::Text && !sym.is_undefined() {
            targets
                .entry(sym.address())
                .or_insert_with(|| CallTarget::from_symbol(sym));
        }
    }

    for section in file.sections() {
        if !matches!(section.flags(), SectionFlags::Elf { sh_flags, .. } if sh_flags & object::elf::SHF_EXECINSTR == object::elf::SHF_EXECINSTR)
        {
            continue;
        }
        let Some((base, section_len)) = section.file_range() else {
            continue;
        };
        let end = base
            .checked_add(section_len)
            .ok_or_else(|| invalid("section extent overflow"))?;
        let data = section.data().map_err(|error| invalid(error.to_string()))?;
        let mut symbols = file
            .symbols()
            .chain(file.dynamic_symbols())
            .filter(|sym| {
                sym.kind() == SymbolKind::Text && sym.section_index() == Some(section.index())
            })
            .map(|sym| {
                (
                    sym.address(),
                    sym.size(),
                    String::from_utf8_lossy(sym.name_bytes().unwrap_or_default()).into_owned(),
                )
            })
            .collect::<Vec<_>>();
        symbols.sort_unstable();
        symbols.dedup();
        let relocations = section.relocations().collect::<Vec<_>>();
        let section_name = section
            .name()
            .map_err(|err| invalid(err.to_string()))?
            .to_owned();
        sections.push(record(
            "vc.cov.elf.section.v1",
            [
                ("name", Value::String(section_name.clone())),
                ("index", integer(section.index().0 as u64)),
                ("vaddr", integer(section.address())),
                ("file_offset", integer(base)),
                ("size", integer(section_len)),
                ("alignment", integer(section.align())),
            ],
        ));
        for (address, size, symbol) in symbols {
            let relative = address
                .checked_sub(section.address())
                .ok_or_else(|| invalid("symbol precedes its section"))?;
            let offset = base
                .checked_add(relative)
                .ok_or_else(|| invalid("symbol offset overflow"))?;
            let last = relative.checked_add(size);
            let text = last
                .and_then(|last| {
                    data.get(usize::try_from(relative).ok()?..usize::try_from(last).ok()?)
                })
                .unwrap_or_default();
            let mut edges = Vec::new();
            let mut refs = Vec::new();
            let mut relocation_sites = BTreeMap::new();
            let mut normalized = text.to_vec();
            let direct = direct_calls(arch, file.is_little_endian(), address, text);
            let is_call_site = |offset| {
                direct
                    .binary_search_by_key(&offset, |(site, _)| *site)
                    .is_ok()
            };
            for (site, relocation) in &relocations {
                let Some(within) = site.checked_sub(relative).filter(|within| *within < size)
                else {
                    continue;
                };
                let target = match relocation.target() {
                    RelocationTarget::Symbol(index) => file
                        .symbol_by_index(index)
                        .ok()
                        .map(CallTarget::from_symbol),
                    _ => None,
                };
                let flags = relocation.flags();
                let field = normalized.get_mut(within as usize..).unwrap_or_default();
                let call = match (arch, flags) {
                    (
                        Architecture::X86_64,
                        RelocationFlags::Elf {
                            r_type: object::elf::R_X86_64_PLT32 | object::elf::R_X86_64_PC32,
                        },
                    ) if within.checked_sub(1).is_some_and(is_call_site) => {
                        if let Some(displacement) = field.get_mut(..4) {
                            displacement.fill(0);
                        }
                        Some(within - 1)
                    }
                    (
                        Architecture::Aarch64,
                        RelocationFlags::Elf {
                            r_type: object::elf::R_AARCH64_CALL26,
                        },
                    ) if is_call_site(within) => {
                        if let Some(word) = field.get_mut(..4) {
                            let value = if file.is_little_endian() {
                                u32::from_le_bytes(word.try_into().unwrap())
                            } else {
                                u32::from_be_bytes(word.try_into().unwrap())
                            } & 0xfc00_0000;
                            word.copy_from_slice(&if file.is_little_endian() {
                                value.to_le_bytes()
                            } else {
                                value.to_be_bytes()
                            });
                        }
                        Some(within)
                    }
                    _ => None,
                };
                refs.push(record(
                    "vc.cov.elf.relocation.v1",
                    [
                        ("offset", integer(within)),
                        ("kind", Value::String(format!("{flags:?}"))),
                        (
                            "target",
                            target
                                .as_ref()
                                .map_or(Value::Null, |target| Value::String(target.symbol.clone())),
                        ),
                        ("addend", Value::Integer(relocation.addend())),
                    ],
                ));
                if let (Some(site), Some(target)) = (call, target) {
                    relocation_sites.insert(site, ());
                    edges.push(Edge {
                        site,
                        target,
                        kind: "relocation",
                    });
                }
            }
            if !relocatable {
                for (site, destination) in direct {
                    if relocation_sites.contains_key(&site) {
                        continue;
                    }
                    if let Some(target) = targets.get(&destination) {
                        edges.push(Edge {
                            site,
                            target: target.clone(),
                            kind: "direct",
                        });
                    }
                }
            }
            edges.sort_by(|a, b| (a.site, &a.target, a.kind).cmp(&(b.site, &b.target, b.kind)));
            let text = store.raw(text.to_vec().into())?;
            let digest = blake3::hash(&normalized).to_hex().to_string();
            let ir = store.value(&record(
                "vc.cov.elf.fn-ir.v1",
                [
                    ("artifact", Value::Link(cid)),
                    ("path", Value::String(path.clone())),
                    ("symbol", Value::String(symbol.clone())),
                    ("section", Value::String(section_name.clone())),
                    ("section_index", integer(section.index().0 as u64)),
                    ("vaddr", integer(address)),
                    ("file_offset", integer(offset)),
                    ("size", integer(size)),
                    ("text", Value::Link(text)),
                    ("text_blake3", Value::String(digest.clone())),
                    ("relocations", Value::List(refs)),
                    (
                        "calls",
                        Value::List(edges.iter().map(Edge::value).collect()),
                    ),
                ],
            ))?;
            functions.push(Function {
                symbol,
                section: section_name.clone(),
                section_index: section.index().0,
                address,
                offset,
                size,
                section_end: end,
                alignment,
                ir,
                text,
                digest,
                edges,
            });
        }
    }
    functions.sort_by(|a, b| {
        (&a.section, a.address, &a.symbol, a.size).cmp(&(&b.section, b.address, &b.symbol, b.size))
    });
    let metadata = store.value(&record(
        "vc.cov.elf.artifact.v1",
        [
            ("artifact", Value::Link(cid)),
            ("path", Value::String(path.clone())),
            ("arch", Value::String(format!("{arch:?}"))),
            ("kind", Value::String(format!("{:?}", file.kind()))),
            ("little_endian", Value::Bool(file.is_little_endian())),
            ("is_64", Value::Bool(file.is_64())),
            ("entry", integer(file.entry())),
            ("sections", Value::List(sections)),
        ],
    ))?;
    Ok(Artifact {
        path,
        cid,
        arch: format!("{arch:?}"),
        metadata,
        len: elf.len() as u64,
        functions,
    })
}

impl Edge {
    fn value(&self) -> Value {
        record(
            "vc.cov.elf.call.v1",
            [
                ("site", integer(self.site)),
                ("target", Value::String(self.target.symbol.clone())),
                (
                    "target_location",
                    self.target.location.map_or(Value::Null, |(section, addr)| {
                        Value::List(vec![integer(section as u64), integer(addr)])
                    }),
                ),
                ("kind", Value::String(self.kind.into())),
            ],
        )
    }
}

fn direct_calls(arch: Architecture, little: bool, address: u64, text: &[u8]) -> Vec<(u64, u64)> {
    match arch {
        Architecture::X86_64 => Decoder::with_ip(64, text, address, DecoderOptions::NONE)
            .into_iter()
            .filter(|op| op.mnemonic() == Mnemonic::Call && op.op0_kind() == OpKind::NearBranch64)
            .map(|op| (op.ip().wrapping_sub(address), op.near_branch_target()))
            .collect(),
        Architecture::Aarch64 => text
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, word)| {
                let bytes = *word;
                let word = if little {
                    u32::from_le_bytes(bytes)
                } else {
                    u32::from_be_bytes(bytes)
                };
                let site = (i * 4) as u64;
                let displacement = (((word << 6) as i32) >> 4) as i64;
                (word >> 26 == 0b100101).then(|| {
                    (
                        site,
                        address.wrapping_add(site).wrapping_add_signed(displacement),
                    )
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use std::process::Command;

    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;

    use super::*;

    #[test]
    fn extracts_a_compiled_elf_when_a_c_compiler_is_available() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("sample.c");
        let binary = dir.path().join("sample");
        std::fs::write(
            &source,
            "int callee(int n) { return n + 1; }\nint main(void) { return callee(7); }\n",
        )
        .unwrap();
        let result = Command::new("cc")
            .arg("-O0")
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .output();
        let output = match result {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            result => result.unwrap(),
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let store = PipelineStore(MemoryCas::default().into_dyn());
        let cid = store.raw(std::fs::read(binary).unwrap().into()).unwrap();
        let artifact = extract(&store, "sample".into(), cid).unwrap();
        let main = artifact
            .functions
            .iter()
            .find(|function| function.symbol == "main")
            .unwrap();
        assert!(main.size > 0);
        assert!(
            main.edges
                .iter()
                .any(|edge| edge.target.symbol == "callee" && edge.kind == "direct")
        );
    }
}
