#![no_std]
extern crate alloc;

use alloc::{collections::BTreeMap, format, string::String, vec, vec::Vec};
use fixwasm::{Any, Blob, Error, Handle, Object, Thunk, Tree, Value, tree};

#[global_allocator]
static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

type Expression = Handle<Any>;

/// Wasm bytes per C translation unit when the request names no unit count.
const UNIT_BYTES: u64 = 128 << 10;

fn value(value: impl Value) -> Expression {
    value.erase()
}
fn text(text: &str) -> Expression {
    value(Blob::create(text.as_bytes().to_vec()))
}
fn children(values: Vec<Expression>) -> Expression {
    value(Tree::from_iter(values))
}
fn child(value: Expression, index: usize) -> Result<Expression, Error> {
    Ok(value.get(index))
}
fn strict(thunk: Expression) -> Result<Expression, Error> {
    let thunk: Handle<Thunk> = thunk.try_into()?;
    Ok(value(thunk.strict()))
}
fn shallow(thunk: Expression) -> Result<Expression, Error> {
    let thunk: Handle<Thunk> = thunk.try_into()?;
    Ok(value(thunk.shallow()))
}
fn select(input: Expression, index: u64) -> Expression {
    value(tree![input, index].selection())
}
fn stat(filetype: u8) -> Expression {
    let mode = if filetype == 3 { 0o755u64 } else { 0o644u64 };
    value(tree![
        0u64,
        Blob::create([filetype]),
        1u64,
        0u64,
        0u64,
        0u64,
        0u64,
        mode
    ])
}
fn descriptor(name: &str, filetype: u8, contents: Expression) -> Expression {
    children(vec![text(name), stat(filetype), contents])
}
enum Tool {
    Translate,
    Compile,
    Link,
}

impl Tool {
    fn path(&self) -> &'static str {
        match self {
            Self::Translate => "/toolchain/usr/bin/wasm2c",
            Self::Compile => "/toolchain/usr/bin/clang",
            Self::Link => "/toolchain/usr/bin/ld.lld",
        }
    }
}

enum Tools {
    Standalone {
        wasm2c: Expression,
        clang: Expression,
        linker: Option<Expression>,
        toolchain: Expression,
    },
    Wali {
        launcher: Expression,
        mounts: [Expression; 4],
    },
}

enum Command<'a> {
    Standalone {
        executable: &'a Expression,
        toolchain: &'a Expression,
    },
    Wali {
        launcher: &'a Expression,
        mounts: &'a [Expression; 4],
    },
}

impl Tools {
    fn direct_linker(&self) -> bool {
        !matches!(self, Self::Standalone { linker: None, .. })
    }

    fn command(&self, tool: Tool) -> Command<'_> {
        match self {
            Self::Standalone {
                wasm2c,
                clang,
                linker,
                toolchain,
            } => Command::Standalone {
                executable: match tool {
                    Tool::Translate => wasm2c,
                    Tool::Compile => clang,
                    Tool::Link => linker.as_ref().unwrap_or(clang),
                },
                toolchain,
            },
            Self::Wali { launcher, mounts } => Command::Wali { launcher, mounts },
        }
    }
}

impl Command<'_> {
    fn invoke(
        &self,
        memory: u64,
        mut arguments: Vec<Expression>,
        directory: Expression,
        fallback: Option<u64>,
    ) -> Result<Expression, Error> {
        let stream = |name| value(tree![Blob::create(name), tree![], Blob::create(b"")]);
        let mut filesystem = vec![
            stream(b"stdin" as &[u8]),
            stream(b"stdout"),
            stream(b"stderr"),
        ];
        let mut environment = vec![
            text("TMPDIR=/work"),
            text("LC_ALL=C"),
            text("SOURCE_DATE_EPOCH=0"),
        ];
        let executable = match self {
            Self::Standalone {
                executable,
                toolchain,
            } => {
                filesystem.extend([(*toolchain).clone(), directory]);
                (*executable).clone()
            }
            Self::Wali {
                launcher,
                mounts: [toolchain, bin, lib, tools],
            } => {
                filesystem.extend([
                    toolchain.clone(),
                    directory,
                    bin.clone(),
                    lib.clone(),
                    tools.clone(),
                ]);
                arguments.insert(0, text("wali"));
                environment.push(text("PWD=/work"));
                (*launcher).clone()
            }
        };
        let combination = children(vec![
            value(memory),
            executable,
            children(arguments),
            children(environment),
            children(filesystem),
            value(0u64),
            value(0u64),
        ]);
        command_result(combination, fallback)
    }
}

