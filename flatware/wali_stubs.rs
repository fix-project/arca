use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use wasm_encoder::{
    CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction, Module,
    TypeSection, ValType,
};
use wasmparser::{ExternalKind, FuncType, Parser, Payload, TypeRef};

pub fn missing_syscalls(adapter: &[u8], guest: &[u8]) -> Result<(Option<Module>, bool)> {
    let implemented = implemented_syscalls(adapter)?;
    let mut signatures = Vec::new();
    let mut missing = BTreeMap::new();
    let mut vfork = false;
    for payload in Parser::new(0).parse_all(guest) {
        match payload? {
            Payload::TypeSection(types) => {
                for ty in types.into_iter_err_on_gc_types() {
                    signatures.push(ty?);
                }
            }
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    vfork |= import.module == "flatware_vfork" && import.name == "run";
                    if import.module != "wali" || !import.name.starts_with("SYS_") {
                        continue;
                    }
                    let TypeRef::Func(index) = import.ty else {
                        anyhow::bail!("WALI system call {} must be a function", import.name);
                    };
                    let ty = signatures
                        .get(index as usize)
                        .context("missing syscall type")?;
                    if let Some(signature) = implemented.get(import.name) {
                        ensure!(signature == ty, "signature mismatch for {}", import.name);
                        continue;
                    }
                    ensure!(
                        ty.results() == [wasmparser::ValType::I64],
                        "invalid result type for {}",
                        import.name
                    );
                    let params = ty
                        .params()
                        .iter()
                        .map(|param| match param {
                            wasmparser::ValType::I32 => Ok(ValType::I32),
                            wasmparser::ValType::I64 => Ok(ValType::I64),
                            _ => anyhow::bail!("invalid parameter type for {}", import.name),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    if let Some(previous) = missing.insert(import.name, params.clone()) {
                        ensure!(previous == params, "conflicting types for {}", import.name);
                    }
                }
            }
            Payload::FunctionSection(_) | Payload::CodeSectionStart { .. } => break,
            _ => {}
        }
    }

    let stubs = (!missing.is_empty())
        .then(|| encode_stubs(missing))
        .transpose()?;
    Ok((stubs, vfork))
}

fn implemented_syscalls(adapter: &[u8]) -> Result<BTreeMap<&str, FuncType>> {
    let mut types = Vec::new();
    let mut functions = Vec::new();
    let mut implemented = BTreeMap::new();
    for payload in Parser::new(0).parse_all(adapter) {
        match payload? {
            Payload::TypeSection(section) => {
                for ty in section.into_iter_err_on_gc_types() {
                    types.push(ty?);
                }
            }
            Payload::ImportSection(section) => {
                for import in section.into_imports() {
                    if let TypeRef::Func(ty) | TypeRef::FuncExact(ty) = import?.ty {
                        functions.push(ty);
                    }
                }
            }
            Payload::FunctionSection(section) => {
                for function in section {
                    functions.push(function?);
                }
            }
            Payload::ExportSection(exports) => {
                for export in exports {
                    let export = export?;
                    if export.kind == ExternalKind::Func && export.name.starts_with("SYS_") {
                        let ty = *functions
                            .get(export.index as usize)
                            .context("missing function")?;
                        implemented.insert(
                            export.name,
                            types
                                .get(ty as usize)
                                .context("missing function type")?
                                .clone(),
                        );
                    }
                }
                break;
            }
            _ => {}
        }
    }
    Ok(implemented)
}

pub fn abi_stubs(adapter: &[u8], header: &str) -> Result<Module> {
    let implemented = implemented_syscalls(adapter)?;
    let mut missing = BTreeMap::new();
    let mut declarations = BTreeSet::new();
    for line in header.lines().map(str::trim) {
        let Some(declaration) = line.strip_prefix("WALI_SYSCALL_DEF") else {
            continue;
        };
        let (name, parameters) = declaration
            .trim_start()
            .strip_prefix('(')
            .and_then(|value| value.strip_suffix(");"))
            .and_then(|value| value.split_once(','))
            .with_context(|| format!("invalid WALI declaration: {line}"))?;
        let name = format!("SYS_{}", name.trim());
        ensure!(
            declarations.insert(name.clone()),
            "duplicate declaration: {name}"
        );
        let parameters = parameters.trim();
        if parameters.is_empty() {
            continue;
        }
        let parameters = match parameters {
            "" | "void" => Vec::new(),
            parameters => parameters
                .split(',')
                .map(|parameter| match parameter.trim() {
                    "int" | "unsigned int" | "char*" | "int*" | "void*" => Ok(ValType::I32),
                    "long" | "unsigned long" | "long long" | "unsigned long long" => {
                        Ok(ValType::I64)
                    }
                    other => anyhow::bail!("unknown WALI parameter type {other} in {name}"),
                })
                .collect::<Result<Vec<_>>>()?,
        };
        if let Some(signature) = implemented.get(name.as_str()) {
            let expected = parameters.iter().map(|ty| match ty {
                ValType::I32 => wasmparser::ValType::I32,
                ValType::I64 => wasmparser::ValType::I64,
                _ => unreachable!(),
            });
            ensure!(
                signature.params().iter().copied().eq(expected)
                    && signature.results() == [wasmparser::ValType::I64],
                "signature mismatch for {name}"
            );
        } else {
            missing.insert(name, parameters);
        }
    }
    ensure!(!declarations.is_empty(), "no WALI declarations");
    encode_stubs(missing)
}

fn encode_stubs(
    names: impl IntoIterator<Item = (impl AsRef<str>, Vec<ValType>)>,
) -> Result<Module> {
    let mut types = TypeSection::new();
    let mut functions = FunctionSection::new();
    let mut exports = ExportSection::new();
    let mut code = CodeSection::new();
    let mut signatures = BTreeMap::new();
    for (index, (name, params)) in names.into_iter().enumerate() {
        let index = u32::try_from(index)?;
        let signature = *signatures.entry(params.clone()).or_insert_with(|| {
            let index = types.len();
            types.ty().function(params, [ValType::I64]);
            index
        });
        functions.function(signature);
        exports.export(name.as_ref(), ExportKind::Func, index);
        let mut body = Function::new([]);
        body.instruction(&Instruction::I64Const(-38));
        body.instruction(&Instruction::End);
        code.function(&body);
    }
    let mut module = Module::new();
    module
        .section(&types)
        .section(&functions)
        .section(&exports)
        .section(&code);
    Ok(module)
}
