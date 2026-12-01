//! A disposable IR for components that make ordered string calls.
//!
//! Every import and the one export have the WIT shape
//! `func(string) -> result<string, string>`. There is no application or proof
//! semantics here. The emitter writes core Wasm directly, then lets
//! `wit-component` connect and validate the canonical ABI.

use covalence_lib_error::snafu::{self, ResultExt};
use serde::{Deserialize, Serialize};
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataSection, EntityType, ExportKind, ExportSection,
    Function, FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction as Op, MemArg,
    MemorySection, MemoryType, Module, TypeSection, ValType,
};

const PAGE: u32 = 65_536;
const MAX_PAGES: u32 = 1024;
const RESULT: i32 = 0;
const CALL_RESULT: i32 = 16;

#[derive(Debug, snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    #[snafu(display("invalid component IR: {message}"))]
    Invalid { message: String },
    #[snafu(display("component encoding failed: {source}"))]
    Encoding { source: anyhow::Error },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Call {
    pub function: String,
    pub input: String,
    /// An optional exact string check; a mismatch returns a guest error.
    pub expected: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Outcome {
    Return { value: String },
    Error { message: String },
    Trap,
}

/// A narrow executable IR whose interface is described by an ordinary WIT world.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Program {
    pub wit: String,
    pub world: String,
    pub import_module: String,
    pub imports: Vec<String>,
    pub export: String,
    pub calls: Vec<Call>,
    pub outcome: Outcome,
}

#[derive(Clone, Copy)]
struct Text {
    pointer: i32,
    length: i32,
}

struct Strings(Vec<u8>);

impl Strings {
    fn add(&mut self, text: &str) -> Result<Text, Error> {
        let pointer = u32::try_from(self.0.len())
            .ok()
            .and_then(|length| length.checked_add(64))
            .filter(|pointer| *pointer < MAX_PAGES * PAGE)
            .ok_or_else(|| Error::Invalid {
                message: "static strings exceed the 64 MiB prototype memory limit".into(),
            })?;
        let length = u32::try_from(text.len()).map_err(|_| Error::Invalid {
            message: "string exceeds the wasm32 address space".into(),
        })?;
        if pointer
            .checked_add(length)
            .is_none_or(|end| end >= MAX_PAGES * PAGE)
        {
            return Err(Error::Invalid {
                message: "static strings exceed the 64 MiB prototype memory limit".into(),
            });
        }
        self.0.extend_from_slice(text.as_bytes());
        Ok(Text {
            pointer: pointer as i32,
            length: length as i32,
        })
    }
}

fn memory(offset: u64, align: u32) -> MemArg {
    MemArg {
        offset,
        align,
        memory_index: 0,
    }
}

fn result(function: &mut Function, error: bool, text: Text) {
    for (offset, value) in [(0, i32::from(error)), (4, text.pointer), (8, text.length)] {
        function.instruction(&Op::I32Const(RESULT));
        function.instruction(&Op::I32Const(value));
        function.instruction(&Op::I32Store(memory(offset, 2)));
    }
    function.instruction(&Op::I32Const(RESULT));
    function.instruction(&Op::Return);
}

/// Emit a standalone, validated component without invoking a compiler or linker process.
pub fn emit(program: &Program) -> Result<Vec<u8>, Error> {
    let mut strings = Strings(Vec::new());
    let import_count = u32::try_from(program.imports.len()).map_err(|_| Error::Invalid {
        message: "too many imports".into(),
    })?;
    let mut run = Function::new([]);
    for call in &program.calls {
        let index = program
            .imports
            .iter()
            .position(|name| name == &call.function)
            .ok_or_else(|| Error::Invalid {
                message: format!("call names an undeclared import: {}", call.function),
            })? as u32;
        let input = strings.add(&call.input)?;
        run.instruction(&Op::I32Const(input.pointer));
        run.instruction(&Op::I32Const(input.length));
        run.instruction(&Op::I32Const(CALL_RESULT));
        run.instruction(&Op::Call(index));
        // Propagate a host error using its canonical result record.
        run.instruction(&Op::I32Const(CALL_RESULT));
        run.instruction(&Op::I32Load(memory(0, 2)));
        run.instruction(&Op::If(BlockType::Empty));
        run.instruction(&Op::I32Const(CALL_RESULT));
        run.instruction(&Op::Return);
        run.instruction(&Op::End);
        if let Some(expected) = &call.expected {
            let expected_text = strings.add(expected)?;
            let mismatch = strings.add(&format!(
                "import {} returned an unexpected string",
                call.function
            ))?;
            run.instruction(&Op::I32Const(CALL_RESULT));
            run.instruction(&Op::I32Load(memory(4, 2)));
            run.instruction(&Op::I32Const(CALL_RESULT));
            run.instruction(&Op::I32Load(memory(8, 2)));
            run.instruction(&Op::I32Const(expected_text.pointer));
            run.instruction(&Op::I32Const(expected_text.length));
            run.instruction(&Op::Call(import_count + 2));
            run.instruction(&Op::I32Eqz);
            run.instruction(&Op::If(BlockType::Empty));
            result(&mut run, true, mismatch);
            run.instruction(&Op::End);
        }
    }
    match &program.outcome {
        Outcome::Return { value } => result(&mut run, false, strings.add(value)?),
        Outcome::Error { message } => result(&mut run, true, strings.add(message)?),
        Outcome::Trap => {
            run.instruction(&Op::Unreachable);
        }
    }
    run.instruction(&Op::End);

    let heap = u32::try_from(strings.0.len()).unwrap() + 64;
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32; 3], []); // lowered import; indirect result
    types.ty().function([ValType::I32; 2], [ValType::I32]); // lifted export
    types.ty().function([ValType::I32; 4], [ValType::I32]); // realloc / string equality
    module.section(&types);
    let mut imports = ImportSection::new();
    for name in &program.imports {
        imports.import(&program.import_module, name, EntityType::Function(0));
    }
    module.section(&imports);
    let mut functions = FunctionSection::new();
    functions.function(1).function(2).function(2);
    module.section(&functions);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: u64::from(heap.div_ceil(PAGE).max(1)),
        maximum: Some(u64::from(MAX_PAGES)),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);
    let mut globals = GlobalSection::new();
    globals.global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(heap as i32),
    );
    module.section(&globals);
    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export(&program.export, ExportKind::Func, import_count);
    exports.export("cabi_realloc", ExportKind::Func, import_count + 1);
    module.section(&exports);
    let mut code = CodeSection::new();
    code.function(&run)
        .function(&realloc())
        .function(&string_equal());
    module.section(&code);
    let mut data = DataSection::new();
    data.active(0, &ConstExpr::i32_const(64), strings.0);
    module.section(&data);
    let mut core = module.finish();
    let mut resolve = wit_parser::Resolve::default();
    let package = resolve
        .push_str("program.wit", &program.wit)
        .context(EncodingSnafu)?;
    let world = resolve
        .select_world(&[package], Some(&program.world))
        .context(EncodingSnafu)?;
    wit_component::embed_component_metadata(
        &mut core,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
    )
    .context(EncodingSnafu)?;
    wit_component::ComponentEncoder::default()
        .module(&core)
        .context(EncodingSnafu)?
        .validate(true)
        .encode()
        .context(EncodingSnafu)
}

