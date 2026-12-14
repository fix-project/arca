"""Bazel builds and installers for the Flatware base."""

load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")
load("@bazel_skylib//lib:shell.bzl", "shell")
load("//bootstrap:tools.bzl", "WALI_GUEST_DRIVER", "WALI_GUEST_TAGS", "WALI_GUEST_TOOLS")
load("//build:fix.bzl", "fix_action")

PackageInfo = provider(fields = ["archive", "handle"])

def wali_cross_build(name, command, patches = [], config = None):
    inputs = ([config] if config else []) + patches
    native.genrule(
        name = name,
        srcs = [":sources.fix", "//bootstrap:wali_sysroot", "//bootstrap:seed", "//fix/cli:fix"] + inputs,
        outs = [command + "_guest.wasm"],
        tools = WALI_GUEST_TOOLS,
        cmd = "bash $(location //bootstrap:wali_guest.sh) $@ $(location :sources.fix) " +
              "$(location //bootstrap:wali_sysroot) " + WALI_GUEST_DRIVER + command +
              " $(execpath //fix/cli:fix) $(location //bootstrap:seed)" +
              "".join([" $(location %s)" % src for src in inputs]),
        tags = WALI_GUEST_TAGS,
    )

def _path(file):
    return '"$execroot"/' + shell.quote(file.path)

def _runfile(file):
    return '"$root"/' + shell.quote(file.short_path)

def _launcher(ctx, package, mode, mounts = [], memory_mib = 2048, mount = "/usr", sign = False):
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    fix = ctx.file._fix
    files = [fix, package.archive]
    commands = ['fix=' + _runfile(fix)]
    if mode == "install":
        commands.append('exec "$fix" import ' + ('--sign ' if sign else '') + _runfile(package.archive) + ' "$@"')
    else:
        files.append(package.handle)
        commands.extend([
            '"$fix" import ' + _runfile(package.archive),
            'package=$(<' + _runfile(package.handle) + ')',
        ])
    if mode == "fix":
        commands.extend([
            """expression='*#(2147483648u64 @handle("'$package'")'""",
            """for ((i = 0; i < $#; ++i)); do expression+=' $'$i; done""",
            """printf '%s)\\n' "$expression" | "$fix" run - -- "$@" """,
        ])
    elif mode == "flatware":
        commands.append('mounts=()')
        if mount != "/" and not any([path == "/" for path, _ in mounts]):
            commands.append('mounts+=(--mount /=base)')
        for path, target in mounts:
            mounted = target[PackageInfo]
            files.extend([mounted.archive, mounted.handle])
            commands.extend([
                '"$fix" import ' + _runfile(mounted.archive),
                'mounted=$(<' + _runfile(mounted.handle) + ')',
                'mounts+=(--mount %s"$mounted")' % shell.quote(path + "="),
            ])
        commands.extend([
            """if ((!$#)); then set -- /bin/sh; fi""",
            """exec "$fix" flatware run --limit %dM --mount '/tmp=()' --env PATH=/usr/bin:/bin --env TMPDIR=/tmp --mount %s"$package" "${mounts[@]}" -- "$@" """ % (memory_mib, shell.quote(mount + "=")),
        ])
    ctx.actions.write(
        script,
        """#!/usr/bin/env bash
set -euo pipefail
root=$(realpath "${RUNFILES_DIR:-$0.runfiles}/%s")
cd "${BUILD_WORKING_DIRECTORY:-$PWD}"
%s
""" % (ctx.workspace_name, "\n".join(commands)),
        is_executable = True,
    )
    runfiles = ctx.runfiles(files = files).merge(ctx.attr._fix[DefaultInfo].default_runfiles)
    return script, runfiles

