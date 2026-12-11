#include "fixture.h"

WASM_MEMORY_COPY(1, 0);

ENTRY {
  fix_handle argument = field(combination, 2);
  if (fix_is_tag(argument)) {
    fix_handle marker = fix_create_blob_i64(73);
    fix_handle inner_fields[] = {argument, marker};
    fix_handle inner = tree(inner_fields, 2);
    fix_handle fields[] = {marker, fix_create_ref(inner), inner};
    return tree(fields, 3);
  }
  if (fix_len(combination) == 5)
    return fix_call_cc(field(combination, 1));

  check(wasm_memory_grow_1(8) != -1);
  uint32_t marker = number(argument);
  const uint32_t position = 8 * 65536 - 4096;
  wasm_memory_copy_0_to_1((void *)(uintptr_t)position, &marker, sizeof(marker));

  if (fix_len(combination) == 4) {
    fix_handle ref = field(combination, 3);
    fix_handle result =
        fix_eval(fix_create_strict_encode(fix_create_identification_thunk(ref)));
    uint32_t original;
    wasm_memory_copy_1_to_0(&original, (void *)(uintptr_t)position,
                            sizeof(original));
    return fix_create_blob_i64(original + number(result));
  }

  fix_handle branch = fix_return_cc(fix_create_blob_i64(marker + 1));
  uint64_t branch_value = number(branch);
  fix_close(branch);
  uint32_t original = 0;
  wasm_memory_copy_1_to_0(&original, (void *)(uintptr_t)position,
                          sizeof(original));
  check(original == marker);
  marker = (uint32_t)(marker + branch_value);
  wasm_memory_copy_0_to_1((void *)(uintptr_t)position, &marker, sizeof(marker));

  fix_handle final = fix_return_cc(fix_create_blob_i64(marker * 2));
  uint64_t final_value = number(final);
  fix_close(final);
  uint32_t branch_marker = 0;
  wasm_memory_copy_1_to_0(&branch_marker, (void *)(uintptr_t)position,
                          sizeof(branch_marker));
  check(branch_marker == marker);
  return fix_create_blob_i64(branch_marker + final_value);
}
