#!/usr/bin/env bash
set -euo pipefail
root="$TEST_SRCDIR/$TEST_WORKSPACE"
fix="$root/$1"
cd "$TEST_TMPDIR"
export FIX_UNSIGNED=true
export FIX_CONFIG_DIR="$TEST_TMPDIR/config"
"$fix" init
"$fix" import "$root/$4"
export FIX_TRUST="$TEST_TMPDIR/.fix/trust"
fib=$("$fix" --config jobs=4 "*#(549453824u64 @label(\"compile\") @file(\"$root/$2\") 2u64)")
"$fix" plumbing is-tag "$fib"
add=$("$fix" --config jobs=4 "*#(549453824u64 @label(\"compile\") @file(\"$root/$3\") 2u64)")
result=$("$fix" --config jobs=4 "*#(536870912u64 @handle(\"$fib\") 5u64 @handle(\"$add\"))")
test "$("$fix" plumbing read-blob --u64 "$result")" = 8
error=$("$fix" --config jobs=4 '*#(545259520u64 @label("compile") "not WebAssembly")')
"$fix" plumbing is-tag "$error"
mapfile -t fields < <("$fix" plumbing read-tree "$error")
test "$("$fix" plumbing read-blob --string "${fields[2]}")" = Error
