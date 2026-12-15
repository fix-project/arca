"""Bootstrap commands and host tools for WALI cross-builds."""

COMMANDS = {
    "clang": "usr/bin/clang",
    "lld": "usr/bin/ld.lld",
    "wasm2c": "commands/wasm2c.wasm",
}

WALI_GUEST_TOOLS = [
    "//bootstrap:wali_guest.sh",
    "@local_tools//:make",
    "@local_tools//:nproc",
    "@llvm_host//:bin/clang",
    "@llvm_host//:bin/clang-23",
    "@llvm_host//:bin/lld",
    "@llvm_host//:bin/llvm-ar",
    "@llvm_host//:bin/llvm-nm",
    "@llvm_host//:bin/llvm-ranlib",
    "@llvm_host//:bin/wasm-ld",
    "@llvm_host//:headers",
]
WALI_GUEST_DRIVER = "$(execpath @llvm_host//:bin/clang) $(execpath @local_tools//:make) $(execpath @local_tools//:nproc) "
WALI_GUEST_TAGS = ["manual", "no-sandbox", "no-remote-exec", "requires-network"]
