use anyhow::Result;
use std::{collections::HashSet, convert::Infallible};
use wasm_encoder::{
    CodeSection, ExportSection, FunctionSection, Module,
    reencode::{Error, Reencode},
};
use wasmparser::{
    ElementItems, ElementKind, ExternalKind, Operator, OperatorsReader, Parser, Payload, TableInit,
    TypeRef,
};

fn references(reader: OperatorsReader<'_>, reachable: &mut Vec<u32>) -> Result<()> {
    for operator in reader {
        match operator? {
            Operator::Call { function_index }
            | Operator::ReturnCall { function_index }
            | Operator::RefFunc { function_index } => reachable.push(function_index),
            _ => {}
        }
    }
    Ok(())
}

pub fn functions(wasm: &[u8], private_exports: &HashSet<String>) -> Result<Vec<u8>> {
    let mut imports = 0;
    let mut bodies = Vec::new();
    let mut reachable = Vec::new();
    for section in Parser::new(0).parse_all(wasm) {
        match section? {
            Payload::ImportSection(section) => {
                for import in section.into_imports() {
                    if matches!(import?.ty, TypeRef::Func(_) | TypeRef::FuncExact(_)) {
                        imports += 1;
                    }
                }
            }
            Payload::ExportSection(section) => {
                for export in section {
                    let export = export?;
                    if matches!(export.kind, ExternalKind::Func | ExternalKind::FuncExact)
                        && !private_exports.contains(export.name)
                    {
                        reachable.push(export.index);
                    }
                }
            }
            Payload::StartSection { func, .. } => reachable.push(func),
            Payload::TableSection(section) => {
                for table in section {
                    if let TableInit::Expr(expr) = table?.init {
                        references(expr.get_operators_reader(), &mut reachable)?;
                    }
                }
            }
            Payload::GlobalSection(section) => {
                for global in section {
                    references(global?.init_expr.get_operators_reader(), &mut reachable)?;
                }
            }
            Payload::ElementSection(section) => {
                for element in section {
                    let element = element?;
                    if let ElementKind::Active { offset_expr, .. } = element.kind {
                        references(offset_expr.get_operators_reader(), &mut reachable)?;
                    }
                    match element.items {
                        ElementItems::Functions(functions) => {
                            for function in functions {
                                reachable.push(function?);
                            }
                        }
                        ElementItems::Expressions(_, expressions) => {
                            for expression in expressions {
                                references(expression?.get_operators_reader(), &mut reachable)?;
                            }
                        }
                    }
                }
            }
            Payload::CodeSectionEntry(body) => bodies.push(body),
            _ => {}
        }
    }
    let mut live = vec![false; imports + bodies.len()];
    live[..imports].fill(true);
    while let Some(function) = reachable.pop() {
        let index = function as usize;
        if !std::mem::replace(&mut live[index], true) {
            references(
                bodies[index - imports].get_operators_reader()?,
                &mut reachable,
            )?;
        }
    }
    let mut next = 0;
    let indices: Vec<_> = live
        .into_iter()
        .map(|live| {
            live.then(|| {
                let index = next;
                next += 1;
                index
            })
        })
        .collect();
    let mut output = Module::new();
    Prune { indices, imports }.parse_core_module(&mut output, Parser::new(0), wasm)?;
    Ok(output.finish())
}

struct Prune {
    indices: Vec<Option<u32>>,
    imports: usize,
}

impl Reencode for Prune {
    type Error = Infallible;

    fn function_index(&mut self, index: u32) -> Result<u32, Error<Self::Error>> {
        Ok(self.indices[index as usize].unwrap())
    }

    fn parse_function_section(
        &mut self,
        out: &mut FunctionSection,
        section: wasmparser::FunctionSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        for (index, ty) in section.into_iter().enumerate() {
            if self.indices[self.imports + index].is_some() {
                out.function(ty?);
            }
        }
        Ok(())
    }

    fn parse_code_section(
        &mut self,
        out: &mut CodeSection,
        section: wasmparser::CodeSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        for (index, body) in section.into_iter().enumerate() {
            if self.indices[self.imports + index].is_some() {
                self.parse_function_body(out, body?)?;
            }
        }
        Ok(())
    }

    fn parse_export_section(
        &mut self,
        out: &mut ExportSection,
        section: wasmparser::ExportSectionReader<'_>,
    ) -> Result<(), Error<Self::Error>> {
        for export in section {
            let export = export?;
            if !matches!(export.kind, ExternalKind::Func | ExternalKind::FuncExact)
                || self.indices[export.index as usize].is_some()
            {
                self.parse_export(out, export)?;
            }
        }
        Ok(())
    }
}
