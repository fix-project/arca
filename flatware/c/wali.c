#include "flatware.h"

#define IMPORT(name)                                                           \
  __attribute__((import_module("flatware_control"), import_name(#name)))
IMPORT(read) void guest_read(uint32_t, void *, uint32_t);
IMPORT(write) void guest_write(uint32_t, const void *, uint32_t);
IMPORT(size) uint32_t guest_size(void);
IMPORT(grow) int32_t guest_grow(uint32_t);
IMPORT(exit) __attribute__((noreturn)) void guest_exit(void);
#if WALI_PROCESS
__attribute__((import_module("flatware_signals"), import_name("available")))
bool guest_signal_available(void);
__attribute__((import_module("flatware_signals"), import_name("deliver")))
void guest_signal(uint32_t handler, uint32_t signal);
#endif

#define WALI(name) __attribute__((export_name(#name)))
#define SYS(name) WALI(SYS_##name) int64_t wali_##name

enum {
  L_ESRCH = 3,
  L_E2BIG = 7,
  L_EACCES = 13,
  L_EFAULT = 14,
  L_EINVAL = 22,
  L_ENOTTY = 25,
  L_ENODEV = 19,
  L_ENOMEM = 12,
  L_ENOSYS = 38,
  L_ENAMETOOLONG = 36,
  L_ELOOP = 40,
  AT_FDCWD = -100,
  MAX_DESCRIPTORS = 1048576,
};

static int64_t linux_error(uint32_t error) {
  switch (error) {
  case 0:
    return 0;
  case AGAIN:
    return -11;
  case BADF:
    return -9;
  case EXIST:
    return -17;
  case FAULT:
    return -L_EFAULT;
  case INVAL:
    return -L_EINVAL;
  case INTERRUPTED:
    return -4;
  case ISDIR:
    return -21;
  case LOOP:
    return -L_ELOOP;
  case NOENT:
    return -2;
  case NOTDIR:
    return -20;
  case NOTEMPTY:
    return -39;
  case NOTSUP:
    return -95;
  case NXIO:
    return -6;
  case OVERFLOW:
    return -75;
  case ROFS:
    return -30;
  case SPIPE:
    return -29;
  case XDEV:
    return -18;
  case NOTCAPABLE:
    return -L_EACCES;
  default:
    __builtin_trap();
  }
}

static bool guest_range(uint32_t address, uint64_t size) {
  uint64_t limit = (uint64_t)guest_size() << 16;
  return address <= limit && size <= limit - address;
}

static int64_t put_guest(uint32_t pointer, uint64_t value, uint32_t width) {
  if (!guest_range(pointer, width))
    return -L_EFAULT;
  uint8_t bytes[8];
  put_le(bytes, value, width);
  guest_write(pointer, bytes, width);
  return 0;
}

static const uint8_t environment_path[] = "/.flatware-env";
static bool environment_available;
static int32_t environment_fd = -1;

static bool is_environment(const Bytes *path) {
  return environment_available &&
         bytes_equal(path, environment_path, sizeof(environment_path) - 1);
}

static int64_t open_environment(void) {
  bool nul_separated = false;
  for (size_t i = 0; i < state.environment_count; ++i) {
    Bytes value = state.environment[i];
    for (size_t j = 0; j < value.len; ++j) {
      if (!value.data[j])
        return -L_EINVAL;
      nul_separated |= value.data[j] == '\n';
    }
  }
  Bytes bytes = {0};
  if (nul_separated)
    bytes_resize(&bytes, 1);
  for (size_t i = 0; i < state.environment_count; ++i) {
    Bytes value = state.environment[i];
    size_t start = bytes.len;
    if (value.len >= SIZE_MAX - start) {
      free(bytes.data);
      return -L_ENOMEM;
    }
    bytes_resize(&bytes, start + value.len + 1);
    memcpy(bytes.data + start, value.data, value.len);
    bytes.data[bytes.len - 1] = nul_separated ? 0 : '\n';
  }
  Filesystem *fs = &state.fs;
  size_t node = fs->count++;
  fs->nodes = reserve(fs->nodes, &fs->cap, fs->count, sizeof(Node));
  fs->nodes[node] = (Node){.bytes = bytes,
                           .stat = {.filetype = 4, .mode = SYNTHETIC_MODE,
                                    .nlink = 1, .ino = node + 1},
                           .loaded = NODE_ALL,
                           .changed = NODE_ALL,
                           .parent = NONE,
                           .input_index = NONE};
  Descriptor descriptor = {.node = node,
                           .rights = READ | SEEK,
                           .active = true,
                           .close_on_exec = true};
  uint32_t fd;
  uint32_t error = fs_add_descriptor(fs, descriptor, 0, &fd);
  if (error)
    return linux_error(error);
  if (fs->inode)
    fs->nodes[node].inode = fs_inode(fs, node);
  environment_fd = fd;
  return fd;
}

static int64_t guest_path(uint32_t address, Bytes *path) {
  enum { PATH_CAPACITY = 4096 };
  for (size_t length = 0; length < PATH_CAPACITY; ++length) {
    if (length > UINT32_MAX - address || !guest_range(address + length, 1))
      return -L_EFAULT;
    uint8_t byte;
    guest_read(address + length, &byte, 1);
    if (!byte) {
      path->len = length;
      return 0;
    }
    path->data[length] = byte;
  }
  return -L_ENAMETOOLONG;
}

static int64_t guest_fs_path(uint32_t address, Bytes *path) {
  int64_t error = guest_path(address, path);
  if (error)
    return error;
  if (path->len && path->data[0] == '/') {
    size_t length = 1;
    for (size_t i = 1; i < path->len; ++i) {
      uint8_t byte = path->data[i];
      if (byte != '/' || path->data[length - 1] != '/')
        path->data[length++] = byte;
    }
    path->len = length;
  }
  return 0;
}

static uint32_t mount_path(int32_t fd, PathBase *base, Bytes *path) {
  bool absolute = path->len && path->data[0] == '/';
  if (!absolute && fd != AT_FDCWD) {
    if (fd < 0)
      return BADF;
    *base = (uint32_t)fd;
    return 0;
  }
  if (!absolute && state.fs.cwd.active) {
    *base = PATH_CWD;
    return 0;
  }
  size_t best = 0, selected = NONE, unnamed = NONE;
  for (size_t index = 3; index < state.fs.roots.len; ++index) {
    if (!state.fs.mounts[index].active)
      continue;
    const Bytes *name = &state.fs.nodes[state.fs.roots.data[index]].name;
    if (bytes_equal(name, (const uint8_t *)".", 1)) {
      if (!absolute) {
        *base = mount_base(index);
        return 0;
      }
      unnamed = index;
    }
    if (!name->len || name->data[0] != '/' || name->len < best)
      continue;
    if (name->len == 1) {
      if (selected == NONE) {
        selected = index;
        best = absolute ? 1 : 0;
      }
      continue;
    }
    if (absolute && name->len <= path->len &&
        bytes_equal(name, path->data, name->len) &&
        (name->len == path->len || path->data[name->len] == '/')) {
      selected = index;
      best = name->len;
    }
  }
  if (selected == NONE && unnamed != NONE) {
    selected = unnamed;
    best = 1;
  }
  if (selected == NONE)
    return NOENT;
  *base = mount_base(selected);
  while (best < path->len && path->data[best] == '/')
    ++best;
  path->data += best;
  path->len -= best;
  if (!path->len)
    *path = (Bytes){.data = (uint8_t *)".", .len = 1};
  return 0;
}

static int64_t path_at(int32_t fd, PathBase *base, uint32_t address,
                       Bytes *path) {
  int64_t error = guest_fs_path(address, path);
  if (error)
    return error;
  if (!path->len)
    return -2;
  return linux_error(mount_path(fd, base, path));
}

static int64_t io(uint32_t fd, uint32_t address, uint32_t length, bool write,
                  bool positioned, uint64_t offset) {
  if (!guest_range(address, length))
    return -L_EFAULT;
  Bytes bytes;
  uint32_t error =
      write ? fs_write(&state.fs, fd, length, positioned, offset, state.time,
                       &bytes)
            : fs_read(&state.fs, fd, length, positioned, offset, &bytes);
  if (error)
    return linux_error(error);
  if (bytes.data && bytes.len) {
    Node *node = &state.fs.nodes[state.fs.descriptors[fd].node];
    if (node->pipe_id) {
      if (write && node->pipe_clock < state.clock_read)
        node->pipe_clock = state.clock_read;
      if (!write && state.clock_read < node->pipe_clock)
        state.clock_read = node->pipe_clock;
    }
    if (write)
      guest_read(address, bytes.data, bytes.len);
    else
      guest_write(address, bytes.data, bytes.len);
  }
  if (bytes.cap)
    free(bytes.data);
  return bytes.len;
}

static int64_t vector_io(uint32_t fd, uint32_t address, uint32_t count,
                         bool write) {
  if (count > 1024)
    return -L_EINVAL;
  if (!guest_range(address, (uint64_t)count * 8))
    return -L_EFAULT;
  Bytes vectors = bytes_allocate(count * 8);
  guest_read(address, vectors.data, vectors.len);
  int64_t total = 0;
  for (uint32_t i = 0; i < count; ++i) {
    const uint8_t *vector = vectors.data + i * 8;
    uint32_t length = load_le(vector + 4, 4);
    int64_t n = io(fd, load_le(vector, 4), length, write, false, 0);
    if (n < 0) {
      if (!total)
        total = n;
      break;
    }
    total += n;
    if (n != length)
      break;
  }
  free(vectors.data);
  return total;
}

SYS(read)(uint32_t fd, uint32_t address, uint32_t length) {
  return io(fd, address, length, false, false, 0);
}
SYS(write)(uint32_t fd, uint32_t address, uint32_t length) {
  int64_t result = io(fd, address, length, true, false, 0);
  flush_log();
  return result;
}
SYS(pread64)(uint32_t fd, uint32_t address, uint32_t length, int64_t offset) {
  return offset < 0 ? -L_EINVAL : io(fd, address, length, false, true, offset);
}
SYS(pwrite64)(uint32_t fd, uint32_t address, uint32_t length, int64_t offset) {
  if (offset < 0)
    return -L_EINVAL;
  int64_t result = io(fd, address, length, true, true, offset);
  flush_log();
  return result;
}
SYS(readv)(uint32_t fd, uint32_t address, uint32_t count) {
  return vector_io(fd, address, count, false);
}
SYS(writev)(uint32_t fd, uint32_t address, uint32_t count) {
  int64_t result = vector_io(fd, address, count, true);
  flush_log();
  return result;
}
SYS(lseek)(uint32_t fd, int64_t offset, uint32_t whence) {
  if (whence > 4)
    return -L_EINVAL;
  uint64_t position;
  uint32_t error = fs_seek(&state.fs, fd, offset, whence, &position);
  return error ? linux_error(error) : (int64_t)position;
}
SYS(close)(uint32_t fd) {
  Descriptor *descriptor;
  uint32_t error = fs_descriptor(&state.fs, fd, 0, &descriptor);
  if (error)
    return -9;
  fs_close_descriptor(&state.fs, fd);
  flatware_release_pipe(descriptor->node);
  if (fd == (uint32_t)environment_fd) {
    environment_available = false;
    environment_fd = -1;
  }
  return 0;
}
SYS(openat)(int32_t base, uint32_t address, uint32_t flags, uint32_t mode) {
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = guest_fs_path(address, &path);
  if (error)
    return error;
  if (is_environment(&path))
    return (flags & 3) || environment_fd >= 0 ? -L_EACCES : open_environment();
  if (!path.len)
    return -2;
  PathBase directory;
  uint32_t mount_error = mount_path(base, &directory, &path);
  if (mount_error)
    return linux_error(mount_error);
  enum {
    CREATE = 0100,
    EXCLUSIVE = 0200,
    TRUNCATE = 01000,
    APPEND = 02000,
    NONBLOCK = 04000,
    DIRECTORY = 0200000
  };
  if ((flags & 3) == 3 || (flags & 020000000))
    return -L_EINVAL;
  uint32_t oflags = ((flags & CREATE) ? 1 : 0) | ((flags & DIRECTORY) ? 2 : 0) |
                    ((flags & EXCLUSIVE) ? 4 : 0) |
                    ((flags & TRUNCATE) ? 8 : 0);
  uint64_t rights = (FILE_RIGHTS | DIRECTORY_RIGHTS) & ~(READ | WRITE);
  if ((flags & 3) != 1)
    rights |= READ;
  if ((flags & 3) != 0)
    rights |= WRITE;
  uint32_t fdflags = ((flags & APPEND) ? 1 : 0) | ((flags & NONBLOCK) ? 4 : 0);
  uint32_t fd;
  uint32_t status =
      fs_open(&state.fs, directory, &path, !(flags & 0400000), oflags, rights,
              FILE_RIGHTS | DIRECTORY_RIGHTS, fdflags, mode & ~state.umask,
              state.time, &fd);
  if (status)
    return linux_error(status);
  state.fs.descriptors[fd].close_on_exec = (flags & 02000000) != 0;
  return fd;
}
SYS(open)(uint32_t address, uint32_t flags, uint32_t mode) {
  return wali_openat(AT_FDCWD, address, flags, mode);
}

static int64_t stat_node(size_t node, uint32_t output) {
  if (!guest_range(output, 144))
    return -L_EFAULT;
  bool stream = state.fs.nodes[node].stream;
  if (!stream)
    fs_load(&state.fs, node, NODE_STAT);
  bool directory = state.fs.nodes[node].stat.filetype == 3;
  if (directory && state.fs.observe_path)
    state.fs.observe_path(&state.fs, node, NULL, PATH_STAT);
  uint64_t size = stream || directory ? 0 : fs_stat_size(&state.fs, node);
  uint64_t rdev;
  if (!fs_rdev(&state.fs, node, &rdev))
    return -L_EINVAL;
  Node *target = &state.fs.nodes[node];
  Stat device = {.filetype = 2, .mode = SYNTHETIC_MODE, .nlink = 1};
  const Stat *s = stream ? &device : &target->stat;
  const uint32_t modes[] = {0,       0060000, 0020000, 0040000,
                            0100000, 0140000, 0140000, 0120000};
  uint32_t mode =
      s->filetype < sizeof(modes) / sizeof(*modes) ? modes[s->filetype] : 0;
  if (target->pipe_id) {
    target->pipe_observed |= target->pipe_shared;
    mode = 0010000;
  }
  uint64_t ino = fs_inode(&state.fs, node);
  uint64_t dev = s->dev;
  if (state.fs.inode && !stream && !target->pipe_id &&
      (target->parent != NONE || target->input_index != NONE ||
       target->detached_identity)) {
    enum { LOWER = 1, UPPER, DIRECTORY, DEVICES_PER_MOUNT = 3 };
    require(target->mount >= 3 &&
            target->mount - 3 < ((1 << 20) - 1) / DEVICES_PER_MOUNT);
    unsigned layer = directory ? DIRECTORY : (ino & LOWER_INODE) ? LOWER : UPPER;
    size_t minor = (target->mount - 3) * DEVICES_PER_MOUNT + layer;
    dev = (minor & 0xff) | ((uint64_t)(minor & ~0xffu) << 12);
  }
  uint8_t bytes[144] = {0};
  put_le(bytes, dev, 8);
  put_le(bytes + 8, ino, 8);
  put_le(bytes + 16, s->nlink, 8);
  put_le(bytes + 24, mode | (target->pipe_id ? SYNTHETIC_MODE : s->mode), 4);
  put_le(bytes + 40, rdev, 8);
  put_le(bytes + 48, size, 8);
  put_le(bytes + 56, 4096, 8);
  put_le(bytes + 64, size / 512 + (size % 512 != 0), 8);
  uint64_t times[] = {s->atim, s->mtim, s->ctim};
  for (size_t i = 0; i < 3; ++i) {
    put_le(bytes + 72 + i * 16, times[i] / 1000000000, 8);
    put_le(bytes + 80 + i * 16, times[i] % 1000000000, 8);
  }
  guest_write(output, bytes, sizeof(bytes));
  return 0;
}
static int64_t stat_fd(uint32_t fd, uint32_t output) {
  Descriptor *descriptor;
  uint32_t error = fs_descriptor(&state.fs, fd, 0, &descriptor);
  return error ? linux_error(error) : stat_node(descriptor->node, output);
}
SYS(fstat)(uint32_t fd, uint32_t output) {
  state.fs.observing_metadata = true;
  int64_t result = stat_fd(fd, output);
  state.fs.observing_metadata = false;
  return result;
}

static int64_t stat_at(int32_t base, uint32_t address, uint32_t output,
                       uint32_t flags) {
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = guest_fs_path(address, &path);
  if (error)
    return error;
  if (!path.len)
    return (flags & 0x1000) ? stat_fd(base, output) : -2;
  size_t node;
  PathBase directory;
  uint32_t status = mount_path(base, &directory, &path);
  if (!status)
    status = fs_resolve(&state.fs, directory, &path, !(flags & 0x100), &node);
  return status ? linux_error(status) : stat_node(node, output);
}
SYS(newfstatat)(int32_t base, uint32_t address, uint32_t output,
                uint32_t flags) {
  state.fs.observing_metadata = true;
  int64_t result = stat_at(base, address, output, flags);
  state.fs.observing_metadata = false;
  return result;
}

SYS(stat)(uint32_t address, uint32_t output) {
  return wali_newfstatat(AT_FDCWD, address, output, 0);
}
SYS(lstat)(uint32_t address, uint32_t output) {
  return wali_newfstatat(AT_FDCWD, address, output, 0x100);
}
static int64_t chmod_node(size_t node, uint32_t mode) {
  const Node *target = &state.fs.nodes[node];
  if (target->stream || target->pipe_id)
    return (mode & MODE_MASK) == SYNTHETIC_MODE ? 0 : -L_ENOSYS;
  return linux_error(fs_set_mode(&state.fs, node, mode, state.time));
}

SYS(fchmodat)(int32_t base, uint32_t address, uint32_t mode, uint32_t flags) {
  if (flags)
    return -L_ENOSYS;
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  PathBase directory;
  int64_t error = path_at(base, &directory, address, &path);
  if (error)
    return error;
  size_t node;
  uint32_t status = fs_resolve(&state.fs, directory, &path, true, &node);
  if (status)
    return linux_error(status);
  return chmod_node(node, mode);
}

SYS(chmod)(uint32_t address, uint32_t mode) {
  return wali_fchmodat(AT_FDCWD, address, mode, 0);
}

SYS(fchmod)(uint32_t fd, uint32_t mode) {
  Descriptor *descriptor;
  uint32_t status = fs_descriptor(&state.fs, fd, 0, &descriptor);
  if (status)
    return linux_error(status);
  return chmod_node(descriptor->node, mode);
}

SYS(readlinkat)(int32_t base, uint32_t address, uint32_t output,
                uint32_t length) {
  if (!length)
    return -L_EINVAL;
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  PathBase directory;
  int64_t error = path_at(base, &directory, address, &path);
  if (error)
    return error;
  if (!guest_range(output, length))
    return -L_EFAULT;
  Bytes target;
  uint32_t status = fs_readlink(&state.fs, directory, &path, length, &target);
  if (status)
    return linux_error(status);
  if (target.len)
    guest_write(output, target.data, target.len);
  size_t count = target.len;
  free(target.data);
  return count;
}
SYS(readlink)(uint32_t address, uint32_t output, uint32_t length) {
  return wali_readlinkat(AT_FDCWD, address, output, length);
}

SYS(symlinkat)(uint32_t target_address, int32_t base, uint32_t address) {
  uint8_t target_storage[4096], path_storage[4096];
  Bytes target = {.data = target_storage}, path = {.data = path_storage};
  PathBase directory;
  int64_t error = guest_fs_path(target_address, &target);
  if (!error)
    error = path_at(base, &directory, address, &path);
  return error ? error
               : linux_error(fs_symlink(&state.fs, &target, directory, &path,
                                        state.time));
}

SYS(symlink)(uint32_t target, uint32_t address) {
  return wali_symlinkat(target, AT_FDCWD, address);
}

SYS(faccessat2)(int32_t base, uint32_t address, uint32_t mode, uint32_t flags) {
  if (mode & ~7u || flags & ~(0x100u | 0x200u | 0x1000u))
    return -L_EINVAL;
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = guest_fs_path(address, &path);
  if (error)
    return error;
  if (is_environment(&path))
    return mode & 3 ? -L_EACCES : 0;
  size_t node;
  if (!path.len) {
    if (!(flags & 0x1000u))
      return -2;
    Descriptor *descriptor;
    uint32_t status = fs_descriptor(&state.fs, base, 0, &descriptor);
    if (status)
      return linux_error(status);
    node = descriptor->node;
  } else {
    PathBase directory;
    uint32_t status = mount_path(base, &directory, &path);
    if (!status)
      status = fs_resolve(&state.fs, directory, &path, !(flags & 0x100), &node);
    if (status)
      return linux_error(status);
  }
  if (mode & 1) {
    fs_load(&state.fs, node, NODE_STAT);
    const Stat *stat = &state.fs.nodes[node].stat;
    if (stat->filetype == 4 && !(stat->mode & 0111))
      return -L_EACCES;
  }
  return (mode & 2) && state.fs.nodes[node].read_only &&
                 !fs_device(&state.fs, node)
             ? linux_error(ROFS)
             : 0;
}
SYS(faccessat)(int32_t base, uint32_t address, uint32_t mode, uint32_t flags) {
  return wali_faccessat2(base, address, mode, flags);
}
SYS(access)(uint32_t address, uint32_t mode) {
  return wali_faccessat2(AT_FDCWD, address, mode, 0);
}

WALI(__init) int32_t wali_init(void) { return 0; }
WALI(__deinit) int32_t wali_deinit(void) { return 0; }
WALI(__get_init_envfile)
int32_t wali_get_init_envfile(uint32_t address, uint32_t length) {
  if (!state.environment_count || length < sizeof(environment_path) ||
      !guest_range(address, sizeof(environment_path)))
    return 0;
  guest_write(address, environment_path, sizeof(environment_path));
  environment_available = true;
  return 1;
}
WALI(__cl_get_argc) int32_t wali_get_argc(void) {
  return state.argument_count > INT32_MAX ? -1 : (int32_t)state.argument_count;
}
WALI(__cl_get_argv_len) int32_t wali_get_argv_len(uint32_t index) {
  if (index >= state.argument_count || state.arguments[index].len > INT32_MAX)
    return -1;
  return state.arguments[index].len;
}
WALI(__cl_copy_argv) int32_t wali_copy_argv(uint32_t output, uint32_t index) {
  int32_t length = wali_get_argv_len(index);
  if (length < 0 || !guest_range(output, (uint64_t)length + 1))
    return -1;
  guest_write(output, state.arguments[index].data, length);
  return put_guest(output + length, 0, 1);
}
WALI(__proc_exit) void wali_proc_exit(uint32_t status) {
  state.exit_status = status;
  guest_exit();
}
SYS(exit)(uint32_t status) {
  wali_proc_exit(status);
  __builtin_unreachable();
}
SYS(exit_group)(uint32_t status) {
  return wali_exit(status);
}
SYS(getpid)(void) {
  return flatware_pid();
}
SYS(gettid)(void) {
  return flatware_pid();
}
SYS(getpgrp)(void) {
  return flatware_getpgid(0);
}
SYS(getpgid)(int32_t pid) {
  return flatware_getpgid(pid);
}
SYS(setpgid)(int32_t pid, int32_t pgid) {
  return flatware_setpgid(pid, pgid);
}
SYS(getuid)(void) {
  return 0;
}
SYS(geteuid)(void) {
  return 0;
}
SYS(getgid)(void) {
  return 0;
}
SYS(getegid)(void) {
  return 0;
}
SYS(sched_yield)(void) {
  flatware_yield();
  return 0;
}
SYS(setuid)(uint32_t uid) {
  return uid ? -L_ENOSYS : 0;
}
SYS(setgid)(uint32_t gid) {
  return gid ? -L_ENOSYS : 0;
}
SYS(set_tid_address)(uint32_t address) {
  (void)address;
  return flatware_pid();
}
SYS(ioctl)(uint32_t fd, uint32_t request, uint32_t argument) {
  enum { FIONBIO = 0x5421, FIONCLEX = 0x5450, FIOCLEX = 0x5451 };
  Descriptor *descriptor;
  uint32_t error = fs_descriptor(&state.fs, fd, 0, &descriptor);
  if (error)
    return linux_error(error);
  switch (request) {
  case FIONBIO: {
    uint8_t value[4];
    if (!guest_range(argument, sizeof(value)))
      return -L_EFAULT;
    guest_read(argument, value, sizeof(value));
    OpenFile *file = fs_open_file(&state.fs, descriptor->file);
    uint16_t flags = load_le(value, sizeof(value)) ? file->flags | 4
                                                  : file->flags & ~4u;
    fs_update_open_file(&state.fs, descriptor->file, file->offset, flags);
    return 0;
  }
  case FIONCLEX:
  case FIOCLEX:
    descriptor->close_on_exec = request == FIOCLEX;
    return 0;
  default:
    return -L_ENOTTY;
  }
}
SYS(brk)(uint32_t address) {
  (void)address;
  return 0;
}
enum { MAPPING_PAGE = 4096, PAGES_PER_GROW = 16 };
static uint32_t mapping_base;
static Bytes mapping_pages;

static uint32_t pages_for(uint32_t length) {
  return (length >> 12) + ((length & (MAPPING_PAGE - 1)) != 0);
}

static int64_t map_pages(uint32_t count) {
  uint32_t available = 0, index = 0;
  for (; index < mapping_pages.len && available < count; ++index)
    available = mapping_pages.data[index] ? 0 : available + 1;
  if (available < count) {
    uint32_t pages = (count - available + PAGES_PER_GROW - 1) / PAGES_PER_GROW;
    int32_t first = guest_grow(pages);
    if (first < 0)
      return -L_ENOMEM;
    if (!mapping_pages.len)
      mapping_base = (uint32_t)first * PAGES_PER_GROW;
    if (mapping_base + mapping_pages.len != (uint32_t)first * PAGES_PER_GROW)
      return -L_ENOMEM;
    bytes_resize(&mapping_pages, mapping_pages.len + pages * PAGES_PER_GROW);
    index += count - available;
  }
  uint32_t start = index - count;
  memset(mapping_pages.data + start, 1, count);
  static const uint8_t zero[MAPPING_PAGE] = {0};
  uint32_t address = (mapping_base + start) * MAPPING_PAGE;
  for (uint32_t i = 0; i < count; ++i)
    guest_write(address + i * MAPPING_PAGE, zero, MAPPING_PAGE);
  return address;
}

SYS(mmap)(uint32_t address, uint32_t length, uint32_t prot, uint32_t flags,
          uint32_t fd, int64_t offset) {
  enum { PRIVATE = 2, FIXED = 16, ANONYMOUS = 32 };
  if (!length || offset < 0 || (prot & ~3u) || (flags & 3) != PRIVATE ||
      (flags & FIXED))
    return -L_EINVAL;
  (void)address;
  if (!(flags & ANONYMOUS)) {
    Descriptor *descriptor;
    uint32_t error =
        fs_observe_descriptor(&state.fs, fd, READ | SEEK, &descriptor);
    if (error)
      return linux_error(error);
    if (node_character_device(&state.fs.nodes[descriptor->node]))
      return -L_ENODEV;
    error = node_file(&state.fs.nodes[descriptor->node]);
    if (error)
      return linux_error(error);
  }
  int64_t pointer = map_pages(pages_for(length));
  if (pointer >= 0 && !(flags & ANONYMOUS)) {
    int64_t n = io(fd, pointer, length, false, true, offset);
    if (n < 0)
      return n;
  }
  return pointer;
}

static bool mapped_range(uint32_t address, uint32_t length, uint32_t *index) {
  if (!length || address % MAPPING_PAGE ||
      address / MAPPING_PAGE < mapping_base)
    return false;
  *index = address / MAPPING_PAGE - mapping_base;
  return *index <= mapping_pages.len &&
         pages_for(length) <= mapping_pages.len - *index;
}

SYS(munmap)(uint32_t address, uint32_t length) {
  uint32_t index;
  if (!mapped_range(address, length, &index))
    return -L_EINVAL;
  memset(mapping_pages.data + index, 0, pages_for(length));
  return 0;
}

SYS(mprotect)(uint32_t address, uint32_t length, uint32_t prot) {
  uint32_t index;
  if (prot != 3 || !mapped_range(address, length, &index))
    return -L_EINVAL;
  for (uint32_t i = 0; i < pages_for(length); ++i)
    if (!mapping_pages.data[index + i])
      return -L_ENOMEM;
  return 0;
}

SYS(mremap)(uint32_t address, uint32_t old_size, uint32_t new_size,
            uint32_t flags, uint32_t new_address) {
  (void)address;
  (void)old_size;
  (void)new_size;
  (void)flags;
  (void)new_address;
  return -L_ENOSYS;
}

static int64_t read_directory(uint32_t fd, uint32_t output, uint32_t length) {
  if (!guest_range(output, length))
    return -L_EFAULT;
  Descriptor *descriptor;
  uint32_t error = fs_observe_descriptor(&state.fs, fd, RIGHT(14), &descriptor);
  if (error)
    return linux_error(error);
  size_t node = descriptor->node;
  error = node_directory(&state.fs.nodes[node]);
  if (error)
    return linux_error(error);
  OpenFile *file = fs_observe_file(&state.fs, descriptor->file);
  state.fs.observing_metadata = !file->inherited;
  fs_load(&state.fs, node, NODE_CONTENT);
  const Indices *children = &state.fs.nodes[node].children;
  uint32_t used = 0;
  while (file->offset < children->len) {
    size_t index = children->data[file->offset];
    if (index == NONE) {
      fs_update_open_file(&state.fs, descriptor->file, file->offset + 1,
                          file->flags);
      continue;
    }
    fs_load(&state.fs, index, NODE_NAME | NODE_STAT);
    const Node *child = &state.fs.nodes[index];
    uint64_t size = ((uint64_t)child->name.len + 20 + 7) & ~UINT64_C(7);
    if (size > UINT16_MAX)
      return used ? (int64_t)used : -L_ENAMETOOLONG;
    if (size > length - used)
      return used ? (int64_t)used : -L_EINVAL;
    uint8_t header[19] = {0}, padding[8] = {0};
    static const uint8_t types[] = {0, 6, 2, 4, 8, 10, 12, 10};
    put_le(header, fs_inode(&state.fs, index), 8);
    fs_update_open_file(&state.fs, descriptor->file, file->offset + 1,
                        file->flags);
    put_le(header + 8, file->offset, 8);
    put_le(header + 16, size, 2);
    if (child->stat.filetype < sizeof(types))
      header[18] = types[child->stat.filetype];
    guest_write(output + used, header, sizeof(header));
    guest_write(output + used + sizeof(header), child->name.data,
                child->name.len);
    guest_write(output + used + sizeof(header) + child->name.len, padding,
                size - sizeof(header) - child->name.len);
    used += size;
  }
  return used;
}

SYS(getdents64)(uint32_t fd, uint32_t output, uint32_t length) {
  int64_t result = read_directory(fd, output, length);
  state.fs.observing_metadata = false;
  return result;
}

SYS(ftruncate)(uint32_t fd, int64_t size) {
  if (size < 0)
    return -L_EINVAL;
  Descriptor *descriptor;
  uint32_t error =
      fs_observe_descriptor(&state.fs, fd, WRITE | RIGHT(22), &descriptor);
  if (error)
    return linux_error(error);
  if (node_character_device(&state.fs.nodes[descriptor->node]))
    return -L_EINVAL;
  error = node_file(&state.fs.nodes[descriptor->node]);
  if (error)
    return linux_error(error);
  return linux_error(fs_resize(&state.fs, descriptor->node, size, state.time));
}

SYS(fsync)(uint32_t fd) {
  Descriptor *descriptor;
  uint32_t error = fs_observe_descriptor(&state.fs, fd, 0, &descriptor);
  if (error)
    return linux_error(error);
  const Node *node = &state.fs.nodes[descriptor->node];
  if (node->stream || (node_file(node) && node_directory(node)))
    return -L_EINVAL;
  return 0;
}

SYS(fdatasync)(uint32_t fd) {
  return wali_fsync(fd);
}
SYS(sync)(void) {
  return 0;
}

SYS(mkdirat)(int32_t base, uint32_t address, uint32_t mode) {
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  PathBase directory;
  int64_t error = path_at(base, &directory, address, &path);
  return error ? error
               : linux_error(fs_mkdir(&state.fs, directory, &path,
                                      mode & 01777 & ~state.umask, state.time));
}
SYS(mkdir)(uint32_t address, uint32_t mode) {
  return wali_mkdirat(AT_FDCWD, address, mode);
}
SYS(unlinkat)(int32_t base, uint32_t address, uint32_t flags) {
  if (flags & ~0x200u)
    return -L_EINVAL;
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  PathBase directory;
  int64_t error = path_at(base, &directory, address, &path);
  return error ? error
               : linux_error(
                     fs_unlink(&state.fs, directory, &path, flags != 0, state.time));
}
SYS(unlink)(uint32_t address) {
  return wali_unlinkat(AT_FDCWD, address, 0);
}
SYS(rmdir)(uint32_t address) {
  return wali_unlinkat(AT_FDCWD, address, 0x200);
}

SYS(renameat2)(int32_t old_base, uint32_t old_address, int32_t new_base,
               uint32_t new_address, uint32_t flags) {
  if (flags)
    return -L_EINVAL;
  uint8_t old_storage[4096], new_storage[4096];
  Bytes old_path = {.data = old_storage}, new_path = {.data = new_storage};
  PathBase old_directory, new_directory;
  int64_t error = path_at(old_base, &old_directory, old_address, &old_path);
  if (!error)
    error = path_at(new_base, &new_directory, new_address, &new_path);
  return error ? error
               : linux_error(fs_rename(&state.fs, old_directory, &old_path,
                                        new_directory, &new_path, state.time));
}

SYS(rename)(uint32_t old_address, uint32_t new_address) {
  return wali_renameat2(AT_FDCWD, old_address, AT_FDCWD, new_address, 0);
}

SYS(utimensat)(int32_t fd, uint32_t address, uint32_t times, uint32_t flags) {
  enum { NOFOLLOW = 0x100, EMPTY_PATH = 0x1000 };
  if (flags & ~(NOFOLLOW | EMPTY_PATH))
    return -L_EINVAL;
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = address ? guest_fs_path(address, &path) : 0;
  if (error)
    return error;
  size_t node;
  Descriptor *descriptor;
  uint32_t status;
  if (path.len) {
    PathBase base;
    status = mount_path(fd, &base, &path);
    if (!status)
      status = fs_path_descriptor(&state.fs, base, RIGHT(20), &descriptor);
    if (!status)
      status = fs_resolve(&state.fs, base, &path, !(flags & NOFOLLOW), &node);
    if (status)
      return linux_error(status);
  } else {
    if (address && !(flags & EMPTY_PATH))
      return linux_error(NOENT);
    status = fs_observe_descriptor(&state.fs, fd, RIGHT(23), &descriptor);
    if (status)
      return linux_error(status);
    node = descriptor->node;
  }

  uint64_t timestamps[2] = {0};
  uint32_t updates = SET_ATIME_NOW | SET_MTIME_NOW;
  if (times) {
    uint8_t pairs[32];
    if (!guest_range(times, sizeof(pairs)))
      return -L_EFAULT;
    guest_read(times, pairs, sizeof(pairs));
    updates = 0;
    for (size_t i = 0; i < 2; ++i) {
      uint64_t seconds = load_le(pairs + i * 16, 8);
      uint64_t nanoseconds = load_le(pairs + i * 16 + 8, 8);
      if (nanoseconds == 0x3ffffffe)
        continue;
      if (nanoseconds == 0x3fffffff) {
        updates |= SET_ATIME_NOW << (2 * i);
      } else {
        if (nanoseconds >= 1000000000)
          return -L_EINVAL;
        if (seconds > (UINT64_MAX - nanoseconds) / 1000000000)
          return linux_error(OVERFLOW);
        timestamps[i] = seconds * 1000000000 + nanoseconds;
        updates |= SET_ATIME << (2 * i);
      }
    }
  }
  return updates ? linux_error(fs_set_times(&state.fs, node, timestamps[0],
                                            timestamps[1], updates, state.time))
                 : 0;
}

static int64_t write_timespec(uint32_t output, uint64_t nanoseconds) {
  if (!guest_range(output, 16))
    return -L_EFAULT;
  put_guest(output, nanoseconds / 1000000000, 8);
  return put_guest(output + 8, nanoseconds % 1000000000, 8);
}
static int64_t read_timespec(uint32_t address, uint64_t *value) {
  uint8_t bytes[16];
  if (!guest_range(address, sizeof(bytes)))
    return -L_EFAULT;
  guest_read(address, bytes, sizeof(bytes));
  uint64_t seconds = load_le(bytes, 8), nanos = load_le(bytes + 8, 8);
  if (seconds > INT64_MAX || nanos >= 1000000000)
    return -L_EINVAL;
  if (seconds > (UINT64_MAX - nanos) / 1000000000)
    return linux_error(OVERFLOW);
  *value = seconds * 1000000000 + nanos;
  return 0;
}

static uint64_t clock_now(void) {
  return state.clock_read > state.time ? state.clock_read : state.time;
}

static bool tick_clock(uint64_t *sample) {
  uint64_t now = clock_now();
  if (now == UINT64_MAX)
    return false;
  *sample = state.clock_read = now + 1;
  return true;
}

SYS(clock_nanosleep)(int32_t clock, uint32_t flags, uint32_t request,
                     uint32_t remaining) {
  if ((clock != 0 && clock != 1) || flags > 1)
    return -L_EINVAL;
  uint64_t deadline;
  int64_t error = read_timespec(request, &deadline);
  if (error)
    return error;
  if (!flags) {
    if (deadline > UINT64_MAX - state.time)
      return linux_error(OVERFLOW);
    deadline += state.time;
  }
  if (deadline <= (flags ? clock_now() : state.time))
    return 0;
  flatware_poll_wait(NULL, 0, &deadline);
  uint64_t wake_time = state.time;
  if (wali_deliver_sigchld() != NO_SIGNAL && wake_time < deadline) {
    if (!flags && remaining) {
      error = write_timespec(remaining, deadline - wake_time);
      if (error)
        return error;
    }
    return linux_error(INTERRUPTED);
  }
  return 0;
}

SYS(nanosleep)(uint32_t request, uint32_t remaining) {
  return wali_clock_nanosleep(0, 0, request, remaining);
}
SYS(clock_gettime)(int32_t clock, uint32_t output) {
  if (clock < 0 || clock > 3)
    return -L_EINVAL;
  uint64_t sample;
  return tick_clock(&sample) ? write_timespec(output, sample)
                             : linux_error(OVERFLOW);
}
SYS(clock_getres)(int32_t clock, uint32_t output) {
  if (clock < 0 || clock > 3)
    return -L_EINVAL;
  return output ? write_timespec(output, 1) : 0;
}
SYS(getrandom)(uint32_t output, uint32_t length, uint32_t flags) {
  if (!guest_range(output, length))
    return -L_EFAULT;
  if (flags & ~3u)
    return -L_EINVAL;
  uint8_t bytes[1024];
  for (uint32_t start = 0; start < length;) {
    uint32_t count = length - start;
    if (count > sizeof(bytes))
      count = sizeof(bytes);
    mt19937_read(&state.random, bytes, count);
    guest_write(output + start, bytes, count);
    start += count;
  }
  return length;
}

static int64_t duplicate_descriptor(Descriptor descriptor, uint32_t minimum,
                                    bool close_on_exec) {
  if (minimum >= MAX_DESCRIPTORS)
    return -L_EINVAL;
  descriptor.preopen = false;
  descriptor.close_on_exec = close_on_exec;
  uint32_t fd;
  uint32_t error = fs_add_descriptor(&state.fs, descriptor, minimum, &fd);
  return error ? linux_error(error) : (int64_t)fd;
}

SYS(fcntl)(uint32_t fd, uint32_t command, uint64_t flags) {
  Descriptor *descriptor;
  uint32_t error = fs_descriptor(&state.fs, fd, 0, &descriptor);
  if (error)
    return linux_error(error);
  OpenFile *file = fs_open_file(&state.fs, descriptor->file);
  switch (command) {
  case 0:
  case 1030:
    return duplicate_descriptor(*descriptor, (uint32_t)flags, command == 1030);
  case 1:
    return descriptor->close_on_exec;
  case 2:
    descriptor->close_on_exec = (flags & 1) != 0;
    return 0;
  case 3:
    fs_observe_file(&state.fs, descriptor->file);
    return (descriptor->rights & WRITE ? (descriptor->rights & READ ? 2 : 1)
                                       : 0) |
           (file->flags & 1 ? 02000 : 0) | (file->flags & 4 ? 04000 : 0);
  case 4:
    fs_update_open_file(&state.fs, descriptor->file, file->offset,
                        ((flags & 02000) ? 1 : 0) | ((flags & 04000) ? 4 : 0));
    return 0;
  default:
    return -L_ENOSYS;
  }
}

SYS(pipe2)(uint32_t output, uint32_t flags) {
  if (flags & ~(02000000u | 04000u))
    return -L_EINVAL;
  if (!guest_range(output, 8))
    return -L_EFAULT;
  uint32_t fds[2];
  uint32_t error =
      fs_pipe(&state.fs, flags & 02000000u, flags & 04000u ? 4 : 0, fds);
  if (error)
    return linux_error(error);
  put_guest(output, fds[0], 4);
  put_guest(output + 4, fds[1], 4);
  return 0;
}

SYS(pipe)(uint32_t output) {
  return wali_pipe2(output, 0);
}

SYS(gettimeofday)(uint32_t output, uint32_t zone) {
  if ((output && !guest_range(output, 16)) || (zone && !guest_range(zone, 8)))
    return -L_EFAULT;
  uint64_t sample;
  if (!tick_clock(&sample))
    return linux_error(OVERFLOW);
  if (output) {
    put_guest(output, sample / 1000000000, 8);
    put_guest(output + 8, sample / 1000 % 1000000, 8);
  }
  if (zone)
    put_guest(zone, 0, 8);
  return 0;
}

SYS(getppid)(void) {
  return flatware_ppid();
}

SYS(uname)(uint32_t output) {
  static const char identity[6][65] = {
      "Linux", "fix", "0.0.0-flatware", "Flatware", "wasm32", "",
  };
  if (!guest_range(output, sizeof(identity)))
    return -L_EFAULT;
  guest_write(output, identity, sizeof(identity));
  return 0;
}

SYS(getgroups)(uint32_t size, uint32_t output) {
  (void)size;
  (void)output;
  return 0;
}

static uint64_t signal_mask;
static bool pending_sigchld;
static const uint64_t UNMASKABLE_SIGNALS = UINT64_C(1) << 8 | UINT64_C(1) << 18;

#if WALI_PROCESS
enum {
  SIGCHLD = 17,
  SA_NOCLDWAIT = 2,
  SA_SIGINFO = 4,
  SA_ONSTACK = 0x08000000,
  SA_RESTART = 0x10000000,
  SA_NODEFER = 0x40000000,
};
static const uint32_t SA_RESETHAND = UINT32_C(0x80000000);
static const uint64_t SIGCHLD_BIT = UINT64_C(1) << (SIGCHLD - 1);
enum { KERNEL_SIGACTION_SIZE = 20 };
static uint8_t signal_actions[64][KERNEL_SIGACTION_SIZE];

SYS(rt_sigaction)(uint32_t signal, uint32_t action, uint32_t old,
                  uint32_t length) {
  if (length != 8 || !signal || signal > 64 ||
      (action && (signal == 9 || signal == 19)))
    return -L_EINVAL;
  if ((action && !guest_range(action, KERNEL_SIGACTION_SIZE)) ||
      (old && !guest_range(old, KERNEL_SIGACTION_SIZE)))
    return -L_EFAULT;
  uint8_t next[KERNEL_SIGACTION_SIZE];
  uint8_t *current = signal_actions[signal - 1];
  if (action) {
    guest_read(action, next, sizeof(next));
    uint32_t handler = load_le(next, 4), flags = load_le(next + 4, 4);
    if (handler && (signal != SIGCHLD || handler == 1 ||
                    !guest_signal_available() || (flags & (SA_SIGINFO | SA_ONSTACK))))
      return -L_ENOSYS;
    if (signal == SIGCHLD && (flags & SA_NOCLDWAIT))
      return -L_ENOSYS;
  }
  if (old)
    guest_write(old, current, KERNEL_SIGACTION_SIZE);
  if (action)
    memcpy(current, next, sizeof(next));
  wali_deliver_sigchld();
  return 0;
}
#endif

void wali_queue_sigchld(bool pending) { pending_sigchld |= pending; }
void wali_clear_sigchld(void) { pending_sigchld = false; }
bool wali_sigchld_pending(void) { return pending_sigchld; }
uint64_t wali_signal_mask(void) { return signal_mask; }

void wali_start_signals(uint64_t mask, bool pending) {
  signal_mask = mask;
  pending_sigchld = pending;
}

bool wali_sigchld_interested(void) {
#if WALI_PROCESS
  return load_le(signal_actions[SIGCHLD - 1], 4) && !(signal_mask & SIGCHLD_BIT);
#else
  return false;
#endif
}

enum SignalDelivery wali_deliver_sigchld(void) {
#if WALI_PROCESS
  if (!pending_sigchld || (signal_mask & SIGCHLD_BIT))
    return NO_SIGNAL;
  pending_sigchld = false;
  uint8_t *action = signal_actions[SIGCHLD - 1];
  uint32_t handler = load_le(action, 4), flags = load_le(action + 4, 4);
  if (!handler)
    return NO_SIGNAL;
  uint64_t previous = signal_mask;
  signal_mask |= load_le(action + 12, 8);
  if (!(flags & SA_NODEFER))
    signal_mask |= SIGCHLD_BIT;
  signal_mask &= ~UNMASKABLE_SIGNALS;
  if (flags & SA_RESETHAND)
    memset(action, 0, KERNEL_SIGACTION_SIZE);
  guest_signal(handler, SIGCHLD);
  signal_mask = previous;
  return flags & SA_RESTART ? SIGNAL_RESTART : SIGNAL_INTERRUPT;
#else
  return NO_SIGNAL;
#endif
}

SYS(rt_sigprocmask)(uint32_t how, uint32_t set, uint32_t old, uint32_t length) {
  if (length != 8 || (set && how > 2))
    return -L_EINVAL;
  if ((set && !guest_range(set, 8)) || (old && !guest_range(old, 8)))
    return -L_EFAULT;
  uint64_t mask = signal_mask;
  if (set) {
    uint8_t bytes[8];
    guest_read(set, bytes, sizeof(bytes));
    uint64_t bits = load_le(bytes, 8);
    bits &= ~UNMASKABLE_SIGNALS;
    signal_mask = how == 0 ? mask | bits : how == 1 ? mask & ~bits : bits;
  }
  if (old)
    put_guest(old, mask, 8);
  wali_deliver_sigchld();
  return 0;
}

enum {
  POLL_READ = 0x041,
  POLL_WRITE = 0x104,
  POLL_HANGUP = 0x010,
  POLL_INVALID = 0x020,
};

static uint16_t poll_events(int32_t fd, uint16_t events, PipeWatch *watch) {
  if (fd < 0)
    return 0;
  Descriptor *descriptor;
  if (fs_descriptor(&state.fs, fd, 0, &descriptor))
    return POLL_INVALID;
  Node *node = &state.fs.nodes[descriptor->node];
  if (!node->pipe_id)
    return events & (POLL_READ | POLL_WRITE);
  if (descriptor->rights & WRITE)
    return events & POLL_WRITE;
  node->pipe_observed |= node->pipe_shared;
  uint16_t ready = node->pipe_size ? events & POLL_READ : 0;
  bool other_writer = node->pipe_pending;
  bool local_writer = fs_pipe_has_writer(&state.fs, descriptor->node);
  node->pipe_writers_observed |= node->pipe_shared && (!local_writer || !ready);
  if (!other_writer && !local_writer)
    ready |= POLL_HANGUP;
  if (!ready && other_writer)
    *watch = (PipeWatch){.id = node->pipe_id, .read = !!(events & POLL_READ)};
  return ready;
}

static int64_t poll_descriptors(uint32_t fds, uint64_t count, bool infinite,
                                uint64_t timeout) {
  if (count > MAX_DESCRIPTORS)
    return -L_EINVAL;
  if (count && !guest_range(fds, count * 8))
    return -L_EFAULT;
  if (!infinite && timeout > UINT64_MAX - state.time)
    return linux_error(OVERFLOW);
  uint64_t deadline = state.time + timeout;
  PipeWatch *pending = NULL;
  size_t capacity = 0;
  int64_t result = linux_error(AGAIN);
  for (;;) {
    uint32_t ready = 0;
    size_t watches = 0;
    for (uint32_t i = 0; i < count; ++i) {
      uint32_t address = fds + i * 8;
      uint8_t bytes[6], revents[2];
      guest_read(address, bytes, sizeof(bytes));
      PipeWatch watch = {0};
      uint16_t events = poll_events((int32_t)load_le(bytes, 4),
                                    load_le(bytes + 4, 2), &watch);
      if (watch.id && !ready && (infinite || timeout)) {
        pending = reserve(pending, &capacity, watches + 1, sizeof(PipeWatch));
        pending[watches++] = watch;
      }
      put_le(revents, events, sizeof(revents));
      guest_write(address + 6, revents, sizeof(revents));
      ready += events != 0;
    }
    if (ready || (!infinite && state.time >= deadline)) {
      result = ready;
      break;
    }
    if (wali_deliver_sigchld() != NO_SIGNAL) {
      result = linux_error(INTERRUPTED);
      break;
    }
    if (infinite && (flatware_vfork_active() ||
                     (!watches && !flatware_waits_for_sigchld())))
      break;
    flatware_poll_wait(pending, watches, infinite ? NULL : &deadline);
    if (wali_deliver_sigchld() != NO_SIGNAL) {
      result = linux_error(INTERRUPTED);
      break;
    }
  }
  free(pending);
  return result;
}

SYS(poll)(uint32_t fds, uint64_t count, int32_t timeout) {
  return poll_descriptors(fds, count, timeout < 0,
                          timeout < 0 ? 0 : (uint64_t)timeout * 1000000);
}

static int64_t poll_with_signal_mask(uint32_t fds, uint64_t count,
                                     bool infinite, uint64_t duration,
                                     uint32_t mask) {
  if (!mask)
    return poll_descriptors(fds, count, infinite, duration);
  uint8_t bytes[8];
  guest_read(mask, bytes, sizeof(bytes));
  uint64_t previous = signal_mask;
  signal_mask = load_le(bytes, sizeof(bytes)) & ~UNMASKABLE_SIGNALS;
  int64_t result = poll_descriptors(fds, count, infinite, duration);
  signal_mask = previous;
  wali_deliver_sigchld();
  return result;
}

SYS(ppoll)(uint32_t fds, uint64_t count, uint32_t timeout, uint32_t mask,
           uint32_t length) {
  if (mask && length != 8)
    return -L_EINVAL;
  if (mask && !guest_range(mask, length))
    return -L_EFAULT;
  uint64_t duration = 0;
  if (timeout) {
    int64_t error = read_timespec(timeout, &duration);
    if (error)
      return error;
  }
  return poll_with_signal_mask(fds, count, !timeout, duration, mask);
}

SYS(rt_sigsuspend)(uint32_t mask, uint32_t length) {
  if (length != 8)
    return -L_EINVAL;
  if (!mask || !guest_range(mask, length))
    return -L_EFAULT;
  return poll_with_signal_mask(0, 0, true, 0, mask);
}

#define UNUSED __attribute__((unused))
#define U32(name) uint32_t name UNUSED
#define UNSUPPORTED(name, arguments)                                           \
  SYS(name) arguments {                                                        \
    return -L_ENOSYS;                                                          \
  }
UNSUPPORTED(socket, (U32(domain), U32(type), U32(protocol)))
UNSUPPORTED(connect, (U32(fd), U32(address), U32(length)))
UNSUPPORTED(sendmsg, (U32(fd), U32(message), U32(flags)))
#if !WALI_PROCESS
UNSUPPORTED(rt_sigaction, (U32(signal), U32(action), U32(old), U32(length)))
#endif
UNSUPPORTED(tkill, (U32(tid), U32(signal)))
UNSUPPORTED(prlimit64, (U32(pid), U32(resource), U32(limit), U32(old)))
UNSUPPORTED(getrlimit, (U32(resource), U32(limit)))
UNSUPPORTED(setrlimit, (U32(resource), U32(limit)))
UNSUPPORTED(sched_getaffinity, (U32(pid), U32(size), U32(mask)))
UNSUPPORTED(sysinfo, (U32(output)))
UNSUPPORTED(futex, (U32(address), U32(operation), U32(value), U32(timeout),
                    U32(second), U32(third)))
UNSUPPORTED(times, (U32(output)))
UNSUPPORTED(sendfile, (U32(out), U32(in), U32(offset), U32(count)))
UNSUPPORTED(futimesat, (U32(fd), U32(path), U32(times)))
UNSUPPORTED(utimes, (U32(path), U32(times)))
UNSUPPORTED(set_robust_list, (U32(head), U32(length)))
UNSUPPORTED(lchown, (U32(path), U32(uid), U32(gid)))

static uint32_t set_cwd(const Descriptor *directory, size_t node) {
  uint32_t error = node_directory(&state.fs.nodes[node]);
  if (error)
    return error;
  state.fs.cwd = (Descriptor){.node = node,
                              .rights = directory->rights,
                              .inheriting = directory->inheriting,
                              .active = true};
  return 0;
}

static uint32_t change_directory(Bytes path) {
  PathBase base;
  if (!path.len)
    return NOENT;
  uint32_t status = mount_path(AT_FDCWD, &base, &path);
  Descriptor *directory;
  if (!status)
    status = fs_path_descriptor(&state.fs, base, 0, &directory);
  size_t node;
  if (!status)
    status = fs_resolve(&state.fs, base, &path, true, &node);
  return status ? status : set_cwd(directory, node);
}

SYS(fchdir)(int32_t fd) {
  Descriptor *directory;
  uint32_t error = fs_observe_descriptor(&state.fs, fd, 0, &directory);
  return linux_error(error ? error : set_cwd(directory, directory->node));
}

SYS(chdir)(uint32_t address) {
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = guest_fs_path(address, &path);
  return error ? error : linux_error(change_directory(path));
}

static bool pwd(const Bytes *value) {
  return value->len >= 4 && bytes_equal(&(Bytes){.data = value->data, .len = 4},
                                        (const uint8_t *)"PWD=", 4);
}

void wali_init_cwd(void) {
  for (size_t i = 0; i < state.environment_count; ++i) {
    const Bytes *value = &state.environment[i];
    if (pwd(value) && value->len > 4 && value->data[4] == '/') {
      change_directory((Bytes){.data = value->data + 4, .len = value->len - 4});
      return;
    }
  }
}

static int64_t cwd_path(Bytes *path) {
  PathBase base;
  Bytes current = {.data = (uint8_t *)".", .len = 1};
  uint32_t status = mount_path(AT_FDCWD, &base, &current);
  Descriptor *directory;
  if (!status)
    status = fs_path_descriptor(&state.fs, base, 0, &directory);
  if (status)
    return linux_error(status);
  fs_load(&state.fs, directory->node, NODE_STAT);
  if (!state.fs.nodes[directory->node].stat.nlink)
    return -2;
  Bytes relative = {0};
  size_t root = fs_root_path(&state.fs, directory->node, &relative);
  if (root == NONE) {
    free(relative.data);
    return -2;
  }
  Bytes name = state.fs.nodes[state.fs.roots.data[root]].name;
  if (bytes_equal(&name, (const uint8_t *)".", 1)) {
    PathBase absolute;
    Bytes slash = {.data = (uint8_t *)"/", .len = 1};
    if (mount_path(AT_FDCWD, &absolute, &slash) || absolute != mount_base(root)) {
      free(relative.data);
      return -2;
    }
    name = (Bytes){.data = (uint8_t *)"/", .len = 1};
  }
  size_t separator = relative.len && name.data[name.len - 1] != '/';
  *path = bytes_allocate(name.len + separator + relative.len);
  memcpy(path->data, name.data, name.len);
  if (separator)
    path->data[name.len] = '/';
  if (relative.len)
    memcpy(path->data + name.len + separator, relative.data, relative.len);
  free(relative.data);
  return 0;
}

SYS(getcwd)(uint32_t output, uint32_t length) {
  Bytes path = {0};
  int64_t error = cwd_path(&path);
  if (error)
    return error;
  uint64_t size = (uint64_t)path.len + 1;
  if (size > length || !guest_range(output, size)) {
    free(path.data);
    return size > length ? -34 : -L_EFAULT;
  }
  guest_write(output, path.data, path.len);
  free(path.data);
  guest_write(output + size - 1, "", 1);
  return size;
}

SYS(fork)(void) {
  return flatware_vfork_active() ? -L_ENOSYS : (int64_t)flatware_fork();
}

#if WALI_PROCESS
SYS(kill)(int32_t pid, int32_t signal) {
  if (signal < 0 || signal > 64)
    return -L_EINVAL;
  if (signal && signal != WALI_SIGKILL)
    return -L_ENOSYS;
  return flatware_kill(pid, signal);
}
#endif

static uint64_t vfork_signal_mask;
static bool vfork_pending_sigchld;
#if WALI_PROCESS
static uint8_t vfork_signal_actions[sizeof(signal_actions)];
#endif

WALI(__vfork_begin) int32_t wali_vfork_begin(void) {
  int32_t result = flatware_vfork_begin();
  if (!result) {
    vfork_signal_mask = signal_mask;
    vfork_pending_sigchld = pending_sigchld;
#if WALI_PROCESS
    memcpy(vfork_signal_actions, signal_actions, sizeof(signal_actions));
#endif
    wali_clear_sigchld();
  }
  return result;
}

WALI(__vfork_finish) uint32_t wali_vfork_finish(uint32_t status) {
  signal_mask = vfork_signal_mask;
  pending_sigchld = vfork_pending_sigchld;
#if WALI_PROCESS
  memcpy(signal_actions, vfork_signal_actions, sizeof(signal_actions));
#endif
  return flatware_vfork_finish(status);
}

SYS(wait4)(int32_t pid, uint32_t output, uint32_t options, uint32_t usage) {
  if (flatware_vfork_active() || options & ~1u)
    return -L_ENOSYS;
  if (pid == INT32_MIN)
    return -L_ESRCH;
  uint8_t statistics[144] = {0};
  if ((output && !guest_range(output, 4)) ||
      (usage && !guest_range(usage, sizeof(statistics))))
    return -L_EFAULT;
  uint32_t reaped, status;
  uint32_t error = flatware_wait(pid, options & 1, &reaped, &status);
  if (error)
    return -(int64_t)error;
  if (!reaped)
    return 0;
  if (output)
    put_guest(output, status, 4);
  if (usage)
    guest_write(usage, statistics, sizeof(statistics));
  return reaped;
}

WALI(setjmp) int32_t wali_setjmp(U32(buffer)) { __builtin_trap(); }
WALI(longjmp) void wali_longjmp(U32(buffer), U32(result)) { __builtin_trap(); }

static int64_t read_exec_string(uint32_t address, Bytes *string) {
  enum { LIMIT = 32 * MAPPING_PAGE };
  uint64_t end = (uint64_t)guest_size() << 16;
  if (address >= end)
    return -L_EFAULT;
  uint64_t available = end - address;
  size_t limit = available < LIMIT ? (size_t)available : LIMIT;
  uint8_t chunk[256];
  for (size_t offset = 0; offset < limit;) {
    size_t remaining = limit - offset;
    size_t size = remaining < sizeof(chunk) ? remaining : sizeof(chunk);
    guest_read(address + offset, chunk, size);
    size_t length = 0;
    while (length < size && chunk[length])
      ++length;
    if (length) {
      bytes_resize(string, offset + length);
      memcpy(string->data + offset, chunk, length);
    }
    if (length < size)
      return 0;
    offset += size;
  }
  return limit == LIMIT ? -L_E2BIG : -L_EFAULT;
}

static int64_t read_strings(uint32_t address, Bytes **strings, size_t *count) {
  size_t capacity = 0;
  for (;;) {
    if (!guest_range(address, 4) || address > UINT32_MAX - 4)
      return -L_EFAULT;
    uint8_t pointer[4];
    guest_read(address, pointer, 4);
    uint32_t location = load_le(pointer, 4);
    if (!location)
      return 0;
    Bytes string = {0};
    int64_t error = read_exec_string(location, &string);
    if (error) {
      free(string.data);
      return error;
    }
    *strings = reserve(*strings, &capacity, *count + 1, sizeof(Bytes));
    (*strings)[(*count)++] = string;
    address += 4;
  }
}

static uint32_t resolve_path(const Bytes *path, size_t *node) {
  Bytes relative = *path;
  PathBase base;
  uint32_t error = mount_path(AT_FDCWD, &base, &relative);
  if (error)
    return error;
  return fs_resolve(&state.fs, base, &relative, true, node);
}

static int64_t executable(const Bytes *path, size_t *node) {
  uint32_t error = resolve_path(path, node);
  if (error)
    return linux_error(error);
  fs_load(&state.fs, *node, NODE_STAT);
  const Node *entry = &state.fs.nodes[*node];
  return node_file(entry) || entry->stream || !(entry->stat.mode & 0111)
             ? -L_EACCES : 0;
}

int64_t wali_prepare_exec(const Bytes *path, unsigned depth, ExecImage *image) {
  size_t node;
  int64_t lookup = executable(path, &node);
  if (lookup)
    return lookup;
  static const uint8_t loader_path[] = "/bin/ld.wasm";
  Bytes loader_name = {.data = (uint8_t *)loader_path, .len = sizeof(loader_path) - 1};
  size_t loader;
  if (executable(&loader_name, &loader))
    loader = NONE;
  size_t libraries = NONE;
  if (loader != NONE) {
    Bytes path = {.data = (uint8_t *)"/lib", .len = 4};
    size_t directory;
    if (!resolve_path(&path, &directory) &&
        !node_directory(&state.fs.nodes[directory]))
      libraries = directory;
  }
  return linux_error(flatware_load_exec(node, loader, libraries, path, depth, image));
}

static int64_t execute(Bytes path, const Bytes *arguments, size_t argc,
                       const Bytes *environment, size_t envc) {
  ExecImage image;
  int64_t error = wali_prepare_exec(&path, 0, &image);
  if (error)
    return error;
  return linux_error(flatware_exec(image, arguments, argc, environment, envc));
}

static __attribute__((noinline)) int64_t
prepare_exec(uint32_t address, uint32_t argv, uint32_t envp) {
  uint8_t storage[4096];
  Bytes path = {.data = storage};
  int64_t error = guest_fs_path(address, &path);
  if (error)
    return error;
  Bytes *arguments = NULL, *environment = NULL;
  size_t argc = 0, envc = 0;
  if (argv)
    error = read_strings(argv, &arguments, &argc);
  if (!error && envp)
    error = read_strings(envp, &environment, &envc);
  if (!error)
    error = execute(path, arguments, argc, environment, envc);
  for (size_t i = 0; i < argc; ++i)
    free(arguments[i].data);
  for (size_t i = 0; i < envc; ++i)
    free(environment[i].data);
  free(arguments);
  free(environment);
  return error;
}

SYS(execve)(uint32_t address, uint32_t argv, uint32_t envp) {
  // The vfork bridge catches guest_exit without restoring the C stack pointer.
  int64_t error = prepare_exec(address, argv, envp);
  if (!error)
    guest_exit();
  return error;
}

static int64_t execute_init(const Bytes *args, size_t argc) {
  Bytes name = args[0];
  const Bytes *env = state.environment;
  size_t envc = state.environment_count;
  for (size_t i = 0; i < name.len; ++i)
    if (name.data[i] == '/')
      return execute(name, args, argc, env, envc);

  static const uint8_t default_path[] = "/bin:/usr/bin";
  Bytes path = {.data = (uint8_t *)default_path,
                .len = sizeof(default_path) - 1};
  for (size_t i = 0; i < envc; ++i) {
    if (env[i].len < 5)
      continue;
    Bytes variable = {.data = env[i].data, .len = 5};
    if (bytes_equal(&variable, (const uint8_t *)"PATH=", 5)) {
      path = (Bytes){.data = env[i].data + 5, .len = env[i].len - 5};
      break;
    }
  }

  uint8_t candidate[4096];
  int64_t result = -2;
  for (size_t start = 0;;) {
    size_t end = start;
    while (end < path.len && path.data[end] != ':')
      ++end;
    size_t directory = end - start;
    size_t prefix = directory ? directory + 1 : 0;
    if (prefix <= sizeof(candidate) && name.len <= sizeof(candidate) - prefix) {
      if (directory) {
        memcpy(candidate, path.data + start, directory);
        candidate[directory] = '/';
      }
      memcpy(candidate + prefix, name.data, name.len);
      Bytes executable = {.data = candidate, .len = prefix + name.len};
      int64_t error = execute(executable, args, argc, env, envc);
      if (error == -L_EACCES)
        result = error;
      else if (error != -2 && error != -20)
        return error;
    }
    if (end == path.len)
      return result;
    start = end + 1;
  }
}

void wali_start_init(void) {
  int64_t error = state.argument_count < 2 || !state.arguments[1].len
                      ? -2 : execute_init(state.arguments + 1, state.argument_count - 1);
  if (error)
    state.exit_status = error == -2 || error == -20 ? 127 : 126;
}

SYS(dup2)(uint32_t old, uint32_t replacement) {
  Descriptor *from;
  uint32_t error = fs_descriptor(&state.fs, old, 0, &from);
  if (error)
    return linux_error(error);
  if (old == replacement)
    return old;
  if (replacement >= MAX_DESCRIPTORS)
    return -9;
  Descriptor duplicate = *from;
  duplicate.preopen = false;
  duplicate.close_on_exec = false;
  Descriptor previous = replacement < state.fs.descriptor_count
                            ? state.fs.descriptors[replacement]
                            : (Descriptor){0};
  fs_set_descriptor(&state.fs, replacement, duplicate);
  if (previous.active)
    flatware_release_pipe(previous.node);
  return replacement;
}

SYS(dup)(uint32_t old) {
  Descriptor *from;
  uint32_t error = fs_descriptor(&state.fs, old, 0, &from);
  return error ? linux_error(error) : duplicate_descriptor(*from, 0, false);
}

SYS(umask)(uint32_t mask) {
  uint32_t previous = state.umask;
  state.umask = mask & 0777;
  return previous;
}
