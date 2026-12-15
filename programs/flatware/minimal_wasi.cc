#include "runtime.h"

using flatware::diagnostics;
using flatware::Fail;

namespace {

struct IoVector {
  const char* data;
  uint32_t size;
};

constexpr uint32_t kBadFileDescriptor = 8;
constexpr uint32_t kIllegalSeek = 70;

}  // namespace

extern "C" uint32_t __imported_wasi_snapshot_preview1_fd_write(
    uint32_t fd, const IoVector* vectors, uint32_t count, uint32_t* written) {
  if (fd != 1 && fd != 2) return kBadFileDescriptor;
  *written = 0;
  for (uint32_t index = 0; index < count; ++index) {
    const auto& vector = vectors[index];
    diagnostics.append(vector.data, vector.size);
    *written += vector.size;
  }
  return 0;
}

extern "C" uint32_t __imported_wasi_snapshot_preview1_fd_read(
    uint32_t, const IoVector*, uint32_t, uint32_t*) {
  return kBadFileDescriptor;
}

extern "C" uint32_t __imported_wasi_snapshot_preview1_fd_seek(
    uint32_t, int64_t, uint32_t, uint64_t*) {
  return kIllegalSeek;
}

extern "C" uint32_t __imported_wasi_snapshot_preview1_fd_close(uint32_t fd) {
  return fd < 3 ? 0 : kBadFileDescriptor;
}

extern "C" uint32_t __imported_wasi_snapshot_preview1_clock_time_get(
    uint32_t, uint64_t, uint64_t* time) {
  *time = 0;
  return 0;
}

extern "C" [[noreturn]] void __imported_wasi_snapshot_preview1_proc_exit(uint32_t status) {
  Fail(diagnostics.empty() ? "WASI exit " + std::to_string(status)
                           : diagnostics);
}
