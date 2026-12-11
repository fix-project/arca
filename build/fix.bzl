"""Build Fix repositories and evaluate Fix expressions against them."""

load("@bazel_skylib//lib:shell.bzl", "shell")
load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")

FixRunInfo = provider(fields = ["archive", "handle"])

def _fix_cli_launcher(ctx, fix, arguments, files, installers = []):
    launcher = ctx.actions.declare_file(ctx.label.name)
    commands = [
        "#!/bin/sh",
        "set -eu",
        'RUNFILES_DIR=$(realpath "${RUNFILES_DIR:-$0.runfiles}")',
        'export RUNFILES_DIR',
        'root="$RUNFILES_DIR"/' + shell.quote(ctx.workspace_name),
    ]
    runfiles = [ctx.runfiles(files = [fix] + files), ctx.attr._fix[DefaultInfo].default_runfiles]
    for target in installers:
        info = target[DefaultInfo]
        executable = info.files_to_run.executable
        if executable == None:
            fail("%s must be an executable installer" % target.label)
        commands.append('"$root"/' + shell.quote(executable.short_path))
        runfiles.extend([ctx.runfiles(files = [executable]), info.default_runfiles])
    commands.append('exec "$root"/%s %s "$@"' % (shell.quote(fix.short_path), arguments))
    ctx.actions.write(
        launcher,
        "\n".join(commands) + "\n",
        is_executable = True,
    )
    return launcher, ctx.runfiles().merge_all(runfiles)

def _fix_script_binary_impl(ctx):
    script = ctx.file.script
    launcher, runfiles = _fix_cli_launcher(
        ctx,
        ctx.executable._fix,
        '-l %s run "$root"/%s' % (shell.quote(ctx.attr.result_label), shell.quote(script.short_path)),
        [script] + ctx.files.data,
        installers = ctx.attr.installers,
    )
    return [DefaultInfo(executable = launcher, runfiles = runfiles)]

fix_script_binary = rule(
    implementation = _fix_script_binary_impl,
    executable = True,
    attrs = {
        "script": attr.label(allow_single_file = [".fix"], mandatory = True),
        "result_label": attr.string(mandatory = True),
        "data": attr.label_list(allow_files = True),
        "installers": attr.label_list(),
        "_fix": attr.label(default = "//fix/cli:fix", executable = True, cfg = "target"),
    },
)

def _resources(ctx):
    jobs = ctx.attr.jobs or ctx.attr._jobs[BuildSettingInfo].value
    memory = ctx.attr.memory
    if not memory:
        memory = 16384
        for _ in range(32):
            if memory < jobs * 1024:
                memory *= 2
    return jobs, memory

def fix_action(ctx, fix, commands, inputs, outputs, mnemonic, jobs, memory):
    ctx.actions.run_shell(
        command = "\n".join([
            "set -euo pipefail",
            "execroot=$PWD",
            'fix="$execroot"/%s' % shell.quote(fix.path),
            'export FIX_UNSIGNED=true',
            'work=$(mktemp -d "$execroot"/%s/.fix-action.XXXXXX)' % shell.quote(outputs[0].dirname),
            "trap 'rm -rf \"$work\"' EXIT",
            'export FIX_CONFIG_DIR="$work/config"',
            'export XDG_DATA_HOME="$work/data"',
            'export FIX_TRUST="$work/.fix/trust" TMPDIR="$work/tmp"',
            'export FIX_SCHEDULER=scheduler',
            'mkdir "$TMPDIR"',
            'cd "$work"',
        ] + commands),
        inputs = inputs + [fix],
        outputs = outputs,
        mnemonic = mnemonic,
        use_default_shell_env = True,
        execution_requirements = {
            "no-sandbox": "1",
            "no-remote-exec": "1",
            "resources:fix:1": "",
            "resources:cpu:%d" % jobs: "",
            "resources:memory:%d" % memory: "",
        },
    )

def _archive(path, excludes = ""):
    return 'tar --create --file "$execroot"/%s --mtime=@0 --owner=0 --group=0 --numeric-owner --sort=name %s.fix' % (shell.quote(path), excludes)

