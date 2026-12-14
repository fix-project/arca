#ifndef FIX_FLATWARE_RUNTIME_H
#define FIX_FLATWARE_RUNTIME_H

#include <string>
#include <string_view>
#include <utility>
#include <vector>

extern "C" {
#include "fix.h"
#include "wasm.h"

WASM_MEMORY(1);
WASM_MEMORY_COPY(0, 1);
void _initialize();
}

namespace flatware {

class Value {
 public:
  Value() = default;
  explicit Value(fix_handle handle) : handle_(handle) {}
  Value(const Value& other)
      : handle_(other ? fix_clone(other.handle_) : kEmpty) {}
  Value(Value&& other) noexcept
      : handle_(std::exchange(other.handle_, kEmpty)) {}
  Value& operator=(Value other) {
    std::swap(handle_, other.handle_);
    return *this;
  }
  ~Value() {
    if (*this) fix_close(handle_);
  }
  explicit operator bool() const { return handle_ != kEmpty; }
  fix_handle get() const { return handle_; }
  fix_handle release() { return std::exchange(handle_, kEmpty); }
  size_t size() const { return fix_len(handle_); }

 private:
  static constexpr fix_handle kEmpty = UINT32_MAX;
  fix_handle handle_ = kEmpty;
};

using Values = std::vector<Value>;

inline Value Tree(const Values& values) {
  std::vector<fix_handle> handles;
  handles.reserve(values.size());
  for (const auto& value : values) handles.push_back(value.get());
  return Value(fix_create_tree(handles.data(), handles.size()));
}

inline Value Blob(std::string_view bytes) {
  const size_t pages = (bytes.size() + 65535) / 65536;
  const size_t current = wasm_memory_size_1();
  if (pages > current && wasm_memory_grow_1(pages - current) < 0)
    __builtin_trap();
  wasm_memory_copy_0_to_1(nullptr, bytes.data(), bytes.size());
  Value blob(fix_create_blob(1, bytes.size()));
  fix_detach_blob(1, 0);
  return blob;
}

inline Value U64(uint64_t value) { return Value(fix_create_blob_i64(value)); }

inline Value Eval(const Value& value) { return Value(fix_eval(value.get())); }

inline Value Strict(const Value& thunk) {
  return Value(fix_create_strict_encode(thunk.get()));
}

inline Value Object(Value value) {
  while (value && !fix_is_object(value.get())) {
    if (fix_get_type(value.get()) == FIX_REF)
      value = Strict(Value(fix_create_identification_thunk(value.get())));
    else if (fix_get_type(value.get()) == FIX_THUNK)
      value = Strict(value);
    value = Eval(value);
  }
  return value;
}

inline Value Get(const Value& tree, size_t index) {
  auto object = Object(tree);
  fix_handle field;
  if (object && fix_get_data_type(object.get()) == FIX_TREE &&
      index < object.size() &&
      fix_access_tree(object.get(), index, &field, 1) == 1)
    return Value(field);
  return {};
}

inline Values Fields(const Value& value) {
  auto object = Object(value);
  Values fields;
  if (object && fix_get_data_type(object.get()) == FIX_TREE) {
    fields.reserve(object.size());
    for (size_t index = 0; index < object.size(); ++index)
      fields.push_back(Get(object, index));
  }
  return fields;
}

inline std::string String(const Value& value) {
  auto blob = Object(value);
  if (!blob || !fix_is_blob_obj(blob.get())) return {};
  std::string bytes(blob.size(), '\0');
  fix_access_blob(blob.get(), 0, bytes.data(), bytes.size());
  return bytes;
}

inline void Advise(const Value& combination, std::string_view key,
                   std::string_view message = {}) {
  fix_advise(combination.get(), key.data(), key.size(), message.data(),
             message.size());
}

inline bool Directory(const Value& entry) {
  return String(Get(Get(entry, 1), 1)) == "\x03";
}

inline Value invocation;
inline std::string diagnostics;

[[noreturn]] inline void Fail(std::string_view message) {
  fix_exit(Tree({Blob("Fix.error"), Blob(message)}).release());
}

inline void Initialize(fix_handle input) {
  _initialize();
  invocation = Object(Value(input));
  Advise(invocation, "fix::canonicalize");
}

}  // namespace flatware

#endif
