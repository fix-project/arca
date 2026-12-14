use anyhow::{Context, Result, ensure};
use wasmparser::{ExternalKind, FunctionBody, Operator, Parser, Payload, TypeRef};

fn memory_index(
    body: &FunctionBody<'_>,
    functions: &[FunctionBody<'_>],
    imported_functions: u32,
) -> Result<u32> {
    let mut result = None;
    for operator in body.get_operators_reader()? {
        let index = match operator? {
            Operator::MemorySize { mem } => Some(mem),
            Operator::Call { function_index } => {
                let body = functions
                    .get(
                        function_index
                            .checked_sub(imported_functions)
                            .context("imported resource operation")?
                            as usize,
                    )
                    .context("missing resource operation")?;
                Some(memory_index(body, functions, imported_functions)?)
            }
            _ => None,
        };
        if let Some(index) = index {
            ensure!(result.replace(index).is_none(), "ambiguous resource marker");
        }
    }
    result.context("missing resource marker instruction")
}

pub fn validate(wasm: &[u8]) -> Result<()> {
    let mut main_memory_marker = None;
    let mut functions = Vec::new();
    let mut imported_functions = 0;
    let mut memories = 0;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::ImportSection(section) => {
                for import in section.into_imports() {
                    let import = import?;
                    ensure!(
                        !matches!(
                            import.module,
                            "wali"
                                | "wasi_snapshot_preview1"
                                | "flatware_vfork"
                                | "flatware_control"
                                | "flatware_guest"
                        ),
                        "unresolved Flatware import {}.{}",
                        import.module,
                        import.name,
                    );
                    match import.ty {
                        TypeRef::Func(_) => imported_functions += 1,
                        TypeRef::Table(_) => {
                            anyhow::bail!("unresolved imported Tables are unsupported")
                        }
                        TypeRef::Memory(_) => {
                            anyhow::bail!("unresolved imported Memories are unsupported")
                        }
                        _ => {}
                    }
                }
            }
            Payload::MemorySection(section) => memories += section.count(),
            Payload::ExportSection(section) => {
                for export in section {
                    let export = export?;
                    if export.kind == ExternalKind::Func
                        && export.name == "flatware_main_memory_size"
                    {
                        main_memory_marker = Some(export.index);
                    }
                }
            }
            Payload::CodeSectionEntry(body) => functions.push(body),
            _ => {}
        }
    }
    let index = main_memory_marker.context("missing Flatware main Memory marker")?;
    let body = functions
        .get(
            index
                .checked_sub(imported_functions)
                .context("imported resource marker")? as usize,
        )
        .context("missing resource marker body")?;
    ensure!(
        memories > 0 && memory_index(body, &functions, imported_functions)? == 0,
        "invalid Flatware main Memory"
    );
    Ok(())
}
