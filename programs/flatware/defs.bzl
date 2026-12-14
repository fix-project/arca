"""Build Flatware-compatible Fix procedures with the WASI C++ SDK."""

load("//build:defs.bzl", "fix_procedure")

def flatware_cxx_procedure(name, srcs, extra_sources = "", setup = "", flags = ""):
    compiled = name + "_compiled"
    native.genrule(
        name = compiled,
        srcs = srcs + [
            "//fix/sdk:headers",
            "//programs/flatware:minimal_wasi.cc",
            "//programs/flatware:runtime.h",
        ],
        tools = [
            "@wasi_sdk//:bin/clang++",
            "@wasi_sdk//:tools",
        ],
        outs = [compiled + ".wasm"],
        cmd = setup + """
            $(execpath @wasi_sdk//:bin/clang++) --target=wasm32-unknown-wasip1 -std=c++17 \
                -O2 -fno-exceptions -ffunction-sections -fdata-sections \
                -mexec-model=reactor -Wl,--export-memory -Ifix/sdk/include -I. \
                $(location //programs/flatware:minimal_wasi.cc) """ +
              " ".join(["$(location %s)" % source for source in srcs if source.endswith(".cc")]) +
              " " + extra_sources + " " + flags + " -o $@",
    )
    fix_procedure(name = name, wasm = ":" + compiled, memories = 2)
