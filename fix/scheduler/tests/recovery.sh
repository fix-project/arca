#!/usr/bin/env bash
set -euo pipefail

root="$TEST_SRCDIR/$TEST_WORKSPACE"
fix="$root/$1"
seed_tool="$root/$2"
cd "$TEST_TMPDIR"
export FIX_UNSIGNED=true FIX_CONFIG_DIR="$PWD/config" FIX_TRUST="$PWD/.fix/trust"
mkdir toolchain
"$fix" init
"$seed_tool" create . "$root/$3" "$root/$4" "$root/$4" toolchain     "fix-parser=$root/$5" "scheduler=$root/$6" "capture=$root/$7"

pair=$("$fix" --config memory=2048 eval '*#(67108864u64 @label("capture") 21u64)' 2>scheduler.log)
grep -Fx 'recovery witness issued' scheduler.log
mapfile -t fields < <("$fix" plumbing read-tree "$pair")
test "$("$fix" plumbing read-blob --u64 "${fields[0]}")" = 22

nested=$("$fix" --config memory=2048 eval '*#(67108864u64 @label("capture") 21u64 0u64 0u64)' 2>nested.log)
grep -Fx 'nested recovery witness issued' nested.log
mapfile -t fields < <("$fix" plumbing read-tree "$nested")
test "$("$fix" plumbing read-blob --u64 "${fields[0]}")" = 73
