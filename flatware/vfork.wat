(module
  (import "flatware_guest" "__indirect_function_table" (table $guest 0 funcref))
  (import "flatware_control" "exit_tag" (tag $exit))
  (import "wali" "__vfork_begin" (func $begin (result i32)))
  (import "wali" "__vfork_finish" (func $finish (param i32) (result i32)))
  (type $child (func (param i32) (result i32)))
  (func (export "run") (param $entry i32) (param $argument i32) (result i32)
    (local $error i32)
    (local.set $error (call $begin))
    (if (local.get $error) (then (return (local.get $error))))
    (call $finish
      (try (result i32)
        (do (call_indirect $guest (type $child) (local.get $argument) (local.get $entry)))
        (catch $exit (i32.const 0))))))
