#ifndef FLATWARE_H
#define FLATWARE_H
#include "fix.h"
#include "third_party/mt19937/mt19937.h"
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifndef WALI_COHERENCE
#define WALI_COHERENCE 1
#endif

enum {
  AGAIN = 6,
  BADF = 8,
  EXIST = 20,
  FAULT = 21,
  INVAL = 28,
  INTERRUPTED = 27,
  ISDIR = 31,
  LOOP = 32,
  NOENT = 44,
  NOTDIR = 54,
  NOTEMPTY = 55,
  NOTSUP = 58,
  NXIO = 60,
  OVERFLOW = 61,
  ROFS = 69,
  SPIPE = 70,
  XDEV = 75,
  NOTCAPABLE = 76
};
#define RIGHT(bit) (UINT64_C(1) << (bit))
#define READ RIGHT(1)
#define WRITE RIGHT(6)
#define SEEK RIGHT(2)
#define TELL RIGHT(5)
#define FILE_RIGHTS                                                            \
  (READ | WRITE | SEEK | TELL | RIGHT(0) | RIGHT(3) | RIGHT(4) | RIGHT(7) |    \
   RIGHT(8) | RIGHT(21) | RIGHT(22) | RIGHT(23) | RIGHT(27))
#define DIRECTORY_RIGHTS                                                       \
  (RIGHT(7) | RIGHT(0) | RIGHT(3) | RIGHT(4) |                                 \
   (((RIGHT(21) - 1) & ~(RIGHT(9) - 1))) | RIGHT(21) | RIGHT(23) | RIGHT(24) | \
   RIGHT(25) | RIGHT(26))
#define NONE SIZE_MAX
typedef uint64_t PathBase;
#define PATH_CWD UINT64_MAX
static inline PathBase mount_base(size_t index) {
  return UINT64_C(1) << 32 | index;
}

typedef struct {
  uint8_t *data;
  size_t len, cap;
} Bytes;
typedef struct {
  fix_handle snapshot, *changes;
  size_t count, capacity;
} InodeEdits;
void inode_reset(InodeEdits *, fix_handle owned_snapshot);
void inode_destroy(InodeEdits *);
#define LOWER_INODE (UINT64_C(1) << 63)
uint64_t inode_resolve(const InodeEdits *, uint32_t root, Bytes path);
void inode_assign(InodeEdits *, uint32_t root, const Bytes *path, uint64_t ino);
void inode_remove(InodeEdits *, uint32_t root, const Bytes *path);
void inode_move(InodeEdits *, uint32_t old_root, const Bytes *old_path,
                uint32_t new_root, const Bytes *new_path);