fn command_result(combination: Expression, fallback: Option<u64>) -> Result<Expression, Error> {
    let application = value(combination.application());
    fixwasm::advise(&application, fixwasm::advice::CANONICALIZE, b"")?;
    let result = shallow(value(application.capture()?))?;
    let filesystem = shallow(select(result.clone(), 0))?;
    let mut fields = vec![
        strict(select(filesystem, 4))?,
        strict(select(result.clone(), 1))?,
        result,
    ];
    if let Some(limit) = fallback {
        fields.push(value(tree![combination.reference(), limit]));
    }
    let step = children(fields);
    fixwasm::advise(&step, fixwasm::advice::CANONICALIZE, b"")?;
    Ok(step)
}
fn work(result: Expression) -> Result<Expression, Error> {
    child(result, 0)
}
fn output(result: Expression, name: &str) -> Result<Expression, Error> {
    let files = child(work(result)?, 2)?;
    for index in 0..usize::try_from(files.len()?)? {
        let file = child(files.clone(), index)?;
        if child(file.clone(), 0)?.equals(&text(name))? {
            return child(file, 2);
        }
    }
    Err(Error::OutOfBounds)
}
fn flags() -> Vec<Expression> {
    [
        Tool::Compile.path(),
        "--target=x86_64-unknown-linux-gnu",
        "-O2",
        "-fno-optimize-sibling-calls",
        "-frounding-math",
        "-ffreestanding",
        "-fno-stack-protector",
        "-nostdlib",
        "-nostdinc",
        "-isystem",
        "/toolchain/usr/lib/clang/23/include",
        "-isystem",
        "/toolchain/usr/include",
        "-mcmodel=small",
        "-fPIC",
        "-fvisibility=hidden",
        "-mno-red-zone",
        "-march=x86-64-v3",
        "-static",
        "-resource-dir=/toolchain/usr/lib/clang/23",
        "-no-canonical-prefixes",
        "-I/toolchain/share/fix",
        "-I/work",
    ]
    .into_iter()
    .map(text)
    .collect()
}

fn cc1_flags() -> Vec<Expression> {
    [
        Tool::Compile.path(),
        "-cc1",
        "-triple",
        "x86_64-unknown-linux-gnu",
        "-O2",
        "-emit-obj",
        "-disable-free",
        "-static-define",
        "-mrelocation-model",
        "pic",
        "-pic-level",
        "2",
        "-mframe-pointer=none",
        "-fno-optimize-sibling-calls",
        "-fmath-errno",
        "-ffp-contract=on",
        "-frounding-math",
        "-mconstructor-aliases",
        "-ffreestanding",
        "-mcmodel=small",
        "-target-cpu",
        "x86-64-v3",
        "-disable-red-zone",
        "-nostdsysteminc",
        "-nobuiltininc",
        "-resource-dir",
        "/toolchain/usr/lib/clang/23",
        "-isystem",
        "/toolchain/usr/lib/clang/23/include",
        "-isystem",
        "/toolchain/usr/include",
        "-fvisibility=hidden",
        "-fgnuc-version=4.2.1",
        "-vectorize-loops",
        "-vectorize-slp",
        "-faddrsig",
        "-I/toolchain/share/fix",
        "-I/work",
    ]
    .into_iter()
    .map(text)
    .collect()
}

fn authenticated(tag: Expression, author: &Expression, claim: &str) -> Result<Expression, Error> {
    assert!(tag.is_tag()? && tag.len()? == 3);
    assert!(child(tag.clone(), 2)?.equals(&text(claim))?);
    assert!(child(tag.clone(), 0)?.equals(author)?);
    child(tag, 1)
}

fn resolve_runnable(elf: Expression, identity: &Expression) -> Result<Expression, Error> {
    let executable = elf.identification().strict().eval()?;
    Ok(value(
        tree![identity.clone(), executable, text("Runnable")].tag()?,
    ))
}

fn seeded_runnable(
    input: &Expression,
    startup: &Expression,
    identity: &Expression,
) -> Result<Option<Expression>, Error> {
    if input.data_type()? != fixwasm::DataType::Blob {
        return Ok(None);
    }
    let reference = match input.value_type()? {
        fixwasm::ValueType::Object => value(input.reference()),
        fixwasm::ValueType::Ref => input.clone(),
        _ => return Ok(None),
    };
    let length = reference.len()?;
    for index in 0..usize::try_from(startup.len()?)? {
        let [_, wasm, elf] = startup.get(index).get_range(0)?;
        if wasm.len()? == length && reference.equals(&wasm)? {
            return resolve_runnable(elf, identity).map(Some);
        }
    }
    Ok(None)
}

