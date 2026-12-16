"""Embed the native addblob executable in the Wasm programs."""

def _host_platform_impl(_settings, _attr):
    return {"//command_line_option:platforms": ["//build/platforms:host"]}

_host_platform = transition(
    implementation = _host_platform_impl,
    inputs = [],
    outputs = ["//command_line_option:platforms"],
)

def _host_artifact_impl(ctx):
    source = ctx.attr.src[0][DefaultInfo].files.to_list()[0]
    output = ctx.actions.declare_file(ctx.label.name + "." + source.extension)
    ctx.actions.symlink(output = output, target_file = source)
    return [DefaultInfo(files = depset([output]))]

host_artifact = rule(
    implementation = _host_artifact_impl,
    attrs = {
        "src": attr.label(cfg = _host_platform, mandatory = True),
        "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
    },
)
