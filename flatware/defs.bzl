"""WASIp1 command modules running against Flatware."""

load("//build:defs.bzl", "fix_procedure")

WALI_LIBRARIES = {
    "//flatware:merged_wasm": "wasi_snapshot_preview1",
    "//flatware:vfork_library": "flatware_vfork",
    "//flatware:wali_library": "wali",
}

def flatware_procedure(name, wasm, runnable = False, visibility = None, artifact_visibility = ["//visibility:private"]):
    flatware_module(name + "_flatware", wasm)
    fix_procedure(
        name = name + "_elf" if runnable else name,
        wasm = ":" + name + "_flatware",
        visibility = artifact_visibility if runnable else visibility,
        artifact_visibility = artifact_visibility,
    )

def flatware_module(name, wasm, **kwargs):
    native.genrule(
        name = name,
        srcs = [wasm, "//flatware:adapter_wasm", "//flatware:control_wasm"],
        tools = ["//flatware:flatware_adapt_host"],
        outs = [name + ".wasm"],
        cmd = "$(execpath //flatware:flatware_adapt_host) --wasi $(location //flatware:adapter_wasm) " +
              "$(location //flatware:control_wasm) $(location " + wasm + ") $@",
        **kwargs
    )
