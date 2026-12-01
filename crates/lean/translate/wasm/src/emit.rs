//! Translation from `wasmparser` payloads to Lean terms of Silmaril's Core 3.0
//! source syntax. Every term is produced as a string; compound terms used as
//! arguments are parenthesised.

use crate::{Error, Result};
use std::fmt::Write as _;
use wasmparser::{
    AbstractHeapType, BlockType, Catch, CompositeInnerType, ConstExpr, DataKind, ElementItems,
    ElementKind, ExternalKind, FieldType, FunctionBody, GlobalType, HeapType, Imports, MemArg,
    MemoryType, Operator, OperatorsReader, Parser, Payload, RecGroup, RefType, StorageType,
    TableInit, TableType, TagType, TypeRef, UnpackedIndex, ValType, WasmFeatures,
};

fn unsup<T>(what: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported(what.into()))
}

fn malformed<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Malformed(why.into()))
}

/// Maximum number of declared locals we are willing to expand into a list.
const MAX_LOCALS: u64 = 100_000;

fn idx(i: u32) -> String {
    format!("⟨{i}⟩")
}

fn list<I: IntoIterator<Item = String>>(items: I) -> String {
    let v: Vec<String> = items.into_iter().collect();
    format!("[{}]", v.join(", "))
}

fn lean_string(s: &str) -> String {
    covalence_lean_emit::string_literal(s)
}

/// Resolves a type index to the module's type index space. `rec_start` is the
/// index of the first type of the enclosing recursion group, if any.
fn type_index(u: UnpackedIndex, rec_start: Option<u32>) -> Result<u32> {
    match u {
        UnpackedIndex::Module(i) => Ok(i),
        UnpackedIndex::RecGroup(i) => match rec_start {
            Some(s) => Ok(s + i),
            None => malformed("recursion-group-relative type index outside a type definition"),
        },
        UnpackedIndex::Id(_) => malformed("canonicalized core type id in decoded syntax"),
    }
}

fn abs_heap(ty: AbstractHeapType) -> Result<&'static str> {
    use AbstractHeapType::*;
    Ok(match ty {
        Func => ".func",
        Extern => ".extern",
        Any => ".any",
        None => ".none",
        NoExtern => ".noextern",
        NoFunc => ".nofunc",
        Eq => ".eq",
        Struct => ".struct",
        Array => ".array",
        I31 => ".i31",
        Exn => ".exn",
        NoExn => ".noexn",
        Cont | NoCont => return unsup("continuation heap types (stack-switching proposal)"),
    })
}

fn heap_type(h: HeapType, rs: Option<u32>) -> Result<String> {
    match h {
        HeapType::Abstract { shared: true, .. } => {
            unsup("shared heap types (shared-everything-threads proposal)")
        }
        HeapType::Abstract { shared: false, ty } => Ok(format!("(.abstract {})", abs_heap(ty)?)),
        HeapType::Concrete(u) => Ok(format!("(.typeIdx {})", idx(type_index(u, rs)?))),
        HeapType::Exact(_) => unsup("exact heap types (custom-descriptors proposal)"),
    }
}

fn ref_type(r: RefType, rs: Option<u32>) -> Result<String> {
    Ok(format!(
        "⟨{}, {}⟩",
        r.is_nullable(),
        heap_type(r.heap_type(), rs)?
    ))
}

fn val_type(v: ValType, rs: Option<u32>) -> Result<String> {
    Ok(match v {
        ValType::I32 => ".i32".into(),
        ValType::I64 => ".i64".into(),
        ValType::F32 => ".f32".into(),
        ValType::F64 => ".f64".into(),
        ValType::V128 => ".v128".into(),
        ValType::Ref(r) => format!("(.ref {})", ref_type(r, rs)?),
    })
}