fix_handle inode_log(const InodeEdits *);
fix_handle inode_apply(fix_handle snapshot, fix_handle log);
typedef struct {
  size_t *data;
  size_t len, cap;
} Indices;
typedef struct {
  uint64_t dev, ino;
  uint8_t filetype;
  uint16_t mode;
  uint64_t nlink, size, atim, mtim, ctim;
} Stat;
enum { MODE_MASK = 07777, SYNTHETIC_MODE = 0777 };
enum {
  NODE_NAME = 1,
  NODE_STAT = 2,
  NODE_CONTENT = 4,
  NODE_SIZE = 8,
  NODE_ALL = 15,
  NODE_STAT_SIZE = 16
};
enum {
  CHARACTER_DEVICE = 2,
  SYMBOLIC_LINK = 7,
  NULL_DEVICE = 0x103,
  LOG_DEVICE = 0xf000
};
enum { SET_ATIME = 1, SET_ATIME_NOW = 2, SET_MTIME = 4, SET_MTIME_NOW = 8 };
typedef struct {
  Bytes name, bytes;
  Indices children;
  Stat stat;
  uint64_t inode;
  size_t parent, input_index, mount;
  size_t directory_position, indexed_children, removed_children;
  // The filesystem owns input_tree unless owns_input is set.
  fix_handle input_tree;
  unsigned loaded, changed, observed_path, observed_prefix;
  uint32_t pipe_id;
  fix_handle pipe_backing, pipe_identity;
  fix_handle detached_identity;
  Indices pipe_chunks;
  uint64_t pipe_size, pipe_clock;
  size_t pipe_head, pipe_offset;
  bool pipe_has_backing, pipe_named;
  bool stream, read_only, owns_input, pipe_shared,
      pipe_pending, pipe_changed, pipe_observed, pipe_writers_observed, detached_changed,
      detached_observed;
} Node;
enum { PIPE_CONTENTS = 1, PIPE_WRITERS = 2 };
typedef struct {
  size_t node, file;
  uint64_t rights, inheriting;
  bool preopen, active, close_on_exec;
} Descriptor;
typedef struct {
  uint64_t offset;
  size_t references;
  fix_handle identity;
  uint16_t flags;
  bool inherited, changed, observed, named;
} OpenFile;
typedef struct {
  uint64_t revision;
  uint8_t access;
  uint64_t coarse_revision;
} MountVersion;
enum { MOUNT_READ = 1, MOUNT_WRITE = 2, MOUNT_APPEND = 4, MOUNT_COARSE = 8 };
enum {
  PATH_BIND = 1,
  PATH_VALUE = 2,
  PATH_LIST = 4,
  PATH_PUT = 8,
  PATH_CREATE = 16,
  PATH_MEMBERS = 32,
  PATH_COARSE = 64,
  PATH_REMOVE = 128,
  PATH_READ_PREFIX = 256,
  PATH_STAT = 512
};
typedef struct Filesystem Filesystem;
struct Filesystem {
  Node *nodes;
  size_t count, cap;
  Indices roots;
  size_t *name_slots;
  size_t name_capacity, names_used, names_live;
  fix_handle input_roots, snapshot, read_cache;
  size_t read_cache_node;
  Descriptor *descriptors, *mounts;
  MountVersion *mount_versions;
  Bytes output[2], log;
  Descriptor cwd;
  size_t descriptor_count, descriptor_cap;
  OpenFile *files;
  size_t file_count, file_cap;
  uint64_t revision;
  uint32_t next_pipe;
  uint32_t (*read_pipe)(uint32_t);
  void (*release_open_file)(OpenFile *);
  uint64_t (*inode)(Filesystem *, size_t, bool copy_up);
  void (*change_name)(Filesystem *, size_t, size_t, const Bytes *);
  void (*observe_path)(Filesystem *, size_t, const Bytes *, unsigned);
  void (*load_internal)(Filesystem *, size_t, unsigned);
  bool snapshot_dirty, writes_started, observing_metadata;
};
typedef struct {
  Bytes *arguments, *environment;
  size_t argument_count, environment_count;
  Filesystem fs;
  mt19937_stream random;
  uint64_t time, clock_read;
  uint32_t exit_status, umask;
} State;

void *malloc(size_t);
void *realloc(void *, size_t);
void free(void *);
void *memcpy(void *, const void *, size_t);
void *memmove(void *, const void *, size_t);
void *memset(void *, int, size_t);
void require(bool);
void *reserve(void *, size_t *, size_t, size_t);
void bytes_resize(Bytes *, size_t);
Bytes bytes_allocate(size_t);
Bytes bytes_copy(const uint8_t *, size_t);
void indices_push(Indices *, size_t);
bool bytes_equal(const Bytes *, const uint8_t *, size_t);
uint32_t bytes_hash(const uint8_t *, size_t, uint32_t);
uint64_t load_le(const uint8_t *, size_t);
void put_le(uint8_t *, uint64_t, size_t);
uint64_t node_size(const Node *);
Bytes pipe_read(Node *, size_t);
Bytes pipe_write(Node *, size_t);
uint64_t fs_size(Filesystem *, size_t);
uint64_t fs_inode(Filesystem *, size_t);
bool node_character_device(const Node *);
bool fs_rdev(Filesystem *, size_t, uint64_t *);
uint64_t fs_device(Filesystem *, size_t);
void flush_log(void);
uint64_t fs_stat_size(Filesystem *, size_t);
Bytes fs_read_range(Filesystem *, size_t, uint64_t, size_t);
void fs_load(Filesystem *, size_t, unsigned);
void fs_changed(Filesystem *, size_t, unsigned);
void fs_observe_mount(Filesystem *, size_t);
void node_modified(Filesystem *, size_t, uint64_t);
uint32_t node_file(const Node *);
uint32_t node_directory(const Node *);
void fs_init(Filesystem *, bool preopen);
void fs_destroy(Filesystem *);
uint32_t fs_descriptor(Filesystem *, uint32_t, uint64_t, Descriptor **);
uint32_t fs_observe_descriptor(Filesystem *, uint32_t, uint64_t, Descriptor **);
uint32_t fs_path_descriptor(Filesystem *, PathBase, uint64_t, Descriptor **);
size_t fs_root_path(Filesystem *, size_t, Bytes *);
void wali_init_cwd(void);
uint32_t fs_set_flags(Filesystem *, uint32_t, uint32_t);
uint32_t fs_resolve(Filesystem *, PathBase, const Bytes *, bool, size_t *);
uint32_t fs_readlink(Filesystem *, PathBase, const Bytes *, size_t, Bytes *);
uint32_t fs_open(Filesystem *, PathBase, const Bytes *, bool, uint32_t, uint64_t,
                 uint64_t, uint32_t, uint32_t, uint64_t, uint32_t *);
