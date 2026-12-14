(module
  (import "wasi_snapshot_preview1" "fd_prestat_get" (func $prestat (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "sched_yield" (func $yield (result i32)))
  (memory (export "memory") 1)
  (tag $payload (param i32))
  (type $producer (func))
  (table 1 funcref)
  (elem (i32.const 0) $raise)
  (func $raise (type $producer)
    i32.const 42
    throw $payload)
  (func (export "_start")
    (if (call $yield) (then unreachable))
    block $caught (result i32)
      try_table (catch $payload $caught)
        block $exception (result exnref)
          try_table (catch_all_ref $exception)
            i32.const 0
            call_indirect (type $producer)
          end
          unreachable
        end
        throw_ref
      end
      unreachable
    end
    i32.const 42
    i32.ne
    if
      unreachable
    end
    (if (call $prestat (i32.const 3) (i32.const 0))
      (then unreachable))))
