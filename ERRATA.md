# Documentation/code mismatches

- The continuation section describes capture as yielding a continuation Ref.
  A raw Apply suspended by `return_cc` yields `[request, continuation]`.
  The `get_cc` import returns the continuation on capture and the supplied
  value on resumption. The `eval` import returns the evaluated value to the
  procedure after any suspension. [Fix continuation docs](docs/fix.md#thunks)
- The application limit section describes the resource limit as a guarantee
  that reserved resources suffice. The implementation still uses estimates
  for some allocations. Admission failure is retryable and issues no Apply
  coupon. [Fix limit docs](docs/fix.md#thunks) · [Memory accounting](arca/kernel/MEMORY.md)
- The Flatware input tree omits the leading eight-byte little-endian memory
  limit. The executable is at index one. [Flatware input docs](docs/flatware.md#input-tree)