fn val_types(vs: &[ValType], rs: Option<u32>) -> Result<String> {
    Ok(list(
        vs.iter()
            .map(|v| val_type(*v, rs))
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn mutability(m: bool) -> &'static str {
    if m { ".var" } else { ".const" }
}

fn field_type(f: &FieldType, rs: Option<u32>) -> Result<String> {
    let st = match f.element_type {
        StorageType::I8 => "(.packed .i8)".to_string(),
        StorageType::I16 => "(.packed .i16)".to_string(),
        StorageType::Val(v) => format!("(.val {})", val_type(v, rs)?),
    };
    Ok(format!("⟨{}, {}⟩", mutability(f.mutable), st))
}

fn rec_group(g: &RecGroup, start: u32) -> Result<String> {
    let rs = Some(start);
    let mut subs = Vec::new();
    for st in g.types() {
        if st.supertype_idxs.len() > 1 {
            return unsup("multiple supertypes (outside Wasm 3.0)");
        }
        let ct = &st.composite_type;
        if ct.shared {
            return unsup("shared composite types (shared-everything-threads proposal)");
        }
        if ct.descriptor_idx.is_some() || ct.describes_idx.is_some() {
            return unsup("descriptor/describes clauses (custom-descriptors proposal)");
        }
        let body = match &ct.inner {
            CompositeInnerType::Func(f) => format!(
                "(.func ⟨{}, {}⟩)",
                val_types(f.params(), rs)?,
                val_types(f.results(), rs)?
            ),
            CompositeInnerType::Struct(s) => format!(
                "(.struct {})",
                list(
                    s.fields
                        .iter()
                        .map(|f| field_type(f, rs))
                        .collect::<Result<Vec<_>>>()?
                )
            ),
            CompositeInnerType::Array(a) => format!("(.array {})", field_type(&a.0, rs)?),
            CompositeInnerType::Cont(_) => {
                return unsup("continuation types (stack-switching proposal)");
            }
        };
        let supers = list(
            st.supertype_idxs
                .iter()
                .map(|p| Ok(idx(type_index(p.unpack(), rs)?)))
                .collect::<Result<Vec<_>>>()?,
        );
        subs.push(format!("⟨{}, {}, {}⟩", st.is_final, supers, body));
    }
    Ok(format!("⟨{}⟩", list(subs)))
}

fn limits(min: u64, max: Option<u64>) -> String {
    match max {
        Some(m) => format!("⟨{min}, some {m}⟩"),
        None => format!("⟨{min}, none⟩"),
    }
}

fn addr(is64: bool) -> &'static str {
    if is64 { ".i64" } else { ".i32" }
}

fn memory_type(m: &MemoryType) -> Result<String> {
    if m.shared {
        return unsup("shared memories (threads proposal)");
    }
    if m.page_size_log2.is_some() {
        return unsup("custom page sizes (custom-page-sizes proposal)");
    }
    Ok(format!(
        "⟨{}, {}⟩",
        addr(m.memory64),
        limits(m.initial, m.maximum)
    ))
}

fn table_type(t: &TableType) -> Result<String> {
    if t.shared {
        return unsup("shared tables (shared-everything-threads proposal)");
    }
    Ok(format!(
        "⟨{}, {}, {}⟩",
        addr(t.table64),
        limits(t.initial, t.maximum),
        ref_type(t.element_type, None)?
    ))
}

fn global_type(g: &GlobalType) -> Result<String> {
    if g.shared {
        return unsup("shared globals (shared-everything-threads proposal)");
    }
    Ok(format!(
        "⟨{}, {}⟩",
        mutability(g.mutable),
        val_type(g.content_type, None)?
    ))
}

fn tag_type(t: &TagType) -> String {
    idx(t.func_type_idx)
}

fn block_type(b: BlockType) -> Result<String> {
    Ok(match b {
        BlockType::Empty => ".empty".into(),
        BlockType::Type(v) => format!("(.value {})", val_type(v, None)?),
        BlockType::FuncType(i) => format!("(.typeIdx {})", idx(i)),
    })
}

fn memarg(m: &MemArg) -> String {
    format!("{} ⟨{}, {}⟩", idx(m.memory), m.align, m.offset)
}

/// Structured-control reconstruction from the flat operator stream.
enum Kind {
    Top,
    Block(String),
    Loop(String),
    If(String),
    Else(String, Vec<String>),
    Try(String, String),
}

struct Frame {
    kind: Kind,
    body: Vec<String>,
}

/// Translates an operator sequence terminated by the final `end`.
fn expr(mut ops: OperatorsReader<'_>) -> Result<String> {
    let mut stack = vec![Frame {
        kind: Kind::Top,
        body: Vec::new(),
    }];
    loop {
        let op = ops.read()?;
        match op {
            Operator::Block { blockty } => stack.push(Frame {
                kind: Kind::Block(block_type(blockty)?),
                body: Vec::new(),
            }),
            Operator::Loop { blockty } => stack.push(Frame {
                kind: Kind::Loop(block_type(blockty)?),
                body: Vec::new(),
            }),
            Operator::If { blockty } => stack.push(Frame {
                kind: Kind::If(block_type(blockty)?),
                body: Vec::new(),
            }),
            Operator::TryTable { try_table } => {
                let catches = try_table
                    .catches
                    .iter()
                    .map(|c| match *c {
                        Catch::One { tag, label } => format!(".catch_ {} {}", idx(tag), idx(label)),
                        Catch::OneRef { tag, label } => {
                            format!(".catchRef {} {}", idx(tag), idx(label))
                        }
                        Catch::All { label } => format!(".catchAll {}", idx(label)),
                        Catch::AllRef { label } => format!(".catchAllRef {}", idx(label)),
                    })
                    .collect::<Vec<_>>();
                stack.push(Frame {
                    kind: Kind::Try(block_type(try_table.ty)?, list(catches)),
                    body: Vec::new(),
                })
            }
            Operator::Else => {
                let f = stack.pop().unwrap();
                match f.kind {
                    Kind::If(bt) => stack.push(Frame {
                        kind: Kind::Else(bt, f.body),
                        body: Vec::new(),
                    }),
                    _ => return malformed("`else` without matching `if`"),
                }
            }
            Operator::End => {
                let f = stack.pop().unwrap();
                let body = list(f.body);
                let term = match f.kind {
                    Kind::Top => {
                        ops.finish()?;
                        return Ok(body);
                    }
                    Kind::Block(bt) => format!(".block {bt} {body}"),
                    Kind::Loop(bt) => format!(".loop {bt} {body}"),
                    Kind::If(bt) => format!(".if_ {bt} {body} []"),
                    Kind::Else(bt, then) => format!(".if_ {bt} {} {body}", list(then)),
                    Kind::Try(bt, catches) => format!(".tryTable {bt} {catches} {body}"),
                };
                stack.last_mut().unwrap().body.push(term);
            }
            op => {
                let term = instr(&op)?;
                stack.last_mut().unwrap().body.push(term);
            }
        }
    }
}

fn const_expr(e: &ConstExpr<'_>) -> Result<String> {
    expr(e.get_operators_reader())
}

fn instr(op: &Operator<'_>) -> Result<String> {
    use Operator as O;
    let ld = |t: &str, p: Option<(&str, &str)>, m: &MemArg| match p {
        None => format!(".intLoad {t} none {}", memarg(m)),
        Some((sz, sg)) => format!(".intLoad {t} (some ({sz}, {sg})) {}", memarg(m)),
    };
    let st = |t: &str, p: Option<&str>, m: &MemArg| match p {
        None => format!(".intStore {t} none {}", memarg(m)),
        Some(sz) => format!(".intStore {t} (some {sz}) {}", memarg(m)),
    };
    let s = |x: &str| x.to_string();
    let ib = |t: &str, o: &str| format!(".intBinOp {t} {o}");
    let iu = |t: &str, o: &str| format!(".intUnOp {t} {o}");
    let ir = |t: &str, o: &str| format!(".intRelOp {t} {o}");
    let fb = |t: &str, o: &str| format!(".floatBinOp {t} {o}");
    let fu = |t: &str, o: &str| format!(".floatUnOp {t} {o}");
    let fr = |t: &str, o: &str| format!(".floatRelOp {t} {o}");
    let cv = |o: &str| format!(".convert {o}");
    let vib = |sh: &str, o: &str| format!(".vecIntBinOp {sh} {o}");
    let viu = |sh: &str, o: &str| format!(".vecIntUnOp {sh} {o}");
    let vir = |sh: &str, o: &str| format!(".vecIntRelOp {sh} {o}");
    let vfb = |sh: &str, o: &str| format!(".vecFloatBinOp {sh} {o}");
    let vfu = |sh: &str, o: &str| format!(".vecFloatUnOp {sh} {o}");
    let vfr = |sh: &str, o: &str| format!(".vecFloatRelOp {sh} {o}");
    let vsh = |sh: &str, o: &str| format!(".vecShiftOp {sh} {o}");
    let vcv = |a: &str, b: &str, o: &str| format!(".vecConvert {a} {b} {o}");
    let vxb = |a: &str, b: &str, o: &str| format!(".vecExtBinOp {a} {b} {o}");
    let lane_ld = |sz: &str, m: &MemArg, l: u8| format!(".vecLoadLane {sz} {} {l}", memarg(m));
    let lane_st = |sz: &str, m: &MemArg, l: u8| format!(".vecStoreLane {sz} {} {l}", memarg(m));
    let vld = |o: &str, m: &MemArg| format!(".vecLoad {o} {}", memarg(m));
    let xl = |sh: &str, sg: &str, l: u8| format!(".vecExtractLane {sh} {sg} {l}");
    let rl = |sh: &str, l: u8| format!(".vecReplaceLane {sh} {l}");
    Ok(match op {
        // Control (the structured forms are handled by `expr`).
        O::Unreachable => s(".unreachable"),
        O::Nop => s(".nop"),
        O::Br { relative_depth } => format!(".br {}", idx(*relative_depth)),
        O::BrIf { relative_depth } => format!(".brIf {}", idx(*relative_depth)),
        O::BrTable { targets } => {
            let ts = targets
                .targets()
                .collect::<std::result::Result<Vec<u32>, _>>()?;
            format!(
                ".brTable {} {}",
                list(ts.into_iter().map(idx)),
                idx(targets.default())
            )
        }
        O::BrOnNull { relative_depth } => format!(".brOnNull {}", idx(*relative_depth)),
        O::BrOnNonNull { relative_depth } => format!(".brOnNonNull {}", idx(*relative_depth)),
        O::BrOnCast {
            relative_depth,
            from_ref_type,
            to_ref_type,
        } => format!(
            ".brOnCast {} {} {}",
            idx(*relative_depth),
            ref_type(*from_ref_type, None)?,
            ref_type(*to_ref_type, None)?
        ),
        O::BrOnCastFail {
            relative_depth,
            from_ref_type,
            to_ref_type,
        } => format!(
            ".brOnCastFail {} {} {}",
            idx(*relative_depth),
            ref_type(*from_ref_type, None)?,
            ref_type(*to_ref_type, None)?
        ),
        O::Return => s(".return_"),
        O::Call { function_index } => format!(".call {}", idx(*function_index)),
        O::CallRef { type_index } => format!(".callRef {}", idx(*type_index)),
        O::CallIndirect {
            type_index,
            table_index,
        } => {
            format!(".callIndirect {} {}", idx(*table_index), idx(*type_index))
        }
        O::ReturnCall { function_index } => format!(".returnCall {}", idx(*function_index)),
        O::ReturnCallRef { type_index } => format!(".returnCallRef {}", idx(*type_index)),
        O::ReturnCallIndirect {
            type_index,
            table_index,
        } => {
            format!(
                ".returnCallIndirect {} {}",
                idx(*table_index),
                idx(*type_index)
            )
        }
        O::Throw { tag_index } => format!(".throw {}", idx(*tag_index)),
        O::ThrowRef => s(".throwRef"),
        // Parametric.
        O::Drop => s(".drop"),
        O::Select => s(".select none"),
        O::TypedSelect { ty } => format!(".select (some [{}])", val_type(*ty, None)?),
        O::TypedSelectMulti { tys } => format!(".select (some {})", val_types(tys, None)?),
        // Variables.
        O::LocalGet { local_index } => format!(".localGet {}", idx(*local_index)),
        O::LocalSet { local_index } => format!(".localSet {}", idx(*local_index)),
        O::LocalTee { local_index } => format!(".localTee {}", idx(*local_index)),
        O::GlobalGet { global_index } => format!(".globalGet {}", idx(*global_index)),
        O::GlobalSet { global_index } => format!(".globalSet {}", idx(*global_index)),
        // Tables.
        O::TableGet { table } => format!(".tableGet {}", idx(*table)),
        O::TableSet { table } => format!(".tableSet {}", idx(*table)),
        O::TableSize { table } => format!(".tableSize {}", idx(*table)),
        O::TableGrow { table } => format!(".tableGrow {}", idx(*table)),
        O::TableFill { table } => format!(".tableFill {}", idx(*table)),
        O::TableCopy {
            dst_table,
            src_table,
        } => {
            format!(".tableCopy {} {}", idx(*dst_table), idx(*src_table))
        }
        O::TableInit { elem_index, table } => {
            format!(".tableInit {} {}", idx(*table), idx(*elem_index))
        }
        O::ElemDrop { elem_index } => format!(".elemDrop {}", idx(*elem_index)),
        // Memory.
        O::I32Load { memarg } => ld(".i32", None, memarg),
        O::I64Load { memarg } => ld(".i64", None, memarg),
        O::F32Load { memarg } => format!(".floatLoad .f32 {}", self::memarg(memarg)),
        O::F64Load { memarg } => format!(".floatLoad .f64 {}", self::memarg(memarg)),
        O::I32Load8S { memarg } => ld(".i32", Some((".i8", ".signed")), memarg),
        O::I32Load8U { memarg } => ld(".i32", Some((".i8", ".unsigned")), memarg),
        O::I32Load16S { memarg } => ld(".i32", Some((".i16", ".signed")), memarg),
        O::I32Load16U { memarg } => ld(".i32", Some((".i16", ".unsigned")), memarg),
        O::I64Load8S { memarg } => ld(".i64", Some((".i8", ".signed")), memarg),
        O::I64Load8U { memarg } => ld(".i64", Some((".i8", ".unsigned")), memarg),
        O::I64Load16S { memarg } => ld(".i64", Some((".i16", ".signed")), memarg),
        O::I64Load16U { memarg } => ld(".i64", Some((".i16", ".unsigned")), memarg),
        O::I64Load32S { memarg } => ld(".i64", Some((".i32", ".signed")), memarg),
        O::I64Load32U { memarg } => ld(".i64", Some((".i32", ".unsigned")), memarg),
        O::I32Store { memarg } => st(".i32", None, memarg),
        O::I64Store { memarg } => st(".i64", None, memarg),
        O::F32Store { memarg } => format!(".floatStore .f32 {}", self::memarg(memarg)),
        O::F64Store { memarg } => format!(".floatStore .f64 {}", self::memarg(memarg)),
        O::I32Store8 { memarg } => st(".i32", Some(".i8"), memarg),
        O::I32Store16 { memarg } => st(".i32", Some(".i16"), memarg),
        O::I64Store8 { memarg } => st(".i64", Some(".i8"), memarg),
        O::I64Store16 { memarg } => st(".i64", Some(".i16"), memarg),
        O::I64Store32 { memarg } => st(".i64", Some(".i32"), memarg),
        O::MemorySize { mem } => format!(".memorySize {}", idx(*mem)),
        O::MemoryGrow { mem } => format!(".memoryGrow {}", idx(*mem)),
        O::MemoryFill { mem } => format!(".memoryFill {}", idx(*mem)),
        O::MemoryCopy { dst_mem, src_mem } => {
            format!(".memoryCopy {} {}", idx(*dst_mem), idx(*src_mem))
        }
        O::MemoryInit { data_index, mem } => {
            format!(".memoryInit {} {}", idx(*mem), idx(*data_index))
        }
        O::DataDrop { data_index } => format!(".dataDrop {}", idx(*data_index)),
        // References.
        O::RefNull { hty } => format!(".refNull {}", heap_type(*hty, None)?),
        O::RefIsNull => s(".refIsNull"),
        O::RefAsNonNull => s(".refAsNonNull"),
        O::RefEq => s(".refEq"),
        O::RefFunc { function_index } => format!(".refFunc {}", idx(*function_index)),
        O::RefTestNonNull { hty } => format!(".refTest ⟨false, {}⟩", heap_type(*hty, None)?),
        O::RefTestNullable { hty } => format!(".refTest ⟨true, {}⟩", heap_type(*hty, None)?),
        O::RefCastNonNull { hty } => format!(".refCast ⟨false, {}⟩", heap_type(*hty, None)?),
        O::RefCastNullable { hty } => format!(".refCast ⟨true, {}⟩", heap_type(*hty, None)?),
        O::RefI31 => s(".refI31"),
        O::I31GetS => s(".i31Get .signed"),
        O::I31GetU => s(".i31Get .unsigned"),
        O::AnyConvertExtern => s(".anyConvertExtern"),
        O::ExternConvertAny => s(".externConvertAny"),
        // Aggregates.
        O::StructNew { struct_type_index } => format!(".structNew {}", idx(*struct_type_index)),
        O::StructNewDefault { struct_type_index } => {
            format!(".structNewDefault {}", idx(*struct_type_index))
        }
        O::StructGet {
            struct_type_index,
            field_index,
        } => {
            format!(
                ".structGet none {} {}",
                idx(*struct_type_index),
                idx(*field_index)
            )
        }
        O::StructGetS {
            struct_type_index,
            field_index,
        } => format!(
            ".structGet (some .signed) {} {}",
            idx(*struct_type_index),
            idx(*field_index)
        ),
        O::StructGetU {
            struct_type_index,
            field_index,
        } => format!(
            ".structGet (some .unsigned) {} {}",
            idx(*struct_type_index),
            idx(*field_index)
        ),
        O::StructSet {
            struct_type_index,
            field_index,
        } => {
            format!(
                ".structSet {} {}",
                idx(*struct_type_index),
                idx(*field_index)
            )
        }
        O::ArrayNew { array_type_index } => format!(".arrayNew {}", idx(*array_type_index)),
        O::ArrayNewDefault { array_type_index } => {
            format!(".arrayNewDefault {}", idx(*array_type_index))
        }
        O::ArrayNewFixed {
            array_type_index,
            array_size,
        } => {
            format!(".arrayNewFixed {} {}", idx(*array_type_index), array_size)
        }
        O::ArrayNewData {
            array_type_index,
            array_data_index,
        } => {
            format!(
                ".arrayNewData {} {}",
                idx(*array_type_index),
                idx(*array_data_index)
            )
        }
        O::ArrayNewElem {
            array_type_index,
            array_elem_index,
        } => {
            format!(
                ".arrayNewElem {} {}",
                idx(*array_type_index),
                idx(*array_elem_index)
            )
        }
        O::ArrayGet { array_type_index } => format!(".arrayGet none {}", idx(*array_type_index)),
        O::ArrayGetS { array_type_index } => {
            format!(".arrayGet (some .signed) {}", idx(*array_type_index))
        }
        O::ArrayGetU { array_type_index } => {
            format!(".arrayGet (some .unsigned) {}", idx(*array_type_index))
        }
        O::ArraySet { array_type_index } => format!(".arraySet {}", idx(*array_type_index)),
        O::ArrayLen => s(".arrayLen"),
        O::ArrayFill { array_type_index } => format!(".arrayFill {}", idx(*array_type_index)),
        O::ArrayCopy {
            array_type_index_dst,
            array_type_index_src,
        } => format!(
            ".arrayCopy {} {}",
            idx(*array_type_index_dst),
            idx(*array_type_index_src)
        ),
        O::ArrayInitData {
            array_type_index,
            array_data_index,
        } => {
            format!(
                ".arrayInitData {} {}",
                idx(*array_type_index),
                idx(*array_data_index)
            )
        }
        O::ArrayInitElem {
            array_type_index,
            array_elem_index,
        } => {
            format!(
                ".arrayInitElem {} {}",
                idx(*array_type_index),
                idx(*array_elem_index)
            )
        }
        // Numeric constants.
        O::I32Const { value } => format!(".intConst .i32 0x{:08x}", *value as u32),
        O::I64Const { value } => format!(".intConst .i64 0x{:016x}", *value as u64),
        O::F32Const { value } => format!(".floatConst .f32 0x{:08x}", value.bits()),
        O::F64Const { value } => format!(".floatConst .f64 0x{:016x}", value.bits()),
        // i32 / i64 tests, comparisons, arithmetic.
        O::I32Eqz => s(".intTestOp .i32 .eqz"),
        O::I64Eqz => s(".intTestOp .i64 .eqz"),
        O::I32Eq => ir(".i32", ".eq"),
        O::I32Ne => ir(".i32", ".ne"),
        O::I32LtS => ir(".i32", "(.lt .signed)"),
        O::I32LtU => ir(".i32", "(.lt .unsigned)"),
        O::I32GtS => ir(".i32", "(.gt .signed)"),
        O::I32GtU => ir(".i32", "(.gt .unsigned)"),
        O::I32LeS => ir(".i32", "(.le .signed)"),
        O::I32LeU => ir(".i32", "(.le .unsigned)"),
        O::I32GeS => ir(".i32", "(.ge .signed)"),
        O::I32GeU => ir(".i32", "(.ge .unsigned)"),
        O::I64Eq => ir(".i64", ".eq"),
        O::I64Ne => ir(".i64", ".ne"),
        O::I64LtS => ir(".i64", "(.lt .signed)"),
        O::I64LtU => ir(".i64", "(.lt .unsigned)"),
        O::I64GtS => ir(".i64", "(.gt .signed)"),
        O::I64GtU => ir(".i64", "(.gt .unsigned)"),
        O::I64LeS => ir(".i64", "(.le .signed)"),
        O::I64LeU => ir(".i64", "(.le .unsigned)"),
        O::I64GeS => ir(".i64", "(.ge .signed)"),
        O::I64GeU => ir(".i64", "(.ge .unsigned)"),
        O::F32Eq => fr(".f32", ".eq"),
        O::F32Ne => fr(".f32", ".ne"),
        O::F32Lt => fr(".f32", ".lt"),
        O::F32Gt => fr(".f32", ".gt"),
        O::F32Le => fr(".f32", ".le"),
        O::F32Ge => fr(".f32", ".ge"),
        O::F64Eq => fr(".f64", ".eq"),
        O::F64Ne => fr(".f64", ".ne"),
        O::F64Lt => fr(".f64", ".lt"),
        O::F64Gt => fr(".f64", ".gt"),
        O::F64Le => fr(".f64", ".le"),
        O::F64Ge => fr(".f64", ".ge"),
        O::I32Clz => iu(".i32", ".clz"),
        O::I32Ctz => iu(".i32", ".ctz"),
        O::I32Popcnt => iu(".i32", ".popcnt"),
        O::I64Clz => iu(".i64", ".clz"),
        O::I64Ctz => iu(".i64", ".ctz"),
        O::I64Popcnt => iu(".i64", ".popcnt"),
        O::I32Extend8S => iu(".i32", "(.extend .i8)"),
        O::I32Extend16S => iu(".i32", "(.extend .i16)"),
        O::I64Extend8S => iu(".i64", "(.extend .i8)"),
        O::I64Extend16S => iu(".i64", "(.extend .i16)"),
        O::I64Extend32S => iu(".i64", "(.extend .i32)"),
        O::I32Add => ib(".i32", ".add"),
        O::I32Sub => ib(".i32", ".sub"),
        O::I32Mul => ib(".i32", ".mul"),
        O::I32DivS => ib(".i32", "(.div .signed)"),
        O::I32DivU => ib(".i32", "(.div .unsigned)"),
        O::I32RemS => ib(".i32", "(.rem .signed)"),
        O::I32RemU => ib(".i32", "(.rem .unsigned)"),
        O::I32And => ib(".i32", ".and"),
        O::I32Or => ib(".i32", ".or"),
        O::I32Xor => ib(".i32", ".xor"),
        O::I32Shl => ib(".i32", ".shl"),
        O::I32ShrS => ib(".i32", "(.shr .signed)"),
        O::I32ShrU => ib(".i32", "(.shr .unsigned)"),
        O::I32Rotl => ib(".i32", ".rotl"),
        O::I32Rotr => ib(".i32", ".rotr"),
        O::I64Add => ib(".i64", ".add"),
        O::I64Sub => ib(".i64", ".sub"),
        O::I64Mul => ib(".i64", ".mul"),
        O::I64DivS => ib(".i64", "(.div .signed)"),
        O::I64DivU => ib(".i64", "(.div .unsigned)"),
        O::I64RemS => ib(".i64", "(.rem .signed)"),
        O::I64RemU => ib(".i64", "(.rem .unsigned)"),
        O::I64And => ib(".i64", ".and"),
        O::I64Or => ib(".i64", ".or"),
        O::I64Xor => ib(".i64", ".xor"),
        O::I64Shl => ib(".i64", ".shl"),
        O::I64ShrS => ib(".i64", "(.shr .signed)"),
        O::I64ShrU => ib(".i64", "(.shr .unsigned)"),
        O::I64Rotl => ib(".i64", ".rotl"),
        O::I64Rotr => ib(".i64", ".rotr"),
        // Floats.
        O::F32Abs => fu(".f32", ".abs"),
        O::F32Neg => fu(".f32", ".neg"),
        O::F32Ceil => fu(".f32", ".ceil"),
        O::F32Floor => fu(".f32", ".floor"),
        O::F32Trunc => fu(".f32", ".trunc"),
        O::F32Nearest => fu(".f32", ".nearest"),
        O::F32Sqrt => fu(".f32", ".sqrt"),
        O::F64Abs => fu(".f64", ".abs"),
        O::F64Neg => fu(".f64", ".neg"),
        O::F64Ceil => fu(".f64", ".ceil"),
        O::F64Floor => fu(".f64", ".floor"),
        O::F64Trunc => fu(".f64", ".trunc"),
        O::F64Nearest => fu(".f64", ".nearest"),
        O::F64Sqrt => fu(".f64", ".sqrt"),
        O::F32Add => fb(".f32", ".add"),
        O::F32Sub => fb(".f32", ".sub"),
        O::F32Mul => fb(".f32", ".mul"),
        O::F32Div => fb(".f32", ".div"),
        O::F32Min => fb(".f32", ".min"),
        O::F32Max => fb(".f32", ".max"),
        O::F32Copysign => fb(".f32", ".copysign"),
        O::F64Add => fb(".f64", ".add"),
        O::F64Sub => fb(".f64", ".sub"),
        O::F64Mul => fb(".f64", ".mul"),
        O::F64Div => fb(".f64", ".div"),
        O::F64Min => fb(".f64", ".min"),
        O::F64Max => fb(".f64", ".max"),
        O::F64Copysign => fb(".f64", ".copysign"),
        // Conversions.
        O::I32WrapI64 => cv(".wrap"),
        O::I64ExtendI32S => cv("(.extend .signed)"),
        O::I64ExtendI32U => cv("(.extend .unsigned)"),
        O::I32TruncF32S => cv("(.trunc .f32 .i32 .signed)"),
        O::I32TruncF32U => cv("(.trunc .f32 .i32 .unsigned)"),
        O::I32TruncF64S => cv("(.trunc .f64 .i32 .signed)"),
        O::I32TruncF64U => cv("(.trunc .f64 .i32 .unsigned)"),
        O::I64TruncF32S => cv("(.trunc .f32 .i64 .signed)"),
        O::I64TruncF32U => cv("(.trunc .f32 .i64 .unsigned)"),
        O::I64TruncF64S => cv("(.trunc .f64 .i64 .signed)"),
        O::I64TruncF64U => cv("(.trunc .f64 .i64 .unsigned)"),
        O::I32TruncSatF32S => cv("(.truncSat .f32 .i32 .signed)"),
        O::I32TruncSatF32U => cv("(.truncSat .f32 .i32 .unsigned)"),
        O::I32TruncSatF64S => cv("(.truncSat .f64 .i32 .signed)"),
        O::I32TruncSatF64U => cv("(.truncSat .f64 .i32 .unsigned)"),
        O::I64TruncSatF32S => cv("(.truncSat .f32 .i64 .signed)"),
        O::I64TruncSatF32U => cv("(.truncSat .f32 .i64 .unsigned)"),
        O::I64TruncSatF64S => cv("(.truncSat .f64 .i64 .signed)"),
        O::I64TruncSatF64U => cv("(.truncSat .f64 .i64 .unsigned)"),
        O::F32ConvertI32S => cv("(.convert .i32 .f32 .signed)"),
        O::F32ConvertI32U => cv("(.convert .i32 .f32 .unsigned)"),
        O::F32ConvertI64S => cv("(.convert .i64 .f32 .signed)"),
        O::F32ConvertI64U => cv("(.convert .i64 .f32 .unsigned)"),
        O::F64ConvertI32S => cv("(.convert .i32 .f64 .signed)"),
        O::F64ConvertI32U => cv("(.convert .i32 .f64 .unsigned)"),
        O::F64ConvertI64S => cv("(.convert .i64 .f64 .signed)"),
        O::F64ConvertI64U => cv("(.convert .i64 .f64 .unsigned)"),
        O::F32DemoteF64 => cv(".demote"),
        O::F64PromoteF32 => cv(".promote"),
        O::I32ReinterpretF32 => cv("(.reinterpretInt .f32)"),
        O::I64ReinterpretF64 => cv("(.reinterpretInt .f64)"),
        O::F32ReinterpretI32 => cv("(.reinterpretFloat .i32)"),
        O::F64ReinterpretI64 => cv("(.reinterpretFloat .i64)"),
        // Vector memory.
        O::V128Load { memarg } => vld(".full", memarg),
        O::V128Load8x8S { memarg } => vld("(.extend8x8 .signed)", memarg),
        O::V128Load8x8U { memarg } => vld("(.extend8x8 .unsigned)", memarg),
        O::V128Load16x4S { memarg } => vld("(.extend16x4 .signed)", memarg),
        O::V128Load16x4U { memarg } => vld("(.extend16x4 .unsigned)", memarg),
        O::V128Load32x2S { memarg } => vld("(.extend32x2 .signed)", memarg),
        O::V128Load32x2U { memarg } => vld("(.extend32x2 .unsigned)", memarg),
        O::V128Load8Splat { memarg } => vld("(.splat .i8)", memarg),
        O::V128Load16Splat { memarg } => vld("(.splat .i16)", memarg),
        O::V128Load32Splat { memarg } => vld("(.splat .i32)", memarg),
        O::V128Load64Splat { memarg } => vld("(.splat .i64)", memarg),
        O::V128Load32Zero { memarg } => vld(".zero32", memarg),
        O::V128Load64Zero { memarg } => vld(".zero64", memarg),
        O::V128Store { memarg } => format!(".vecStore {}", self::memarg(memarg)),
        O::V128Load8Lane { memarg, lane } => lane_ld(".i8", memarg, *lane),
        O::V128Load16Lane { memarg, lane } => lane_ld(".i16", memarg, *lane),
        O::V128Load32Lane { memarg, lane } => lane_ld(".i32", memarg, *lane),
        O::V128Load64Lane { memarg, lane } => lane_ld(".i64", memarg, *lane),
        O::V128Store8Lane { memarg, lane } => lane_st(".i8", memarg, *lane),
        O::V128Store16Lane { memarg, lane } => lane_st(".i16", memarg, *lane),
        O::V128Store32Lane { memarg, lane } => lane_st(".i32", memarg, *lane),
        O::V128Store64Lane { memarg, lane } => lane_st(".i64", memarg, *lane),
        // Vector constants, lanes, shuffles.
        O::V128Const { value } => {
            format!(".vecConst 0x{:032x}", u128::from_le_bytes(*value.bytes()))
        }
        O::I8x16Shuffle { lanes } => {
            format!(".vecShuffle {}", list(lanes.iter().map(|l| l.to_string())))
        }
        O::I8x16ExtractLaneS { lane } => xl("(.int .i8x16)", "(some .signed)", *lane),
        O::I8x16ExtractLaneU { lane } => xl("(.int .i8x16)", "(some .unsigned)", *lane),
        O::I16x8ExtractLaneS { lane } => xl("(.int .i16x8)", "(some .signed)", *lane),
        O::I16x8ExtractLaneU { lane } => xl("(.int .i16x8)", "(some .unsigned)", *lane),
        O::I32x4ExtractLane { lane } => xl("(.int .i32x4)", "none", *lane),
        O::I64x2ExtractLane { lane } => xl("(.int .i64x2)", "none", *lane),
        O::F32x4ExtractLane { lane } => xl("(.float .f32x4)", "none", *lane),
        O::F64x2ExtractLane { lane } => xl("(.float .f64x2)", "none", *lane),
        O::I8x16ReplaceLane { lane } => rl("(.int .i8x16)", *lane),
        O::I16x8ReplaceLane { lane } => rl("(.int .i16x8)", *lane),
        O::I32x4ReplaceLane { lane } => rl("(.int .i32x4)", *lane),
        O::I64x2ReplaceLane { lane } => rl("(.int .i64x2)", *lane),
        O::F32x4ReplaceLane { lane } => rl("(.float .f32x4)", *lane),
        O::F64x2ReplaceLane { lane } => rl("(.float .f64x2)", *lane),
        O::I8x16Swizzle => s(".vecSwizzle .swizzle"),
        O::I8x16RelaxedSwizzle => s(".vecSwizzle .relaxedSwizzle"),
        O::I8x16Splat => s(".vecSplat (.int .i8x16)"),
        O::I16x8Splat => s(".vecSplat (.int .i16x8)"),
        O::I32x4Splat => s(".vecSplat (.int .i32x4)"),
        O::I64x2Splat => s(".vecSplat (.int .i64x2)"),
        O::F32x4Splat => s(".vecSplat (.float .f32x4)"),
        O::F64x2Splat => s(".vecSplat (.float .f64x2)"),
        // Vector comparisons.
        O::I8x16Eq => vir(".i8x16", ".eq"),
        O::I8x16Ne => vir(".i8x16", ".ne"),
        O::I8x16LtS => vir(".i8x16", "(.lt .signed)"),
        O::I8x16LtU => vir(".i8x16", "(.lt .unsigned)"),
        O::I8x16GtS => vir(".i8x16", "(.gt .signed)"),
        O::I8x16GtU => vir(".i8x16", "(.gt .unsigned)"),
        O::I8x16LeS => vir(".i8x16", "(.le .signed)"),
        O::I8x16LeU => vir(".i8x16", "(.le .unsigned)"),
        O::I8x16GeS => vir(".i8x16", "(.ge .signed)"),
        O::I8x16GeU => vir(".i8x16", "(.ge .unsigned)"),
        O::I16x8Eq => vir(".i16x8", ".eq"),
        O::I16x8Ne => vir(".i16x8", ".ne"),
        O::I16x8LtS => vir(".i16x8", "(.lt .signed)"),
        O::I16x8LtU => vir(".i16x8", "(.lt .unsigned)"),
        O::I16x8GtS => vir(".i16x8", "(.gt .signed)"),
        O::I16x8GtU => vir(".i16x8", "(.gt .unsigned)"),
        O::I16x8LeS => vir(".i16x8", "(.le .signed)"),
        O::I16x8LeU => vir(".i16x8", "(.le .unsigned)"),
        O::I16x8GeS => vir(".i16x8", "(.ge .signed)"),
        O::I16x8GeU => vir(".i16x8", "(.ge .unsigned)"),
        O::I32x4Eq => vir(".i32x4", ".eq"),
        O::I32x4Ne => vir(".i32x4", ".ne"),
        O::I32x4LtS => vir(".i32x4", "(.lt .signed)"),
        O::I32x4LtU => vir(".i32x4", "(.lt .unsigned)"),
        O::I32x4GtS => vir(".i32x4", "(.gt .signed)"),
        O::I32x4GtU => vir(".i32x4", "(.gt .unsigned)"),
        O::I32x4LeS => vir(".i32x4", "(.le .signed)"),
        O::I32x4LeU => vir(".i32x4", "(.le .unsigned)"),
        O::I32x4GeS => vir(".i32x4", "(.ge .signed)"),
        O::I32x4GeU => vir(".i32x4", "(.ge .unsigned)"),
        O::I64x2Eq => vir(".i64x2", ".eq"),
        O::I64x2Ne => vir(".i64x2", ".ne"),
        O::I64x2LtS => vir(".i64x2", "(.lt .signed)"),
        O::I64x2GtS => vir(".i64x2", "(.gt .signed)"),
        O::I64x2LeS => vir(".i64x2", "(.le .signed)"),
        O::I64x2GeS => vir(".i64x2", "(.ge .signed)"),
        O::F32x4Eq => vfr(".f32x4", ".eq"),
        O::F32x4Ne => vfr(".f32x4", ".ne"),
        O::F32x4Lt => vfr(".f32x4", ".lt"),
        O::F32x4Gt => vfr(".f32x4", ".gt"),
        O::F32x4Le => vfr(".f32x4", ".le"),
        O::F32x4Ge => vfr(".f32x4", ".ge"),
        O::F64x2Eq => vfr(".f64x2", ".eq"),
        O::F64x2Ne => vfr(".f64x2", ".ne"),
        O::F64x2Lt => vfr(".f64x2", ".lt"),
        O::F64x2Gt => vfr(".f64x2", ".gt"),
        O::F64x2Le => vfr(".f64x2", ".le"),
        O::F64x2Ge => vfr(".f64x2", ".ge"),
        // Bitwise vector ops.
        O::V128Not => s(".vecUnOp .not"),
        O::V128And => s(".vecBinOp .and"),
        O::V128AndNot => s(".vecBinOp .andnot"),
        O::V128Or => s(".vecBinOp .or"),
        O::V128Xor => s(".vecBinOp .xor"),
        O::V128Bitselect => s(".vecTernOp .bitselect"),
        O::V128AnyTrue => s(".vecTestOp .anyTrue"),
        // Integer vector ops.
        O::I8x16Abs => viu(".i8x16", ".abs"),
        O::I8x16Neg => viu(".i8x16", ".neg"),
        O::I8x16Popcnt => viu(".i8x16", ".popcnt"),
        O::I16x8Abs => viu(".i16x8", ".abs"),
        O::I16x8Neg => viu(".i16x8", ".neg"),
        O::I32x4Abs => viu(".i32x4", ".abs"),
        O::I32x4Neg => viu(".i32x4", ".neg"),
        O::I64x2Abs => viu(".i64x2", ".abs"),
        O::I64x2Neg => viu(".i64x2", ".neg"),
        O::I8x16AllTrue => s(".vecAllTrue .i8x16"),
        O::I16x8AllTrue => s(".vecAllTrue .i16x8"),
        O::I32x4AllTrue => s(".vecAllTrue .i32x4"),
        O::I64x2AllTrue => s(".vecAllTrue .i64x2"),
        O::I8x16Bitmask => s(".vecBitmask .i8x16"),
        O::I16x8Bitmask => s(".vecBitmask .i16x8"),
        O::I32x4Bitmask => s(".vecBitmask .i32x4"),
        O::I64x2Bitmask => s(".vecBitmask .i64x2"),
        O::I8x16NarrowI16x8S => s(".vecNarrow .i16x8 .i8x16 .signed"),
        O::I8x16NarrowI16x8U => s(".vecNarrow .i16x8 .i8x16 .unsigned"),
        O::I16x8NarrowI32x4S => s(".vecNarrow .i32x4 .i16x8 .signed"),
        O::I16x8NarrowI32x4U => s(".vecNarrow .i32x4 .i16x8 .unsigned"),
        O::I8x16Shl => vsh(".i8x16", ".shl"),
        O::I8x16ShrS => vsh(".i8x16", "(.shr .signed)"),
        O::I8x16ShrU => vsh(".i8x16", "(.shr .unsigned)"),
        O::I16x8Shl => vsh(".i16x8", ".shl"),
        O::I16x8ShrS => vsh(".i16x8", "(.shr .signed)"),
        O::I16x8ShrU => vsh(".i16x8", "(.shr .unsigned)"),
        O::I32x4Shl => vsh(".i32x4", ".shl"),
        O::I32x4ShrS => vsh(".i32x4", "(.shr .signed)"),
        O::I32x4ShrU => vsh(".i32x4", "(.shr .unsigned)"),
        O::I64x2Shl => vsh(".i64x2", ".shl"),
        O::I64x2ShrS => vsh(".i64x2", "(.shr .signed)"),
        O::I64x2ShrU => vsh(".i64x2", "(.shr .unsigned)"),
        O::I8x16Add => vib(".i8x16", ".add"),
        O::I8x16AddSatS => vib(".i8x16", "(.addSat .signed)"),
        O::I8x16AddSatU => vib(".i8x16", "(.addSat .unsigned)"),
        O::I8x16Sub => vib(".i8x16", ".sub"),
        O::I8x16SubSatS => vib(".i8x16", "(.subSat .signed)"),
        O::I8x16SubSatU => vib(".i8x16", "(.subSat .unsigned)"),
        O::I8x16MinS => vib(".i8x16", "(.min .signed)"),
        O::I8x16MinU => vib(".i8x16", "(.min .unsigned)"),
        O::I8x16MaxS => vib(".i8x16", "(.max .signed)"),
        O::I8x16MaxU => vib(".i8x16", "(.max .unsigned)"),
        O::I8x16AvgrU => vib(".i8x16", ".avgrU"),
        O::I16x8Add => vib(".i16x8", ".add"),
        O::I16x8AddSatS => vib(".i16x8", "(.addSat .signed)"),
        O::I16x8AddSatU => vib(".i16x8", "(.addSat .unsigned)"),
        O::I16x8Sub => vib(".i16x8", ".sub"),
        O::I16x8SubSatS => vib(".i16x8", "(.subSat .signed)"),
        O::I16x8SubSatU => vib(".i16x8", "(.subSat .unsigned)"),
        O::I16x8Mul => vib(".i16x8", ".mul"),
        O::I16x8MinS => vib(".i16x8", "(.min .signed)"),
        O::I16x8MinU => vib(".i16x8", "(.min .unsigned)"),
        O::I16x8MaxS => vib(".i16x8", "(.max .signed)"),
        O::I16x8MaxU => vib(".i16x8", "(.max .unsigned)"),
        O::I16x8AvgrU => vib(".i16x8", ".avgrU"),
        O::I16x8Q15MulrSatS => vib(".i16x8", ".q15mulrSatS"),
        O::I16x8RelaxedQ15mulrS => vib(".i16x8", ".relaxedQ15mulrS"),
        O::I32x4Add => vib(".i32x4", ".add"),
        O::I32x4Sub => vib(".i32x4", ".sub"),
        O::I32x4Mul => vib(".i32x4", ".mul"),
        O::I32x4MinS => vib(".i32x4", "(.min .signed)"),
        O::I32x4MinU => vib(".i32x4", "(.min .unsigned)"),
        O::I32x4MaxS => vib(".i32x4", "(.max .signed)"),
        O::I32x4MaxU => vib(".i32x4", "(.max .unsigned)"),
        O::I64x2Add => vib(".i64x2", ".add"),
        O::I64x2Sub => vib(".i64x2", ".sub"),
        O::I64x2Mul => vib(".i64x2", ".mul"),
        O::I16x8ExtAddPairwiseI8x16S => s(".vecExtUnOp .i8x16 .i16x8 (.extaddPairwise .signed)"),
        O::I16x8ExtAddPairwiseI8x16U => s(".vecExtUnOp .i8x16 .i16x8 (.extaddPairwise .unsigned)"),
        O::I32x4ExtAddPairwiseI16x8S => s(".vecExtUnOp .i16x8 .i32x4 (.extaddPairwise .signed)"),
        O::I32x4ExtAddPairwiseI16x8U => s(".vecExtUnOp .i16x8 .i32x4 (.extaddPairwise .unsigned)"),
        O::I16x8ExtMulLowI8x16S => vxb(".i8x16", ".i16x8", "(.extmul .low .signed)"),
        O::I16x8ExtMulHighI8x16S => vxb(".i8x16", ".i16x8", "(.extmul .high .signed)"),
        O::I16x8ExtMulLowI8x16U => vxb(".i8x16", ".i16x8", "(.extmul .low .unsigned)"),
        O::I16x8ExtMulHighI8x16U => vxb(".i8x16", ".i16x8", "(.extmul .high .unsigned)"),
        O::I32x4ExtMulLowI16x8S => vxb(".i16x8", ".i32x4", "(.extmul .low .signed)"),
        O::I32x4ExtMulHighI16x8S => vxb(".i16x8", ".i32x4", "(.extmul .high .signed)"),
        O::I32x4ExtMulLowI16x8U => vxb(".i16x8", ".i32x4", "(.extmul .low .unsigned)"),
        O::I32x4ExtMulHighI16x8U => vxb(".i16x8", ".i32x4", "(.extmul .high .unsigned)"),
        O::I64x2ExtMulLowI32x4S => vxb(".i32x4", ".i64x2", "(.extmul .low .signed)"),
        O::I64x2ExtMulHighI32x4S => vxb(".i32x4", ".i64x2", "(.extmul .high .signed)"),
        O::I64x2ExtMulLowI32x4U => vxb(".i32x4", ".i64x2", "(.extmul .low .unsigned)"),
        O::I64x2ExtMulHighI32x4U => vxb(".i32x4", ".i64x2", "(.extmul .high .unsigned)"),
        O::I32x4DotI16x8S => vxb(".i16x8", ".i32x4", ".dotS"),
        O::I16x8RelaxedDotI8x16I7x16S => vxb(".i8x16", ".i16x8", ".relaxedDotS"),
        O::I32x4RelaxedDotI8x16I7x16AddS => s(".vecExtTernOp .i8x16 .i32x4 .relaxedDotAddS"),
        O::I16x8ExtendLowI8x16S => vcv("(.int .i8x16)", "(.int .i16x8)", "(.extend .low .signed)"),
        O::I16x8ExtendHighI8x16S => {
            vcv("(.int .i8x16)", "(.int .i16x8)", "(.extend .high .signed)")
        }
        O::I16x8ExtendLowI8x16U => {
            vcv("(.int .i8x16)", "(.int .i16x8)", "(.extend .low .unsigned)")
        }
        O::I16x8ExtendHighI8x16U => vcv(
            "(.int .i8x16)",
            "(.int .i16x8)",
            "(.extend .high .unsigned)",
        ),
        O::I32x4ExtendLowI16x8S => vcv("(.int .i16x8)", "(.int .i32x4)", "(.extend .low .signed)"),
        O::I32x4ExtendHighI16x8S => {
            vcv("(.int .i16x8)", "(.int .i32x4)", "(.extend .high .signed)")
        }
        O::I32x4ExtendLowI16x8U => {
            vcv("(.int .i16x8)", "(.int .i32x4)", "(.extend .low .unsigned)")
        }
        O::I32x4ExtendHighI16x8U => vcv(
            "(.int .i16x8)",
            "(.int .i32x4)",
            "(.extend .high .unsigned)",
        ),
        O::I64x2ExtendLowI32x4S => vcv("(.int .i32x4)", "(.int .i64x2)", "(.extend .low .signed)"),
        O::I64x2ExtendHighI32x4S => {
            vcv("(.int .i32x4)", "(.int .i64x2)", "(.extend .high .signed)")
        }
        O::I64x2ExtendLowI32x4U => {
            vcv("(.int .i32x4)", "(.int .i64x2)", "(.extend .low .unsigned)")
        }
        O::I64x2ExtendHighI32x4U => vcv(
            "(.int .i32x4)",
            "(.int .i64x2)",
            "(.extend .high .unsigned)",
        ),
        O::I8x16RelaxedLaneselect => s(".vecIntTernOp .i8x16 .relaxedLaneSelect"),
        O::I16x8RelaxedLaneselect => s(".vecIntTernOp .i16x8 .relaxedLaneSelect"),
        O::I32x4RelaxedLaneselect => s(".vecIntTernOp .i32x4 .relaxedLaneSelect"),
        O::I64x2RelaxedLaneselect => s(".vecIntTernOp .i64x2 .relaxedLaneSelect"),
        // Float vector ops.
        O::F32x4Ceil => vfu(".f32x4", ".ceil"),
        O::F32x4Floor => vfu(".f32x4", ".floor"),
        O::F32x4Trunc => vfu(".f32x4", ".trunc"),
        O::F32x4Nearest => vfu(".f32x4", ".nearest"),
        O::F32x4Abs => vfu(".f32x4", ".abs"),
        O::F32x4Neg => vfu(".f32x4", ".neg"),
        O::F32x4Sqrt => vfu(".f32x4", ".sqrt"),
        O::F64x2Ceil => vfu(".f64x2", ".ceil"),
        O::F64x2Floor => vfu(".f64x2", ".floor"),
        O::F64x2Trunc => vfu(".f64x2", ".trunc"),
        O::F64x2Nearest => vfu(".f64x2", ".nearest"),
        O::F64x2Abs => vfu(".f64x2", ".abs"),
        O::F64x2Neg => vfu(".f64x2", ".neg"),
        O::F64x2Sqrt => vfu(".f64x2", ".sqrt"),
        O::F32x4Add => vfb(".f32x4", ".add"),
        O::F32x4Sub => vfb(".f32x4", ".sub"),
        O::F32x4Mul => vfb(".f32x4", ".mul"),
        O::F32x4Div => vfb(".f32x4", ".div"),
        O::F32x4Min => vfb(".f32x4", ".min"),
        O::F32x4Max => vfb(".f32x4", ".max"),
        O::F32x4PMin => vfb(".f32x4", ".pmin"),
        O::F32x4PMax => vfb(".f32x4", ".pmax"),
        O::F32x4RelaxedMin => vfb(".f32x4", ".relaxedMin"),
        O::F32x4RelaxedMax => vfb(".f32x4", ".relaxedMax"),
        O::F64x2Add => vfb(".f64x2", ".add"),
        O::F64x2Sub => vfb(".f64x2", ".sub"),
        O::F64x2Mul => vfb(".f64x2", ".mul"),
        O::F64x2Div => vfb(".f64x2", ".div"),
        O::F64x2Min => vfb(".f64x2", ".min"),
        O::F64x2Max => vfb(".f64x2", ".max"),
        O::F64x2PMin => vfb(".f64x2", ".pmin"),
        O::F64x2PMax => vfb(".f64x2", ".pmax"),
        O::F64x2RelaxedMin => vfb(".f64x2", ".relaxedMin"),
        O::F64x2RelaxedMax => vfb(".f64x2", ".relaxedMax"),
        O::F32x4RelaxedMadd => s(".vecFloatTernOp .f32x4 .relaxedMadd"),
        O::F32x4RelaxedNmadd => s(".vecFloatTernOp .f32x4 .relaxedNmadd"),
        O::F64x2RelaxedMadd => s(".vecFloatTernOp .f64x2 .relaxedMadd"),
        O::F64x2RelaxedNmadd => s(".vecFloatTernOp .f64x2 .relaxedNmadd"),
        // Vector conversions.
        O::I32x4TruncSatF32x4S => vcv(
            "(.float .f32x4)",
            "(.int .i32x4)",
            "(.truncSat .signed false)",
        ),
        O::I32x4TruncSatF32x4U => vcv(
            "(.float .f32x4)",
            "(.int .i32x4)",
            "(.truncSat .unsigned false)",
        ),
        O::I32x4TruncSatF64x2SZero => vcv(
            "(.float .f64x2)",
            "(.int .i32x4)",
            "(.truncSat .signed true)",
        ),
        O::I32x4TruncSatF64x2UZero => vcv(
            "(.float .f64x2)",
            "(.int .i32x4)",
            "(.truncSat .unsigned true)",
        ),
        O::I32x4RelaxedTruncF32x4S => vcv(
            "(.float .f32x4)",
            "(.int .i32x4)",
            "(.relaxedTrunc .signed false)",
        ),
        O::I32x4RelaxedTruncF32x4U => vcv(
            "(.float .f32x4)",
            "(.int .i32x4)",
            "(.relaxedTrunc .unsigned false)",
        ),
        O::I32x4RelaxedTruncF64x2SZero => vcv(
            "(.float .f64x2)",
            "(.int .i32x4)",
            "(.relaxedTrunc .signed true)",
        ),
        O::I32x4RelaxedTruncF64x2UZero => vcv(
            "(.float .f64x2)",
            "(.int .i32x4)",
            "(.relaxedTrunc .unsigned true)",
        ),
        O::F32x4ConvertI32x4S => vcv(
            "(.int .i32x4)",
            "(.float .f32x4)",
            "(.convert none .signed)",
        ),
        O::F32x4ConvertI32x4U => vcv(
            "(.int .i32x4)",
            "(.float .f32x4)",
            "(.convert none .unsigned)",
        ),
        O::F64x2ConvertLowI32x4S => vcv(
            "(.int .i32x4)",
            "(.float .f64x2)",
            "(.convert (some .low) .signed)",
        ),
        O::F64x2ConvertLowI32x4U => vcv(
            "(.int .i32x4)",
            "(.float .f64x2)",
            "(.convert (some .low) .unsigned)",
        ),
        O::F32x4DemoteF64x2Zero => vcv("(.float .f64x2)", "(.float .f32x4)", ".demoteZero"),
        O::F64x2PromoteLowF32x4 => vcv("(.float .f32x4)", "(.float .f64x2)", ".promoteLow"),
        // Structured control is handled by the caller.
        O::Block { .. } | O::Loop { .. } | O::If { .. } | O::Else | O::End | O::TryTable { .. } => {
            unreachable!("structured control handled in `expr`")
        }
        // Everything else is outside the Wasm 3.0 Core syntax.
        O::Try { .. } | O::Catch { .. } | O::Rethrow { .. } | O::Delegate { .. } | O::CatchAll => {
            return unsup(format!("{op:?} (legacy exception handling)"));
        }
        O::MemoryDiscard { .. } => return unsup(format!("{op:?} (memory-control proposal)")),
        O::I64Add128 | O::I64Sub128 | O::I64MulWideS | O::I64MulWideU => {
            return unsup(format!("{op:?} (wide-arithmetic proposal)"));
        }
        O::ContNew { .. }
        | O::ContBind { .. }
        | O::Suspend { .. }
        | O::Resume { .. }
        | O::ResumeThrow { .. }
        | O::ResumeThrowRef { .. }
        | O::Switch { .. } => return unsup(format!("{op:?} (stack-switching proposal)")),
        O::StructNewDesc { .. }
        | O::StructNewDefaultDesc { .. }
        | O::RefGetDesc { .. }
        | O::RefCastDescEqNonNull { .. }
        | O::RefCastDescEqNullable { .. }
        | O::BrOnCastDescEq { .. }
        | O::BrOnCastDescEqFail { .. } => {
            return unsup(format!("{op:?} (custom-descriptors proposal)"));
        }
        other => {
            return unsup(format!(
                "{other:?} (not in the Wasm 3.0 core syntax: threads, shared-everything-threads or another proposal)"
            ));
        }
    })
}

struct Out {
    types: Vec<String>,
    imports: Vec<String>,
    func_types: Vec<u32>,
    tables: Vec<String>,
    memories: Vec<String>,
    tags: Vec<String>,
    globals: Vec<String>,
    exports: Vec<String>,
    start: Option<u32>,
    elems: Vec<String>,
    data_count: Option<u32>,
    uses_data_count: bool,
    codes: Vec<String>,
    data: Vec<String>,
}

fn uses_data_index(body: &FunctionBody<'_>) -> Result<bool> {
    let mut ops = body.get_operators_reader()?;
    while !ops.eof() {
        if matches!(
            ops.read()?,
            Operator::MemoryInit { .. } | Operator::DataDrop { .. }
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn code(body: &FunctionBody<'_>) -> Result<(String, String)> {
    // The binary format bounds the total number of locals by 2^32 - 1 (beyond
    // that the module is malformed: "too many locals"); above `MAX_LOCALS` it is
    // an implementation limit of the generated Lean.
    let mut entries = Vec::new();
    let mut total: u64 = 0;
    for l in body.get_locals_reader()? {
        let (n, t) = l?;
        total += n as u64;
        if total > u32::MAX as u64 {
            return malformed("too many locals");
        }
        entries.push((n, t));
    }
    if total > MAX_LOCALS {
        return unsup(format!("more than {MAX_LOCALS} locals in one function"));
    }
    let mut locals = Vec::new();
    for (n, t) in entries {
        let t = val_type(t, None)?;
        for _ in 0..n {
            locals.push(t.clone());
        }
    }
    Ok((list(locals), expr(body.get_operators_reader()?)?))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode(bytes: &[u8]) -> Result<Out> {
    let mut o = Out {
        types: vec![],
        imports: vec![],
        func_types: vec![],
        tables: vec![],
        memories: vec![],
        tags: vec![],
        globals: vec![],
        exports: vec![],
        start: None,
        elems: vec![],
        data_count: None,
        uses_data_count: false,
        codes: vec![],
        data: vec![],
    };
    let mut parser = Parser::new(0);
    parser.set_features(WasmFeatures::all());
    let mut ntypes: u32 = 0;
    for payload in parser.parse_all(bytes) {
        match payload? {
            Payload::Version { encoding, .. } => {
                if encoding != wasmparser::Encoding::Module {
                    return unsup("component binaries (only core modules are translated)");
                }
            }
            Payload::TypeSection(r) => {
                for g in r {
                    let g = g?;
                    let n = g.types().len() as u32;
                    o.types.push(rec_group(&g, ntypes)?);
                    ntypes += n;
                }
            }
            Payload::ImportSection(r) => {
                for group in r {
                    match group? {
                        Imports::Single(_, imp) => {
                            let xt = match imp.ty {
                                TypeRef::Func(i) => format!("(.func {})", idx(i)),
                                TypeRef::FuncExact(_) => {
                                    return unsup(
                                        "exact function imports (custom-descriptors proposal)",
                                    );
                                }
                                TypeRef::Table(t) => format!("(.table {})", table_type(&t)?),
                                TypeRef::Memory(m) => format!("(.memory {})", memory_type(&m)?),
                                TypeRef::Global(g) => format!("(.global {})", global_type(&g)?),
                                TypeRef::Tag(t) => format!("(.tag {})", tag_type(&t)),
                            };
                            o.imports.push(format!(
                                "⟨{}, {}, {}⟩",
                                lean_string(imp.module),
                                lean_string(imp.name),
                                xt
                            ));
                        }
                        _ => return unsup("compact import encoding (compact-imports proposal)"),
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for t in r {
                    o.func_types.push(t?);
                }
            }
            Payload::TableSection(r) => {
                for t in r {
                    let t = t?;
                    let tt = table_type(&t.ty)?;
                    let init = match t.init {
                        TableInit::RefNull => format!(
                            "[.refNull {}]",
                            heap_type(t.ty.element_type.heap_type(), None)?
                        ),
                        TableInit::Expr(e) => const_expr(&e)?,
                    };
                    o.tables.push(format!("⟨{tt}, {init}⟩"));
                }
            }
            Payload::MemorySection(r) => {
                for m in r {
                    o.memories.push(memory_type(&m?)?);
                }
            }
            Payload::TagSection(r) => {
                for t in r {
                    o.tags.push(tag_type(&t?));
                }
            }
            Payload::GlobalSection(r) => {
                for g in r {
                    let g = g?;
                    o.globals.push(format!(
                        "⟨{}, {}⟩",
                        global_type(&g.ty)?,
                        const_expr(&g.init_expr)?
                    ));
                }
            }
            Payload::ExportSection(r) => {
                for e in r {
                    let e = e?;
                    let x = match e.kind {
                        ExternalKind::Func => ".func",
                        ExternalKind::Table => ".table",
                        ExternalKind::Memory => ".memory",
                        ExternalKind::Global => ".global",
                        ExternalKind::Tag => ".tag",
                        ExternalKind::FuncExact => {
                            return unsup("exact function exports (custom-descriptors proposal)");
                        }
                    };
                    o.exports
                        .push(format!("⟨{}, ({x} {})⟩", lean_string(e.name), idx(e.index)));
                }
            }
            Payload::StartSection { func, .. } => o.start = Some(func),
            Payload::ElementSection(r) => {
                for e in r {
                    let e = e?;
                    let (ty, inits) = match e.items {
                        ElementItems::Functions(fs) => {
                            let mut v = vec![];
                            for f in fs {
                                v.push(format!("[.refFunc {}]", idx(f?)));
                            }
                            ("⟨false, (.abstract .func)⟩".to_string(), v)
                        }
                        ElementItems::Expressions(rt, es) => {
                            let mut v = vec![];
                            for x in es {
                                v.push(const_expr(&x?)?);
                            }
                            (ref_type(rt, None)?, v)
                        }
                    };
                    let mode = match e.kind {
                        ElementKind::Passive => ".passive".to_string(),
                        ElementKind::Declared => ".declarative".to_string(),
                        ElementKind::Active {
                            table_index,
                            offset_expr,
                        } => format!(
                            "(.active {} {})",
                            idx(table_index.unwrap_or(0)),
                            const_expr(&offset_expr)?
                        ),
                    };
                    o.elems.push(format!("⟨{ty}, {}, {mode}⟩", list(inits)));
                }
            }
            Payload::DataCountSection { count, .. } => o.data_count = Some(count),
            Payload::DataSection(r) => {
                for d in r {
                    let d = d?;
                    let mode = match d.kind {
                        DataKind::Passive => ".passive".to_string(),
                        DataKind::Active {
                            memory_index,
                            offset_expr,
                        } => {
                            format!(
                                "(.active {} {})",
                                idx(memory_index),
                                const_expr(&offset_expr)?
                            )
                        }
                    };
                    o.data.push(format!(
                        "⟨Silmaril.Wasm.Conformance.hexBytes \"{}\", {mode}⟩",
                        hex(d.data)
                    ));
                }
            }
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                let k = o.codes.len();
                let Some(&ty) = o.func_types.get(k) else {
                    return malformed("more code entries than function declarations");
                };
                if o.data_count.is_none() && uses_data_index(&body)? {
                    o.uses_data_count = true;
                }
                let (locals, body) = code(&body)?;
                o.codes.push(format!("⟨{}, {locals}, {body}⟩", idx(ty)));
            }
            Payload::CustomSection(_) => {}
            // Section ids outside Core 3.0 (0..=13): malformed per the binary format.
            Payload::UnknownSection { id, .. } => {
                return malformed(format!("malformed section id {id}"));
            }
            Payload::End(_) => {}
            other => {
                return unsup(format!("section {:?}", other.as_section().map(|s| s.0)));
            }
        }
    }
    if o.codes.len() != o.func_types.len() {
        return malformed("function and code section lengths differ");
    }
    if o.uses_data_count {
        return malformed("data count section required by memory.init/data.drop");
    }
    if let Some(n) = o.data_count
        && n as usize != o.data.len()
    {
        return malformed("data count and data section have inconsistent lengths");
    }
    Ok(o)
}

/// Lean source for a module. With `ns = Some(N)` a header-less fragment is
/// produced instead (helpers in `namespace N`, the module as `N.testModule`),
/// for concatenation into a multi-module file (`testsuite.mjs`).
pub fn module_to_lean(bytes: &[u8], with_main: bool, ns: Option<&str>) -> Result<String> {
    let rendered_ns = ns
        .map(|n| {
            let name = covalence_proof_ir::Name::new(n.split('.'))
                .map_err(|e| Error::Unsupported(format!("namespace: {e}")))?;
            covalence_lean_emit::Lean::default()
                .name(&name)
                .map_err(|e| Error::Unsupported(format!("namespace: {e}")))
        })
        .transpose()?;
    let ns = rendered_ns.as_deref();
    let o = decode(bytes)?;
    let mut s = String::new();
    let gns = ns.unwrap_or("WasmLeanGen");
    if ns.is_none() {
        s.push_str("-- Generated by tools/wasm-lean. Do not edit.\n");
        s.push_str("import Silmaril.Wasm.Conformance.Runner\n\n");
        s.push_str("set_option maxRecDepth 100000\nset_option maxHeartbeats 0\n\n");
        s.push_str("open Silmaril.Wasm\n\n");
    }
    let _ = writeln!(s, "namespace {gns}\n");
    let _ = writeln!(s, "def types : List RecType := {}\n", list(o.types));
    for (i, c) in o.codes.iter().enumerate() {
        let _ = writeln!(s, "def func{i} : Func := {c}\n");
    }
    let _ = writeln!(s, "end {gns}\n");
    match ns {
        Some(n) => {
            let _ = writeln!(s, "def {n}.testModule : Silmaril.Wasm.Module where");
        }
        None => s.push_str("def testModule : Silmaril.Wasm.Module where\n"),
    }
    let _ = writeln!(s, "  types := {gns}.types");
    let _ = writeln!(s, "  imports := {}", list(o.imports));
    let _ = writeln!(s, "  tags := {}", list(o.tags));
    let _ = writeln!(s, "  globals := {}", list(o.globals));
    let _ = writeln!(s, "  memories := {}", list(o.memories));
    let _ = writeln!(s, "  tables := {}", list(o.tables));
    let _ = writeln!(
        s,
        "  funcs := {}",
        list((0..o.codes.len()).map(|i| format!("{gns}.func{i}")))
    );
    let _ = writeln!(s, "  data := {}", list(o.data));
    let _ = writeln!(s, "  elems := {}", list(o.elems));
    let _ = writeln!(
        s,
        "  start := {}",
        match o.start {
            Some(f) => format!("some {}", idx(f)),
            None => "none".into(),
        }
    );
    let _ = writeln!(s, "  exports := {}", list(o.exports));
    if with_main {
        s.push_str(
            "\ndef main (args : List String) : IO UInt32 :=\n  Silmaril.Wasm.Conformance.main testModule args\n",
        );
    }
    Ok(s)
}

fn val_type_name(v: ValType) -> String {
    match v {
        ValType::I32 => "i32".into(),
        ValType::I64 => "i64".into(),
        ValType::F32 => "f32".into(),
        ValType::F64 => "f64".into(),
        ValType::V128 => "v128".into(),
        ValType::Ref(_) => "ref".into(),
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// JSON map from each function export to its parameter and result types
/// (used by the engine runners to convert arguments and results).
pub fn exports_json(bytes: &[u8]) -> Result<String> {
    let mut types: Vec<Option<(Vec<String>, Vec<String>)>> = vec![];
    let mut funcs: Vec<u32> = vec![];
    let mut exports: Vec<(String, u32)> = vec![];
    let mut imports_spectest = false;
    let mut parser = Parser::new(0);
    parser.set_features(WasmFeatures::all());
    for payload in parser.parse_all(bytes) {
        match payload? {
            Payload::TypeSection(r) => {
                for g in r {
                    for st in g?.types() {
                        types.push(match &st.composite_type.inner {
                            CompositeInnerType::Func(f) => Some((
                                f.params().iter().map(|v| val_type_name(*v)).collect(),
                                f.results().iter().map(|v| val_type_name(*v)).collect(),
                            )),
                            _ => None,
                        });
                    }
                }
            }
            Payload::ImportSection(r) => {
                for imp in r.into_imports() {
                    let imp = imp?;
                    if imp.module == "spectest" {
                        imports_spectest = true;
                    }
                    if let TypeRef::Func(t) | TypeRef::FuncExact(t) = imp.ty {
                        funcs.push(t);
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for t in r {
                    funcs.push(t?);
                }
            }
            Payload::ExportSection(r) => {
                for e in r {
                    let e = e?;
                    if matches!(e.kind, ExternalKind::Func | ExternalKind::FuncExact) {
                        exports.push((e.name.to_string(), e.index));
                    }
                }
            }
            _ => {}
        }
    }
    let q = |s: &String| format!("\"{s}\"");
    let mut entries = vec![];
    for (name, f) in exports {
        let Some(Some((ps, rs))) = funcs.get(f as usize).and_then(|t| types.get(*t as usize))
        else {
            return malformed(format!("export {name} has no function type"));
        };
        entries.push(format!(
            "{}:{{\"params\":[{}],\"results\":[{}]}}",
            json_string(&name),
            ps.iter().map(q).collect::<Vec<_>>().join(","),
            rs.iter().map(q).collect::<Vec<_>>().join(",")
        ));
    }
    Ok(format!(
        "{{\"importsSpectest\":{imports_spectest},\"exports\":{{{}}}}}",
        entries.join(",")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_subtype_indices_survive_binary_translation() {
        let bytes = wat::parse_str(
            "(module (type (sub (struct))) (rec (type (sub 0 (struct))) (type (func))))",
        )
        .unwrap();
        let source = module_to_lean(&bytes, false, Some("SubtypeTest"))
            .unwrap_or_else(|_| panic!("valid recursive subtype module was rejected"));
        assert!(source.contains("⟨false, [], (.struct [])⟩"), "{source}");
        assert!(source.contains("⟨false, [⟨0⟩], (.struct [])⟩"), "{source}");
        assert!(source.contains("⟨true, [], (.func ⟨[], []⟩)⟩"), "{source}");
    }

    #[test]
    fn multiple_inheritance_remains_outside_core_three() {
        let bytes = wat::parse_str(
            "(module (type (sub (struct))) (type (sub (struct))) (type (sub 0 1 (struct))))",
        )
        .unwrap();
        assert!(matches!(
            module_to_lean(&bytes, false, None),
            Err(Error::Unsupported(_))
        ));
    }
    #[test]
    fn namespace_is_a_name_not_executable_source() {
        let bytes = wat::parse_str("(module)").unwrap();
        assert!(module_to_lean(&bytes, false, Some("x\nend\naxiom bad : False")).is_err());
        assert!(module_to_lean(&bytes, false, Some("A..B")).is_err());
        let output = module_to_lean(&bytes, false, Some("end")).unwrap();
        assert!(output.contains("namespace «end»"));
        assert!(output.contains("def «end».testModule"));
    }
}
