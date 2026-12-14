(module
  (import "fix" "clock" (func $clock (result i64)))
  (import "fix" "create_blob_i64" (func $blob (param i64) (result i32)))
  (func
    (export "_fix_apply")
    (param $input i32)
    (result i32)
    (local $first i64)
    (local.set $first (call $clock))
    (call $blob (i64.sub (call $clock) (local.get $first)))))
