pub mod resources;
mod wali_stubs;
pub use wali_stubs::abi_stubs;

use anyhow::{Result, ensure};
use std::borrow::Cow;
use std::collections::HashSet;
use wasm_encoder::{
    CodeSection, ExportKind, ExportSection, Function, FunctionSection, ImportSection, Instruction,
    Module, RefType, TableType, TypeSection, ValType,
};
use wasm_link::{merge, merge_executable};
use wasmparser::{ExternalKind, Parser, Payload};

pub fn signal_bridge(guest: &[u8]) -> Result<Vec<u8>> {
    let mut has_table = false;
    for payload in Parser::new(0).parse_all(guest) {
        match payload? {
            Payload::ExportSection(exports) => {
                for export in exports {
                    let export = export?;
                    has_table |= export.name == "__indirect_function_table"
                        && export.kind == ExternalKind::Table;
                }
                break;
            }
            Payload::CodeSectionStart { .. } => break,
            _ => {}
        }
    }
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32], []);
    types.ty().function([], [ValType::I32]);
    types.ty().function([ValType::I32, ValType::I32], []);
    let mut imports = ImportSection::new();
    if has_table {
        imports.import(
            "flatware_guest",
            "__indirect_function_table",
            TableType {
                minimum: 0,
                maximum: None,
                element_type: RefType::FUNCREF,
                table64: false,
                shared: false,
            },
        );
    }
    let mut functions = FunctionSection::new();
    functions.function(1);
    functions.function(2);
    let mut exports = ExportSection::new();
    exports.export("available", ExportKind::Func, 0);
    exports.export("deliver", ExportKind::Func, 1);
    let mut code = CodeSection::new();
    let mut available = Function::new([]);
    available.instruction(&Instruction::I32Const(i32::from(has_table)));
    available.instruction(&Instruction::End);
    code.function(&available);
    let mut deliver = Function::new([]);
    if has_table {
        deliver.instruction(&Instruction::LocalGet(1));
        deliver.instruction(&Instruction::LocalGet(0));
        deliver.instruction(&Instruction::CallIndirect {
            type_index: 0,
            table_index: 0,
        });
    } else {
        deliver.instruction(&Instruction::Unreachable);
    }
    deliver.instruction(&Instruction::End);
    code.function(&deliver);
    let mut module = Module::new();
    module
        .section(&types)
        .section(&imports)
        .section(&functions)
        .section(&exports)
        .section(&code);
    Ok(module.finish())
}

pub fn link_executable(inputs: &[(&str, &[u8])], reject_resource_imports: bool) -> Result<Vec<u8>> {
    merge_executable(
        inputs,
        "flatware_guest",
        &["_fix_apply", "flatware_main_memory_size"],
        reject_resource_imports,
    )
}

fn dependencies(module: &[u8]) -> Result<Vec<String>> {
    for payload in Parser::new(0).parse_all(module) {
        match payload? {
            Payload::ImportSection(section) => {
                return section
                    .into_imports()
                    .map(|import| Ok(import?.module.to_owned()))
                    .collect();
            }
            Payload::FunctionSection(_) | Payload::CodeSectionStart { .. } => break,
            _ => {}
        }
    }
    Ok(Vec::new())
}

enum LinkWork {
    Load(String),
    Link(String, Vec<u8>),
}

pub fn link_program(
    guest: &[u8],
    mut library: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    let imports = dependencies(guest)?;
    if imports.iter().all(|name| name == "fix") {
        return Ok(None);
    }

    let guest_name = "flatware_guest";
    let mut loaded = HashSet::from([guest_name.to_owned(), "fix".to_owned()]);
    let mut pending: Vec<_> = imports.into_iter().rev().map(LinkWork::Load).collect();
    let mut modules = Vec::new();
    while let Some(work) = pending.pop() {
        match work {
            LinkWork::Load(name) if loaded.insert(name.clone()) => {
                let bytes = if name == "flatware_signals" {
                    signal_bridge(guest)?
                } else {
                    ensure!(
                        !name.is_empty() && name != "." && name != ".." && !name.contains('/'),
                        "invalid library name {name:?}"
                    );
                    library(&name)?
                };
                let imports = dependencies(&bytes)?;
                pending.push(LinkWork::Link(name, bytes));
                pending.extend(imports.into_iter().rev().map(LinkWork::Load));
            }
            LinkWork::Load(_) => {}
            LinkWork::Link(name, bytes) => modules.push((name, bytes)),
        }
    }

    if let Some(index) = modules.iter().position(|(name, _)| name == "wali")
        && let Cow::Owned(wali) = bind_wali_syscalls(&modules[index].1, guest)?.0
    {
        modules[index].1 = wali;
    }
    let mut inputs: Vec<_> = modules
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    inputs.push((guest_name, guest));
    Ok(Some(link_executable(&inputs, false)?))
}

pub fn adapt(abi: &str, adapter: &[u8], control: &[u8], guest: &[u8]) -> Result<Vec<u8>> {
    let inputs = [
        (abi, adapter),
        ("flatware_guest", guest),
        ("flatware_control", control),
    ];
    finish(&inputs)
}

fn finish(inputs: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let result = link_executable(inputs, true)?;
    resources::validate(&result)?;
    Ok(result)
}

pub fn bind_wali_syscalls<'a>(adapter: &'a [u8], guest: &[u8]) -> Result<(Cow<'a, [u8]>, bool)> {
    let (stubs, uses_vfork) = wali_stubs::missing_syscalls(adapter, guest)?;
    let adapter = if let Some(stubs) = stubs {
        Cow::Owned(merge(
            &[("adapter", adapter), ("syscall_stubs", &stubs.finish())],
            false,
            false,
        )?)
    } else {
        Cow::Borrowed(adapter)
    };
    Ok((adapter, uses_vfork))
}
