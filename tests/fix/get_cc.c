#include "fixture.h"
static uint64_t counter;
ENTRY {
  (void)combination;
  fix_handle reply = fix_get_cc();
  ++counter;
  if (fix_get_data_type(reply) == FIX_BLOB)
    return fix_create_blob_i64(number(reply) + counter);
  fix_handle fields[] = {reply, fix_create_blob_i64(counter)};
  return tree(fields, 2);
}
