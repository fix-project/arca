use anyhow::{Result, ensure};
use flatware_adapt::resources::validate;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    ensure!(
        args.len() == 3,
        "check_resources <input.wasm> <output.wasm>"
    );
    let wasm = std::fs::read(&args[1])?;
    validate(&wasm)?;
    std::fs::write(&args[2], wasm)?;
    Ok(())
}