fn memory_limit(explicit: u64, bytes: u64, base: u64, factor: u64) -> Result<u64, Error> {
    if explicit != 0 {
        return Ok(explicit);
    }
    bytes
        .checked_mul(factor)
        .and_then(|scaled| scaled.checked_add(base))
        .ok_or(Error::OutOfBounds)
}

fn clang_compile_memory(explicit: u64, bytes: u64) -> Result<u64, Error> {
    let smaller = bytes.min(16 << 20);
    memory_limit(explicit, bytes - smaller, (768 << 20) + 64 * smaller, 128)
}

fn clang_initial_memory(bytes: u64, header_bytes: u64) -> Result<u64, Error> {
    let base = memory_limit(0, header_bytes, 112 << 20, 16)?;
    memory_limit(0, bytes, base, 28)?
        .checked_next_multiple_of(64 << 20)
        .ok_or(Error::OutOfBounds)
}

fn retry_command(result: &Expression, status: &Expression) -> Result<Option<Expression>, Error> {
    if result.len()? != 4 || status.data_type()? != fixwasm::DataType::Blob || status.len()? != 8 {
        return Ok(None);
    }
    let original = child(result.clone(), 2)?;
    if original.data_type()? != fixwasm::DataType::Tree || original.len()? != 2 {
        return Ok(None);
    }
    let [combination, fallback] = child(result.clone(), 3)?.get_range(0)?;
    let [marker, combination] = tree![
        strict(select(original, 0))?,
        combination.identification().strict()
    ]
    .eval()?
    .get_range(0)?;
    if !marker.equals(&text("Fix.memory"))? || !status.equals(&combination.get(0))? {
        return Ok(None);
    }
    let mut fields = vec![fallback];
    for index in 1..usize::try_from(combination.len()?)? {
        fields.push(combination.get(index));
    }
    command_result(children(fields), None).map(Some)
}