def _package_impl(ctx):
    archive = ctx.actions.declare_file(ctx.label.name + ".tar")
    handle = ctx.actions.declare_file(ctx.label.name + ".handle")
    outputs = [archive, handle]
    jobs = ctx.attr._jobs[BuildSettingInfo].value
    commands = [
        '"$fix" init',
        '"$fix" import ' + _path(ctx.file._seed),
        'recipe_inputs=()',
    ]
    inputs = [ctx.file._seed, ctx.file.recipe]
    for target, binding in ctx.attr.deps.items():
        dep = target[PackageInfo]
        inputs.extend([dep.archive, dep.handle])
        commands.extend([
            '"$fix" import ' + _path(dep.archive),
            'value=$(<' + _path(dep.handle) + ')',
            """recipe_inputs+=(%s"$value"'"))')""" % shell.quote("(" + json.encode(binding) + ' @handle("'),
        ])
    if ctx.attr.programs:
        inputs.append(ctx.file._seed_tool)
    for target, name in ctx.attr.programs.items():
        file = target.files.to_list()[0]
        inputs.append(file)
        commands.extend([
            '%s add . %s%s' % (_path(ctx.file._seed_tool), shell.quote(name + "="), _path(file)),
            'recipe_inputs+=(%s)' % shell.quote("(%s @label(%s))" % (json.encode(name), json.encode(name))),
        ])
    for target, name in ctx.attr.data.items():
        file = target.files.to_list()[0]
        inputs.append(file)
        commands.append('mkdir -p -- "$(dirname -- %s)"' % shell.quote(name))
        commands.append('cp -R -- %s %s' % (_path(file), shell.quote(name)))
        commands.append('chmod -R u+rwX -- %s' % shell.quote(name))
        commands.append('recipe_inputs+=(%s)' % shell.quote("(%s @file(%s))" % (json.encode(name), json.encode(name))))
    if ctx.file.root:
        inputs.append(ctx.file.root)
        for directory, (storage, mode) in ctx.attr.directories.items():
            commands.extend([
                'value=$("$fix" flatware add --file-mode %s %s %s/%s %s)' % (shell.quote(mode), "--file-refs" if storage == "refs" else "", _path(ctx.file.root), shell.quote(directory), shell.quote(directory)),
                """recipe_inputs+=(%s"$value"'"))')""" % shell.quote("(" + json.encode(directory) + ' @handle("'),
            ])
    for name, expression in ctx.attr.values.items():
        commands.append('recipe_inputs+=(%s)' % shell.quote("(%s %s)" % (json.encode(name), expression)))
    memory = 32768
    commands.extend([
        'cp -- %s compute.fix' % _path(ctx.file.recipe),
        'result=$("$fix" --config jobs=%d --config memory=%d run --limit=2G compute.fix -- "(${recipe_inputs[*]})")' % (jobs, memory),
        '''"$fix" export --without-backing '@label("compile")' '@handle("'$result'")' %s''' % _path(archive),
        """printf '%%s\\n' "$result" > %s""" % _path(handle),
    ])
    if ctx.attr.install_label:
        commands.append('"$fix" label set %s "$result"' % shell.quote(ctx.attr.install_label))
        commands.append('tar --append --file %s --mtime=@0 --owner=0 --group=0 --numeric-owner %s' % (
            _path(archive),
            shell.quote(".fix/labels/" + ctx.attr.install_label),
        ))
    fix_action(ctx, ctx.file._fix, commands, inputs, outputs, "FixPackage", jobs, memory)
    package = PackageInfo(archive = archive, handle = handle)
    launcher, runfiles = _launcher(
        ctx,
        package,
        ctx.attr.kind,
        mounts = zip(ctx.attr.mount_paths, ctx.attr.mount_packages),
        memory_mib = ctx.attr.memory_mib,
        mount = ctx.attr.mount,
    )
    return [
        DefaultInfo(
            files = depset(outputs + [launcher]),
            executable = launcher,
            runfiles = runfiles,
        ),
        OutputGroupInfo(archive = depset([archive])),
        package,
    ]

_package = rule(
    implementation = _package_impl,
    executable = True,
    attrs = {
        "kind": attr.string(values = ["fix", "flatware"]),
        "recipe": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_keyed_string_dict(providers = [PackageInfo]),
        "install_label": attr.string(),
        "mount_paths": attr.string_list(),
        "mount_packages": attr.label_list(providers = [PackageInfo]),
        "memory_mib": attr.int(default = 2048),
        "mount": attr.string(default = "/usr"),
        "data": attr.label_keyed_string_dict(allow_files = True),
        "programs": attr.label_keyed_string_dict(allow_files = True),
        "root": attr.label(allow_single_file = True),
        "directories": attr.string_list_dict(),
        "values": attr.string_dict(),
        "_fix": attr.label(default = "//fix/cli:fix", allow_single_file = True),
        "_seed": attr.label(default = "//bootstrap:seed", allow_single_file = True),
        "_seed_tool": attr.label(default = "//bootstrap:seed_tool", allow_single_file = True),
        "_jobs": attr.label(default = "//build:fix-jobs"),
    },
)

def _install_impl(ctx):
    launcher, runfiles = _launcher(ctx, ctx.attr.package[PackageInfo], "install", sign = ctx.attr.sign)
    return [DefaultInfo(executable = launcher, runfiles = runfiles)]

_install = rule(
    implementation = _install_impl,
    executable = True,
    attrs = {
        "package": attr.label(mandatory = True, providers = [PackageInfo]),
        "sign": attr.bool(),
        "_fix": attr.label(default = "//fix/cli:fix", allow_single_file = True),
    },
)

def fix_package(name, kind = "flatware", deps = {}, data = {}, programs = {}, root = None, directories = {}, values = {}, mounts = {}, memory_mib = 2048, mount = "/usr", install_label = ""):
    if mounts and kind != "flatware":
        fail("mounts require a Flatware package")
    inputs = deps.keys() + programs.values() + data.values() + directories.keys() + values.keys()
    if len(inputs) != len({key: None for key in inputs}):
        fail("package inputs must have distinct names")
    _package(
        name = name,
        kind = kind,
        recipe = "compute.fix",
        deps = {(package if package.startswith("//") else "//packages/" + package): binding for binding, package in deps.items()},
        install_label = install_label,
        mount_paths = mounts.keys(),
        mount_packages = ["//packages/" + package for package in mounts.values()],
        mount = mount,
        memory_mib = memory_mib,
        data = data,
        programs = programs,
        root = root,
        directories = directories,
        values = values,
        tags = ["manual"],
        visibility = ["//visibility:public"],
    )
    for target in ["build", "run"]:
        native.alias(
            name = target,
            actual = ":" + name,
            tags = ["manual"],
            visibility = ["//visibility:public"],
        )
    if install_label:
        _install(
            name = "install",
            package = ":" + name,
            sign = kind == "fix",
            tags = ["manual"],
            visibility = ["//visibility:public"],
        )