def _fix_program_install_impl(ctx):
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    fix = ctx.executable._fix
    programs = []
    labels = []
    entries = []
    for target, label in ctx.attr.programs.items():
        files = target.files.to_list()
        if len(files) != 1 or files[0].extension != "elf":
            fail("%s must provide one Fix ELF" % target.label)
        program = files[0]
        programs.append(program)
        labels.append(shell.quote(label))
        entries.append('%s"$execroot"/%s' % (shell.quote(label + "="), shell.quote(program.path)))
    commands = [
        '"$fix" init',
        '"$fix" import "$execroot"/%s' % shell.quote(ctx.file._seed.path),
        '"$execroot"/%s add . %s' % (shell.quote(ctx.file._seed_tool.path), " ".join(entries)),
        '"$fix" plumbing visit --paths --without-backing trusted-compiler %s | LC_ALL=C sort -zu | ' % " ".join(labels) +
        'tar --create --file "$execroot"/%s --mtime=@0 --owner=0 --group=0 --numeric-owner --no-recursion --null --files-from=-' % shell.quote(archive.path),
    ]
    fix_action(ctx, fix, commands, programs + [ctx.file._seed, ctx.file._seed_tool], [archive], "FixProgramArchive", 1, 1024)
    launcher, runfiles = _fix_cli_launcher(
        ctx,
        fix,
        'import --sign "$root"/%s' % shell.quote(archive.short_path),
        [archive],
    )
    return [DefaultInfo(files = depset([archive, launcher]), executable = launcher, runfiles = runfiles)]

fix_program_install = rule(
    implementation = _fix_program_install_impl,
    executable = True,
    attrs = {
        "programs": attr.label_keyed_string_dict(allow_files = [".elf"], mandatory = True),
        "_fix": attr.label(default = "//fix/cli:fix", executable = True, cfg = "target"),
        "_seed": attr.label(default = "//bootstrap:seed", allow_single_file = True),
        "_seed_tool": attr.label(default = "//bootstrap:seed_tool", allow_single_file = True),
    },
)

def _fix_run_impl(ctx):
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    handle = ctx.actions.declare_file(ctx.label.name + ".handle")
    jobs, memory = _resources(ctx)
    commands = ['"$fix" init']
    archives = [file for target in ctx.attr.archives for file in target[DefaultInfo].files.to_list()]
    for file in archives:
        commands.append('"$fix" import "$execroot"/%s' % shell.quote(file.path))
    inputs = []
    for target, name in ctx.attr.data.items():
        file = target[DefaultInfo].files.to_list()[0]
        commands.append('cp "$execroot"/%s %s' % (shell.quote(file.path), shell.quote(name)))
        inputs.append(file)
    bindings = " ".join(["-b " + shell.quote(name + "=" + expression) for name, expression in ctx.attr.bindings.items()])
    commands += [
        '"$fix" --config jobs=%d --config memory=%d %s eval %s > "$execroot"/%s' % (jobs, memory, bindings, shell.quote(ctx.attr.expression), shell.quote(handle.path)),
        _archive(archive.path, "--exclude=.fix/labels "),
    ]
    fix_action(ctx, ctx.file.fix, commands, inputs + archives, [archive, handle], "FixRun", jobs, memory)
    return [
        DefaultInfo(files = depset([archive])),
        OutputGroupInfo(handle = depset([handle])),
        FixRunInfo(archive = archive, handle = handle),
    ]

fix_run = rule(
    doc = "Imports `archives`, evaluates `expression` with `bindings` (as `fix eval`), and archives the repository without labels. The `handle` output group holds the result handle.",
    implementation = _fix_run_impl,
    attrs = {
        "expression": attr.string(mandatory = True),
        "bindings": attr.string_dict(),
        "data": attr.label_keyed_string_dict(allow_files = True, doc = "Files copied into the working directory under the given names."),
        "archives": attr.label_list(allow_files = [".tar"], doc = "Repository archives to import."),
        "jobs": attr.int(default = 0),
        "memory": attr.int(default = 0, doc = "VM memory in MiB; 0 means 1 GiB per job, at least 16 GiB, rounded up to a power of two."),
        "_jobs": attr.label(default = "//build:fix-jobs"),
        "fix": attr.label(default = "//fix/cli:fix", allow_single_file = True, doc = "The Fix CLI that evaluates."),
    },
)