#[fixwasm::apply]
fn apply(combination: &Handle<Object<Tree>>) -> Result<Expression, Error> {
    fixwasm::advise(combination, fixwasm::advice::CANONICALIZE, b"")?;
    fixwasm::advise(combination, fixwasm::advice::TITLE, b"compile Wasm")?;
    let mut input = combination.get(2);
    if input.value_type()? == fixwasm::ValueType::Ref && input.is_tag()? {
        input = input.identification().strict().eval()?;
    }
    if input.is_tag()? && input.len()? == 3 && input.get(2).equals(&text("Error"))? {
        return Ok(value(input));
    }
    let closure = value(combination.get(1));
    let identity =
        value(Handle::<Object<Any>>::try_from(child(child(closure.clone(), 1)?, 1)?)?.reference());
    let resources = authenticated(child(closure.clone(), 2)?, &identity, "Bootstrap")?;
    let tools = match resources.len()? {
        2 => {
            let [launcher, ordinary] = resources.get_range(0)?;
            let [mounts, startup] = ordinary.get_range(0)?;
            if combination.len()? == 3
                && let Some(runnable) = seeded_runnable(&input, &startup, &identity)?
            {
                return Ok(runnable);
            }
            let launcher = value(tree![identity.clone(), launcher, text("Runnable")].tag()?);
            Tools::Wali {
                launcher: value(tree![0u64, launcher, closure.clone()]),
                mounts: mounts.get_range(0)?,
            }
        }
        count @ (3 | 4) => Tools::Standalone {
            wasm2c: resources.get(0),
            clang: resources.get(1),
            toolchain: resources.get(2),
            linker: (count == 4).then(|| resources.get(3)),
        },
        _ => return Err(Error::WrongType),
    };
    let input = if input.value_type()? == fixwasm::ValueType::Ref
        && input.data_type()? == fixwasm::DataType::Blob
    {
        input.identification().strict().eval()?
    } else {
        input
    };
    let (wasm, partitions, phase, results, wasm2c_memory, clang_memory) = if input.value_type()?
        == fixwasm::ValueType::Object
        && input.data_type()? == fixwasm::DataType::Blob
    {
        let mut next = 3;
        let bytes = input.len()?;
        let startup_units = bytes.div_ceil(16 << 10).clamp(1, 8);
        let mut partitions = bytes.div_ceil(UNIT_BYTES).max(startup_units);
        if next < combination.len()? as usize
            && combination.get(next).data_type()? == fixwasm::DataType::Blob
        {
            partitions = combination.get(next).read_u64()?;
            next += 1;
        }
        let (wasm2c_memory, clang_memory) = if next < combination.len()? as usize {
            let budgets = combination.get(next);
            assert_eq!(budgets.len()?, 2);
            next += 1;
            (budgets.get(0).read_u64()?, budgets.get(1).read_u64()?)
        } else {
            (0, 0)
        };
        assert_eq!(combination.len()?, next as u64);
        (
            value(input),
            partitions,
            0,
            children(vec![]),
            wasm2c_memory,
            clang_memory,
        )
    } else {
        assert_eq!(combination.len()?, 3);
        let state = authenticated(value(input), &identity, "Compilation")?;
        assert_eq!(state.len()?, 7);
        assert!(child(state.clone(), 0)?.equals(&closure)?);
        let phase = child(state.clone(), 3)?.read_u64()?;
        assert!((1..=3).contains(&phase));
        (
            child(state.clone(), 1)?,
            child(state.clone(), 2)?.read_u64()?,
            phase,
            child(state.clone(), 4)?,
            child(state.clone(), 5)?.read_u64()?,
            child(state, 6)?.read_u64()?,
        )
    };
    fixwasm::advise(
        combination,
        fixwasm::advice::TITLE,
        match phase {
            0 => b"compile Wasm: translating Wasm" as &[u8],
            1 => b"compile Wasm: compiling C",
            2 => b"compile Wasm: linking",
            3 => b"compile Wasm: issuing Runnable",
            _ => unreachable!(),
        },
    )?;
    let partitions = usize::try_from(partitions).map_err(|_| Error::OutOfBounds)?;
    assert!(partitions > 0 && partitions < u32::MAX as usize);
    let object_count = partitions.checked_add(1).ok_or(Error::OutOfBounds)?;
    let mut retries = BTreeMap::new();
    if phase > 0 {
        assert_eq!(
            results.len()?,
            if phase == 2 { object_count as u64 } else { 1 }
        );
        for index in 0..usize::try_from(results.len()?)? {
            let result = child(results.clone(), index)?;
            let status = child(result.clone(), 1)?;
            let mut bytes = [0; 4];
            let exit_status =
                if status.data_type()? == fixwasm::DataType::Blob && status.len()? == 4 {
                    status.read_into(0, &mut bytes)?;
                    Some(u32::from_le_bytes(bytes))
                } else {
                    None
                };
            if child(result.clone(), 0)?.data_type()? != fixwasm::DataType::Tree
                || exit_status != Some(0)
            {
                if phase == 2
                    && let Some(retry) = retry_command(&result, &status)?
                {
                    retries.insert(index, retry);
                    continue;
                }
                let original = strict(value(child(result, 2)?.identification()))?;
                return Ok(value(
                    tree![identity.clone(), original, Blob::create(b"Error")].tag()?,
                ));
            }
        }
    }
    let next_phase = if retries.is_empty() { phase + 1 } else { phase };
    let jobs = match phase {
        0 => {
            let directory = descriptor(
                "/work",
                3,
                children(vec![descriptor("module.wasm", 4, wasm.clone())]),
            );
            let arguments = [
                Tool::Translate.path(),
                "--enable-threads",
                "--enable-custom-page-sizes",
                "--enable-compact-imports",
                "-n",
                "module",
            ]
            .into_iter()
            .map(text)
            .chain([
                text(&format!("--num-outputs={partitions}")),
                text("/work/module.wasm"),
                text("-o"),
                text("/work/module.c"),
            ])
            .collect();
            let memory = if wasm2c_memory == 0 {
                memory_limit(0, wasm.len()?, 4 << 30, 45)?
                    .checked_next_multiple_of(256 << 20)
                    .ok_or(Error::OutOfBounds)?
            } else {
                wasm2c_memory
            };
            let command = tools.command(Tool::Translate);
            vec![command.invoke(memory, arguments, directory, None)?]
        }
        1 => {
            let command = tools.command(Tool::Compile);
            let directory = work(child(results, 0)?)?;
            let files = child(directory.clone(), 2)?;
            let mut by_name = BTreeMap::new();
            for index in 0..usize::try_from(files.len()?)? {
                let file = child(files.clone(), index)?;
                let name = child(file.clone(), 0)?.read()?;
                by_name.entry(name).or_insert(file);
            }
            let headers: Vec<_> = [b"module.h".as_slice(), b"module-impl.h".as_slice()]
                .into_iter()
                .filter_map(|name| by_name.remove(name))
                .collect();
            let header_bytes = headers.iter().try_fold(0u64, |bytes, header| {
                bytes
                    .checked_add(child(header.clone(), 2)?.len()?)
                    .ok_or(Error::OutOfBounds)
            })?;
            let mut jobs = Vec::new();
            for index in 0..object_count {
                let (source, bytes, files) = if index == partitions {
                    (text("/toolchain/share/fix/wasm-rt.c"), 0, headers.clone())
                } else {
                    let name = if partitions == 1 {
                        String::from("module.c")
                    } else {
                        format!("module_{index}.c")
                    };
                    let file = by_name.remove(name.as_bytes()).ok_or(Error::OutOfBounds)?;
                    let bytes = child(file.clone(), 2)?.len()?;
                    let mut files = headers.clone();
                    files.push(file);
                    (text(&format!("/work/{name}")), bytes, files)
                };
                let mut arguments = if tools.direct_linker() {
                    cc1_flags()
                } else {
                    flags()
                };
                if index == partitions {
                    arguments.push(text("-O3"));
                }
                if !tools.direct_linker() {
                    arguments.push(text("-c"));
                }
                arguments.extend([source, text("-o"), text("/work/object.o")]);
                let limit = clang_compile_memory(clang_memory, bytes)?;
                let initial = if clang_memory == 0 && tools.direct_linker() && index < partitions {
                    clang_initial_memory(bytes, header_bytes)?.min(limit)
                } else {
                    limit
                };
                jobs.push(command.invoke(
                    initial,
                    arguments,
                    descriptor("/work", 3, children(files)),
                    (initial < limit).then_some(limit),
                )?);
            }
            jobs
        }
        2 if !retries.is_empty() => {
            let mut jobs = Vec::with_capacity(object_count);
            for index in 0..object_count {
                jobs.push(match retries.remove(&index) {
                    Some(retry) => retry,
                    None => child(results.clone(), index)?,
                });
            }
            jobs
        }
        2 => {
            let mut files = Vec::new();
            let mut bytes = 0u64;
            let mut arguments: Vec<Expression> = if tools.direct_linker() {
                [
                    Tool::Link.path(),
                    "-m",
                    "elf_x86_64",
                    "-static",
                    "--build-id=none",
                    "--no-relax",
                    "--threads=1",
                    "-T",
                    "/toolchain/share/fix/memmap.ld",
                    "-o",
                    "/work/program.elf",
                ]
                .into_iter()
                .map(text)
                .collect()
            } else {
                let mut arguments = flags();
                arguments.extend(
                    [
                        "-fuse-ld=/toolchain/usr/bin/ld.lld",
                        "-Wl,--build-id=none",
                        "-Wl,--no-relax",
                        "-Wl,--threads=1",
                        "-Wl,-T,/toolchain/share/fix/memmap.ld",
                        "-o",
                        "/work/program.elf",
                    ]
                    .into_iter()
                    .map(text),
                );
                arguments
            };
            for index in 0..object_count {
                let object = output(child(results.clone(), index)?, "object.o")?;
                bytes = bytes.checked_add(object.len()?).ok_or(Error::OutOfBounds)?;
                files.push(descriptor(&format!("object_{index}.o"), 4, object));
                arguments.push(text(&format!("/work/object_{index}.o")));
            }
            arguments.extend(["/toolchain/share/fix/libfixshell.a"].into_iter().map(text));
            let command = tools.command(Tool::Link);
            vec![command.invoke(
                memory_limit(clang_memory, bytes, 1 << 30, 12)?,
                arguments,
                descriptor("/work", 3, children(files)),
                None,
            )?]
        }
        3 => {
            return Ok(value(
                tree![
                    identity,
                    output(child(results, 0)?, "program.elf")?,
                    Blob::create(b"Runnable")
                ]
                .tag()?,
            ));
        }
        _ => unreachable!(),
    };
    let output_bytes = wasm.len()?;
    let parallel = if phase == 0 {
        object_count as u64
    } else {
        1u64
    };
    let state = children(vec![
        closure.clone(),
        wasm,
        value(partitions as u64),
        value(next_phase),
        children(jobs),
        value(wasm2c_memory),
        value(clang_memory),
    ]);
    let state = value(tree![identity, state, Blob::create(b"Compilation")].tag()?);
    let next = Tree::from_iter([value(combination.get(0)), closure, state]);
    fixwasm::advise(&next, "fix::output-size", &output_bytes.to_le_bytes())?;
    fixwasm::advise(&next, "fix::parallel", &parallel.to_le_bytes())?;
    Ok(value(next.application()))
}
