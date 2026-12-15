use anyhow::{Context, Result, bail};
use wasm_link::merge;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut inputs = Vec::new();
    let mut output = None;
    let mut rename = false;
    let mut reject_resource_imports = false;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "-o" => output = Some(args.next().context("missing output filename")?),
            "--rename-export-conflicts" => rename = true,
            "--no-resource-imports" => reject_resource_imports = true,
            "--all-features" | "--disable-gc" => {}
            _ if argument.starts_with('-') => bail!("unknown option: {argument}"),
            _ => {
                let name = args.next().context("expected INPUT NAME pairs")?;
                inputs.push((
                    name,
                    std::fs::read(&argument).with_context(|| format!("reading {argument}"))?,
                ));
            }
        }
    }
    let output =
        output.context("usage: wasm-merge INPUT NAME ... -o OUTPUT [--rename-export-conflicts]")?;
    let inputs: Vec<_> = inputs
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    std::fs::write(output, merge(&inputs, rename, reject_resource_imports)?)?;
    Ok(())
}
