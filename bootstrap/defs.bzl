"""The Linux-issued seed repository."""

load(":configuration.bzl", "ALLOW_TRANSITION", "mode")
load("//build:fix.bzl", "FixRunInfo", "fix_action")

SeedInfo = provider(fields = ["archive", "startup_requests"])

def _seed_impl(ctx):
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    startup_requests = ctx.actions.declare_file(ctx.label.name + ".requests")
    programs = {name: target.files.to_list()[0] for target, name in ctx.attr.programs.items()}
    blobs = {name: target.files.to_list()[0] for target, name in ctx.attr.blobs.items()}
    directories = {name: target.files.to_list()[0] for target, name in ctx.attr.directories.items()}
    tool = ctx.attr._tool[DefaultInfo].files_to_run
    inputs = [ctx.file.compiler, ctx.file.launcher, ctx.file.toolchain, ctx.file.bin, ctx.file.libraries, ctx.file.tools]
    arguments = ["create-wali", "$work"] + [file.path for file in inputs]
    if any([len(files) != len(ctx.attr.startup_names) for files in [ctx.files.startup_sources, ctx.files.startup_wasm, ctx.files.startup_elf]]):
        fail("each startup tool must have a name, original and linked Wasm, and native executable")
    for name, source, wasm, elf in zip(ctx.attr.startup_names, ctx.files.startup_sources, ctx.files.startup_wasm, ctx.files.startup_elf):
        arguments.extend(["--startup", name, source.path, wasm.path, elf.path])
    inputs += ctx.files.startup_sources + ctx.files.startup_wasm + ctx.files.startup_elf
    arguments += [name + "=" + file.path for name, file in programs.items()]
    for name, file in blobs.items():
        arguments.extend(["--blob", name + "=" + file.path])
    for name, file in directories.items():
        arguments.extend(["--directory", name + "=" + file.path])
    ctx.actions.run_shell(
        command = 'set -euo pipefail\nwork=$(mktemp -d "${2%%/*}/.seed.XXXXXX")\ntrap \'rm -rf "$work"\' EXIT\n"$1" %s\ncp "$work/startup-requests" "$3"\ntar --create --file "$2" --mtime=@0 --owner=0 --group=0 --numeric-owner --sort=name --directory "$work" .fix\n' % " ".join(['"%s"' % argument for argument in arguments]),
        arguments = [tool.executable.path, archive.path, startup_requests.path],
        inputs = inputs + programs.values() + blobs.values() + directories.values(),
        tools = [tool],
        outputs = [archive, startup_requests],
        mnemonic = "BootstrapSeed",
    )
    return [DefaultInfo(files = depset([archive])), SeedInfo(archive = archive, startup_requests = startup_requests)]

seed_repository = rule(
    implementation = _seed_impl,
    cfg = mode,
    attrs = dict(ALLOW_TRANSITION, **{
        "compiler": attr.label(mandatory = True, allow_single_file = True),
        "launcher": attr.label(mandatory = True, allow_single_file = True),
        "toolchain": attr.label(mandatory = True, allow_single_file = True),
        "bin": attr.label(mandatory = True, allow_single_file = True),
        "libraries": attr.label(mandatory = True, allow_single_file = True),
        "tools": attr.label(mandatory = True, allow_single_file = True),
        "startup_names": attr.string_list(mandatory = True),
        "startup_sources": attr.label_list(allow_files = [".wasm"], mandatory = True),
        "startup_wasm": attr.label_list(allow_files = [".wasm"], mandatory = True),
        "startup_elf": attr.label_list(allow_files = [".elf"], mandatory = True),
        "programs": attr.label_keyed_string_dict(allow_files = True),
        "blobs": attr.label_keyed_string_dict(allow_files = True),
        "directories": attr.label_keyed_string_dict(allow_files = True),
        "_tool": attr.label(default = "//bootstrap:seed_tool", executable = True, cfg = "exec"),
    }),
)

def _seed_coupons_impl(ctx):
    seed = ctx.attr.seed[SeedInfo]
    fix = ctx.file.fix
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    commands = [
        '"$fix" init',
        '"$fix" import "$execroot/%s"' % seed.archive.path,
        '''while read -r request expected; do
    value=$("$fix" --config jobs=8 --config memory=16384 eval "@handle(\\\"$request\\\")")
    if [[ "$value" != "$expected" ]]; then
        printf 'Bootstrap request %%s returned %%s, expected %%s\\n' "$request" "$value" "$expected" >&2
        exit 1
    fi
done < "$execroot/%s"''' % seed.startup_requests.path,
        'tar --create --file "$execroot/%s" --mtime=@0 --owner=0 --group=0 --numeric-owner --sort=name .fix' % archive.path,
    ]
    fix_action(ctx, fix, commands, [seed.archive, seed.startup_requests], [archive], "BootstrapCoupons", 8, 16384)
    return [DefaultInfo(files = depset([archive]))]

seed_coupons = rule(
    implementation = _seed_coupons_impl,
    attrs = {
        "seed": attr.label(mandatory = True, providers = [SeedInfo]),
        "fix": attr.label(default = "//fix/cli:fix", allow_single_file = True),
    },
)

def _promote_seed_impl(ctx):
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    compilation = ctx.attr.compilation[FixRunInfo]
    ctx.actions.run_shell(
        command = """set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
execroot=$PWD
cd "$work"
export FIX_UNSIGNED=true
export FIX_CONFIG_DIR="$work/config"
export XDG_DATA_HOME="$work/data"
"$execroot/$1" init
"$execroot/$1" import "$execroot/$2"
"$execroot/$1" import "$execroot/$3"
"$execroot/$4" promote "$work" "$execroot/$5"
tar --create --file "$execroot/$6" --mtime=@0 --owner=0 --group=0 --numeric-owner --sort=name .fix
""",
        arguments = [
            ctx.file.fix.path,
            ctx.file.seed.path,
            compilation.archive.path,
            ctx.executable._tool.path,
            compilation.handle.path,
            archive.path,
        ],
        inputs = [ctx.file.seed, compilation.archive, compilation.handle],
        tools = [ctx.file.fix, ctx.executable._tool],
        outputs = [archive],
        mnemonic = "PromoteBootstrap",
    )
    return [DefaultInfo(files = depset([archive]))]

promote_seed = rule(
    implementation = _promote_seed_impl,
    attrs = {
        "seed": attr.label(mandatory = True, allow_single_file = [".tar"]),
        "compilation": attr.label(mandatory = True, providers = [FixRunInfo]),
        "fix": attr.label(default = "//fix/cli:fix", allow_single_file = True),
        "_tool": attr.label(default = "//bootstrap:seed_tool", executable = True, cfg = "exec"),
    },
)