uint32_t fs_add_descriptor(Filesystem *, Descriptor, uint32_t, uint32_t *);
void fs_set_descriptor(Filesystem *, uint32_t, Descriptor);
void fs_close_descriptor(Filesystem *, uint32_t);
size_t fs_new_open_file(Filesystem *, uint64_t offset, uint16_t flags);
OpenFile *fs_open_file(Filesystem *, size_t file);
OpenFile *fs_observe_file(Filesystem *, size_t file);
void fs_update_open_file(Filesystem *, size_t, uint64_t offset, uint16_t flags);
uint32_t fs_pipe(Filesystem *, bool, uint16_t, uint32_t[2]);
bool fs_pipe_has_writer(const Filesystem *, size_t node);
// I/O ranges borrow node storage until the next filesystem mutation.
// A write range with null data discards the accepted bytes.
// Other write ranges must be filled before another filesystem operation.
uint32_t fs_read(Filesystem *, uint32_t, size_t, bool, uint64_t, Bytes *);
uint32_t fs_write(Filesystem *, uint32_t, size_t, bool, uint64_t, uint64_t,
                  Bytes *);
uint32_t fs_seek(Filesystem *, uint32_t, int64_t, uint32_t, uint64_t *);
uint32_t fs_resize(Filesystem *, size_t, uint64_t, uint64_t);
uint32_t fs_set_times(Filesystem *, size_t, uint64_t, uint64_t, uint32_t,
                      uint64_t);
uint32_t fs_set_mode(Filesystem *, size_t, uint32_t, uint64_t);
uint32_t fs_mkdir(Filesystem *, PathBase, const Bytes *, uint32_t, uint64_t);
uint32_t fs_symlink(Filesystem *, const Bytes *, PathBase, const Bytes *,
                    uint64_t);
uint32_t fs_unlink(Filesystem *, PathBase, const Bytes *, bool, uint64_t);
uint32_t fs_rename(Filesystem *, PathBase, const Bytes *, PathBase,
                   const Bytes *, uint64_t);
void stat_encode(const Stat *, uint8_t[64]);
uint32_t flatware_pid(void);
uint32_t flatware_ppid(void);
int32_t flatware_getpgid(int32_t);
int32_t flatware_setpgid(int32_t, int32_t);
enum { WALI_SIGKILL = 9 };
int32_t flatware_kill(int32_t, int32_t);
int32_t flatware_fork(void);
int32_t flatware_vfork_begin(void);
uint32_t flatware_vfork_finish(uint32_t status);
bool flatware_vfork_active(void);
void flatware_release_pipe(size_t node);
typedef struct {
  uint32_t id;
  bool read;
} PipeWatch;
void flatware_yield(void);
void flatware_poll_wait(const PipeWatch *pipes, size_t count,
                        const uint64_t *deadline);
bool flatware_waits_for_sigchld(void);
enum SignalDelivery { NO_SIGNAL, SIGNAL_INTERRUPT, SIGNAL_RESTART };
void wali_queue_sigchld(bool pending);
void wali_clear_sigchld(void);
bool wali_sigchld_interested(void);
enum SignalDelivery wali_deliver_sigchld(void);
uint64_t wali_signal_mask(void);
bool wali_sigchld_pending(void);
void wali_start_signals(uint64_t mask, bool pending);
uint32_t flatware_wait(int32_t pid, bool nonblocking, uint32_t *reaped,
                       uint32_t *status);
typedef struct {
  fix_handle program, compiler;
} ExecImage;
int64_t wali_prepare_exec(const Bytes *path, unsigned depth, ExecImage *image);
uint32_t flatware_load_exec(size_t node, size_t loader, size_t libraries,
                            const Bytes *path, unsigned depth, ExecImage *image);
uint32_t flatware_exec(ExecImage image, const Bytes *arguments, size_t argc,
                       const Bytes *environment, size_t envc);
void wali_start_init(void);
extern State state;
#endif
