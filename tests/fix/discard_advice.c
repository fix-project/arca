#include "fixture.h"

ENTRY {
  if (fix_len(combination) == 2) {
    static const char payload[] = "This never-delivered advice owns a named Blob";
    fix_advise(combination, "sample::discard", 15, payload, sizeof(payload));
    return combination;
  }

  if (fix_len(combination) == 3)
    return fix_effect(field(combination, 2));
  if (fix_len(combination) == 4) {
    fix_handle key = field(combination, 2), payload = field(combination, 3);
    uint8_t k[64], p[64];
    uint32_t nk = fix_len(key), np = fix_len(payload);
    check(nk <= sizeof(k) && np <= sizeof(p));
    check(fix_access_blob(key, 0, k, nk) == nk);
    check(fix_access_blob(payload, 0, p, np) == np);
    fix_advise(combination, (const char *)k, nk, p, np);
    return combination;
  }

  uint64_t status;
  fix_handle epoch = fix_coordinate_handles(
      (const uint8_t *)"worker_listen", 13, 0, 0, &status);
  check(status == 0);
  fix_handle started = fix_effect(field(combination, 2));
  check(number(field(started, 0)) == 0 && number(field(started, 1)) == 0);
  fix_coordinate_handles((const uint8_t *)"worker_wait", 11, &epoch, 1,
                         &status);
  check(status == 0);
  check(number(field(fix_effect(field(combination, 3)), 0)) == 0);
  fix_handle ready = fix_effect(field(combination, 4));
  check(number(field(ready, 0)) == 0 && fix_len(field(ready, 1)) == 0);
  return fix_create_blob_i64(1);
}
