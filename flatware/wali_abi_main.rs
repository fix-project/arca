use anyhow::{Result, bail};
use std::io::{self, Read};

fn main() -> Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let [adapter, output] = arguments.as_slice() else {
        bail!("usage: wali-abi ADAPTER OUTPUT < syscall_arch.h");
    };
    let mut declarations = String::new();
    io::stdin().read_to_string(&mut declarations)?;
    let stubs = flatware_adapt::abi_stubs(&std::fs::read(adapter)?, &declarations)?;
    std::fs::write(output, stubs.finish())?;
    Ok(())
}
