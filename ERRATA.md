# Documentation/code mismatches

- `docs/fix.md` and `docs/fix.wat`: `return_cc` exposes a request and its
  continuation as a pair.
- `docs/fix.md`: `get_cc` first returns its continuation `k`. Applying
  `[limit, k, v]` resumes the `get_cc` call, which returns `v`. The runtime
  does not mark which case occurred; the code that captures `k` and the code
  that applies it must agree on how to tell them apart.
- `docs/flatware.md`: CPIO directory images are not implemented.
- `docs/fix.wat`: the prototype also provides terminal `fix.exit`, with
  signature `(param i32)` and no result, for completing an invocation without
  unwinding. The Rust SDK uses it to return panic messages as an untagged Tree
  `[Blob("Rust.panic"), Blob(message)]`. Wasm traps return an untagged Tree
  `[Blob("Wasm.trap"), Blob(u32 trap_code in little-endian)]`.
- `docs/fix.wat`: `create_blob` takes the memory's contents. Afterwards the
  memory is detached and has size zero. The prototype also provides
  `create_blob_from_range`, with signature `(param $memory_index i32)
  (param $offset i32) (param $len i32) (result i32)`, which copies a byte
  range and leaves the memory unchanged.
- `docs/fix.md`: the prototype collector accepts at most 1,048,576
  witnesses per request. This bounds descriptor allocation without closing slots
  during an invocation.
- `docs/fix.md`: application metadata at combination index zero must contain an
  eight-byte little-endian memory budget. Unprivileged execution enforces the
  Fix Shell accounting contracts in `arca/kernel/MEMORY.md`, which distinguish
  structural quantities and justified bounds from unproved estimates. Coverage
  of all allocation paths is still incomplete. Admission errors
  are retryable and do not produce Apply coupons. Existing repositories must be
  cleared; the kernel certificate identity is unchanged.
- `docs/fix.md`: the Fix kernel links the coupon collector from the verified
  WebAssembly module. Scheduler combinations are
  `[memory_limit, scheduler, mode, input]`. A scheduler submits
  `[rule, lhs, rhs, witnesses]` to the kernel, which issues the coupon under
  the kernel author. Cached coupons from the standalone collector are ignored.
  A scheduler may also submit a straight-line certificate as `coupon_check`
  with two arguments: a Blob program and a Tree of inputs. The program is a
  sequence of unsigned 64-bit little-endian words. Each step is either
  `0, rule, lhs, rhs, count, coupon…` (`coupon_collect`) or `call, value`,
  where call 1, 2 or 3 is `storage_eval`, `storage_select` or
  `storage_canonicalize`. Operands below the input count name inputs; the
  rest name earlier steps' results. The kernel identifies each premise
  coupon's claim to form its witness, checks the steps in order, fails at the
  first failed step, and returns only the last step's result.
- `docs/fix.wat`: the prototype also provides `coordinate`, with signature
  `(param $name i32) (param $name_length i32) (param $arguments i32)
  (param $count i32) (param $status i32) (result i32)`. It passes a name and
  an array of handles to the scheduler host, writes an eight-byte status, and
  returns a handle. It traps unless the invocation is privileged and runs
  under a scheduler.
- `docs/fix.wat`: the prototype also provides `clock`, with signature
  `(result i64)`. It returns the host's time-stamp counter, which does not
  decrease, and traps unless the invocation is privileged.
- The scheduler SDK assumes the worker count and memory capacity reported by
  `worker_config` do not change during a scheduler instance's lifetime.