fn string_equal() -> Function {
    let mut f = Function::new([(1, ValType::I32)]);
    f.instruction(&Op::LocalGet(1));
    f.instruction(&Op::LocalGet(3));
    f.instruction(&Op::I32Ne);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::I32Const(0));
    f.instruction(&Op::Return);
    f.instruction(&Op::End);
    f.instruction(&Op::Block(BlockType::Empty));
    f.instruction(&Op::Loop(BlockType::Empty));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::LocalGet(1));
    f.instruction(&Op::I32GeU);
    f.instruction(&Op::BrIf(1));
    f.instruction(&Op::LocalGet(0));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::I32Load8U(memory(0, 0)));
    f.instruction(&Op::LocalGet(2));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::I32Load8U(memory(0, 0)));
    f.instruction(&Op::I32Ne);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::I32Const(0));
    f.instruction(&Op::Return);
    f.instruction(&Op::End);
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::I32Const(1));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::LocalSet(4));
    f.instruction(&Op::Br(0));
    f.instruction(&Op::End);
    f.instruction(&Op::End);
    f.instruction(&Op::I32Const(1));
    f.instruction(&Op::End);
    f
}

// A bounded bump allocator is sufficient for this disposable single-run guest.
// It also preserves data if the canonical ABI requests a resize.
fn realloc() -> Function {
    let mut f = Function::new([(3, ValType::I32)]); // pointer, end, pages
    f.instruction(&Op::LocalGet(3));
    f.instruction(&Op::I32Eqz);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::I32Const(0));
    f.instruction(&Op::Return);
    f.instruction(&Op::End);
    f.instruction(&Op::GlobalGet(0));
    f.instruction(&Op::LocalGet(2));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::I32Const(1));
    f.instruction(&Op::I32Sub);
    f.instruction(&Op::I32Const(0));
    f.instruction(&Op::LocalGet(2));
    f.instruction(&Op::I32Sub);
    f.instruction(&Op::I32And);
    f.instruction(&Op::LocalTee(4));
    f.instruction(&Op::LocalGet(3));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::LocalTee(5));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::I32LtU);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::Unreachable);
    f.instruction(&Op::End);
    f.instruction(&Op::LocalGet(5));
    f.instruction(&Op::I32Const((MAX_PAGES * PAGE) as i32));
    f.instruction(&Op::I32GtU);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::Unreachable);
    f.instruction(&Op::End);
    f.instruction(&Op::LocalGet(5));
    f.instruction(&Op::I32Const((PAGE - 1) as i32));
    f.instruction(&Op::I32Add);
    f.instruction(&Op::I32Const(16));
    f.instruction(&Op::I32ShrU);
    f.instruction(&Op::LocalTee(6));
    f.instruction(&Op::MemorySize(0));
    f.instruction(&Op::I32GtU);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::LocalGet(6));
    f.instruction(&Op::MemorySize(0));
    f.instruction(&Op::I32Sub);
    f.instruction(&Op::MemoryGrow(0));
    f.instruction(&Op::I32Const(-1));
    f.instruction(&Op::I32Eq);
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::Unreachable);
    f.instruction(&Op::End);
    f.instruction(&Op::End);
    f.instruction(&Op::LocalGet(1));
    f.instruction(&Op::If(BlockType::Empty));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::LocalGet(0));
    f.instruction(&Op::LocalGet(1));
    f.instruction(&Op::LocalGet(3));
    f.instruction(&Op::I32LtU);
    f.instruction(&Op::If(BlockType::Result(ValType::I32)));
    f.instruction(&Op::LocalGet(1));
    f.instruction(&Op::Else);
    f.instruction(&Op::LocalGet(3));
    f.instruction(&Op::End);
    f.instruction(&Op::MemoryCopy {
        src_mem: 0,
        dst_mem: 0,
    });
    f.instruction(&Op::End);
    f.instruction(&Op::LocalGet(5));
    f.instruction(&Op::GlobalSet(0));
    f.instruction(&Op::LocalGet(4));
    f.instruction(&Op::End);
    f
}
