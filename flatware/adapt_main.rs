use anyhow::{Context, Result, bail};
use flatware_adapt::{adapt, link_program};
use std::{env, fs, path::Path};

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (module, output) = match args.as_slice() {
        [mode, adapter, control, guest, output] if mode == "--wasi" || mode == "--personality" => {
            let abi = if mode == "--wasi" {
                "wasi_snapshot_preview1"
            } else {
                "wali"
            };
            (
                adapt(
                    abi,
                    &fs::read(adapter)?,
                    &fs::read(control)?,
                    &fs::read(guest)?,
                )?,
                output,
            )
        }
        [mode, libraries, guest, output] if mode == "--link" => {
            let guest = fs::read(guest)?;
            let linked = link_program(&guest, |name| {
                let file = Path::new(libraries).join(name);
                fs::read(&file).with_context(|| format!("reading {}", file.display()))
            })?;
            (linked.unwrap_or(guest), output)
        }
        _ => bail!(
            "flatware-adapt (--wasi | --personality) ADAPTER CONTROL GUEST OUTPUT\nflatware-adapt --link LIBRARIES GUEST OUTPUT"
        ),
    };
    fs::write(output, module)?;
    Ok(())
}
