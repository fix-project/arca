#include "module.h"

struct w2c_fix {
  void *exchange;
  wasm_rt_memory_t *memory;
};

extern void fix_collector_set_trap(void *);
extern void *fix_collector_trap_target(void);
extern void *fix_collector_allocate(size_t, size_t);
extern void fix_collector_free(void *, size_t, size_t);

struct collector {
  w2c_collector module;
  struct w2c_fix fix;
};

static void instantiate(struct collector *instance) {
  instance->fix = (struct w2c_fix){.memory = &instance->module.w2c_M0};
  wasm2c_collector_instantiate(&instance->module, &instance->fix);
}

void *fix_collector_create(void) {
  struct collector *instance = fix_collector_allocate(
      sizeof(struct collector), _Alignof(struct collector));
  instantiate(instance);
  return instance;
}

void fix_collector_destroy(void *handle) {
  struct collector *instance = handle;
  wasm2c_collector_free(&instance->module);
  fix_collector_free(instance, sizeof(struct collector),
                     _Alignof(struct collector));
}

u32 fix_collector_step(void *handle, void *exchange) {
  struct collector *instance = handle;
  instance->fix.exchange = exchange;
  void *target[5];
  fix_collector_set_trap(target);
  u32 result = __builtin_setjmp(target) == 0
                   ? w2c_collector_0x5Ffix_apply(&instance->module, 0)
                   : UINT32_MAX;
  fix_collector_set_trap(NULL);
  instance->fix.exchange = NULL;
  return result;
}

u32 fix_collector_exchange(void *exchange) {
  struct collector instance;
  instantiate(&instance);
  u32 result = fix_collector_step(&instance, exchange);
  wasm2c_collector_free(&instance.module);
  return result;
}

void wasm_rt_trap(wasm_rt_trap_t trap) {
  (void)trap;
  __builtin_longjmp(fix_collector_trap_target(), 1);
}

void wasm_rt_allocate_memory(wasm_rt_memory_t *memory, uint64_t initial_pages,
                             uint64_t max_pages, bool is64,
                             uint32_t page_size) {
  size_t size = initial_pages * page_size;
  *memory = (wasm_rt_memory_t){
      .data = fix_collector_allocate(size, 1),
      .page_size = page_size,
      .pages = initial_pages,
      .max_pages = max_pages,
      .size = size,
      .is64 = is64,
  };
}

void wasm_rt_free_memory(wasm_rt_memory_t *memory) {
  fix_collector_free(memory->data, memory->size, 1);
}

static u32 checked(u32 result) {
  if (result == UINT32_MAX)
    wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
  return result;
}

#define IMPORT(name, type)                                                     \
  extern u32 fix_collector_##name(void *, type);                               \
  u32 w2c_fix_##name(struct w2c_fix *fix, type value) {                        \
    return checked(fix_collector_##name(fix->exchange, value));                \
  }

#define BINARY_IMPORT(name)                                                    \
  extern u32 fix_collector_##name(void *, u32, u32);                           \
  u32 w2c_fix_##name(struct w2c_fix *fix, u32 lhs, u32 rhs) {                  \
    return checked(fix_collector_##name(fix->exchange, lhs, rhs));             \
  }

IMPORT(get_type, u32)
IMPORT(get_data_type, u32)
IMPORT(get_thunk_type, u32)
IMPORT(get_encode_type, u32)
IMPORT(is_tag, u32)
IMPORT(is_value, u32)
IMPORT(create_blob_i64, u64)
IMPORT(create_ref, u32)
IMPORT(create_tag, u32)
IMPORT(create_tag_unchecked, u32)
IMPORT(create_application_thunk, u32)
IMPORT(create_selection_thunk, u32)
IMPORT(create_identification_thunk, u32)
IMPORT(create_strict_encode, u32)
IMPORT(create_shallow_encode, u32)
IMPORT(clone, u32)
BINARY_IMPORT(equals)
BINARY_IMPORT(same_handle_bytes)
BINARY_IMPORT(get_tree_element)

extern u64 fix_collector_len(void *, u32);
u64 w2c_fix_len(struct w2c_fix *fix, u32 slot) {
  u64 result = fix_collector_len(fix->exchange, slot);
  if (result == UINT64_MAX)
    wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
  return result;
}

static uint8_t *range(wasm_rt_memory_t *memory, u32 offset, uint64_t length) {
  if (offset > memory->size || length > memory->size - offset)
    wasm_rt_trap(WASM_RT_TRAP_OOB);
  return memory->data + offset;
}

extern u32 fix_collector_create_tree(void *, const uint8_t *, u32);
u32 w2c_fix_create_tree(struct w2c_fix *fix, u32 pointer, u32 length) {
  return checked(fix_collector_create_tree(
      fix->exchange, range(fix->memory, pointer, (uint64_t)length * 4),
      length));
}

extern u32 fix_collector_access_blob(void *, u32, u32, uint8_t *, u32);
u32 w2c_fix_access_blob(struct w2c_fix *fix, u32 slot, u32 offset, u32 pointer,
                        u32 length) {
  return checked(fix_collector_access_blob(fix->exchange, slot, offset,
                                           range(fix->memory, pointer, length),
                                           length));
}
