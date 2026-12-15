#include "fix.h"
#include "flatware.h"

__attribute__((import_module("flatware_control"), import_name("run"))) void
guest_run(void);
__attribute__((import_module("flatware_control"), import_name("is_wali"))) bool
guest_is_wali(void);
#ifndef WALI_LAUNCHER
#define WALI_LAUNCHER 0
#endif
#ifndef WALI_PROCESS
#define WALI_PROCESS 0
#endif
#define DESCRIPTOR_PIPE UINT32_MAX
#define DESCRIPTOR_DETACHED (UINT32_MAX - 1)
__attribute__((import_module("flatware_control"), import_name("input")))
fix_handle current_input(void);
__attribute__((import_module("flatware_control"),
               import_name("set_input"))) void
set_input(fix_handle input);

__attribute__((export_name("flatware_main_memory_size"))) uint32_t
main_memory_size(void) {
  return __builtin_wasm_memory_size(0);
}
static bool coordinated_input;


static bool is_coordinated(void) {
  return !WALI_LAUNCHER && (WALI_PROCESS || coordinated_input);
}

static fix_handle *namespace_edits;
static size_t namespace_count, namespace_capacity;
static InodeEdits inode_edits;
static uint64_t inode_cursor;

static uint64_t allocate_inode(void) {
  require((uint32_t)inode_cursor != UINT32_MAX &&
          (WALI_LAUNCHER || inode_cursor >> 32));
  return ++inode_cursor;
}
static fix_handle strict(fix_handle thunk) {
  fix_handle result = fix_create_strict_encode(thunk);
  fix_close(thunk);
  return result;
}
static fix_handle shallow(fix_handle thunk) {
  fix_handle result = fix_create_shallow_encode(thunk);
  fix_close(thunk);
  return result;
}
static fix_handle resolve(fix_handle value, bool materialize) {
  for (;;) {
    fix_handle encode;
    switch (fix_get_type(value)) {
    case FIX_OBJECT:
      return value;
    case FIX_REF:
      if (!materialize)
        return value;
      encode = strict(fix_create_identification_thunk(value));
      fix_close(value);
      break;
    case FIX_THUNK:
      encode = materialize ? fix_create_strict_encode(value)
                           : fix_create_shallow_encode(value);
      fix_close(value);
      break;
    case FIX_ENCODE:
      encode = value;
      break;
    default:
      __builtin_unreachable();
    }
    value = fix_eval(encode);
    fix_close(encode);
  }
}
static fix_handle force(fix_handle value) { return resolve(value, true); }
static fix_handle tree(fix_handle value, uint32_t length) {
  value = force(value);
  require(fix_is_object(value) && fix_get_data_type(value) == FIX_TREE &&
          fix_len(value) == length);
  return value;
}
static void entries(fix_handle value, uint32_t offset, fix_handle *children,
                    uint32_t count) {
  value = force(fix_clone(value));
  require(fix_is_object(value) && fix_get_data_type(value) == FIX_TREE);
  require(fix_access_tree(value, offset, children, count) == count);
  fix_close(value);
}
static fix_handle *all_entries(fix_handle value, size_t *count) {
  value = force(fix_clone(value));
  require(fix_is_object(value) && fix_get_data_type(value) == FIX_TREE);
  *count = fix_len(value);
  fix_handle *result = malloc(*count * sizeof(fix_handle));
  require(result || !*count);
  require(fix_access_tree(value, 0, result, *count) == *count);
  fix_close(value);
  return result;
}
static fix_handle entry(fix_handle value, uint32_t index) {
  if (fix_is_object(value))
    return fix_get_tree_element(value, index);
  value = force(fix_clone(value));
  fix_handle child = fix_get_tree_element(value, index);
  fix_close(value);
  return child;
}
static size_t local_length(fix_handle value) {
  uint64_t length;
  if (fix_is_data(value)) {
    length = fix_len(value);
  } else {
    value = resolve(fix_clone(value), false);
    length = fix_len(value);
    fix_close(value);
  }
  require(length <= SIZE_MAX);
  return (size_t)length;
}
static Bytes blob(fix_handle value) {
  value = force(value);
  require(fix_is_blob_obj(value));
  uint64_t length = fix_len(value);
  require(length <= SIZE_MAX);
  Bytes bytes = bytes_allocate((size_t)length);
  require(fix_access_blob(value, 0, bytes.data, bytes.len) == bytes.len);
  fix_close(value);
  return bytes;
}
static uint64_t integer(fix_handle value, uint32_t length) {
  value = force(value);
  require(fix_is_blob_obj(value) && fix_len(value) == length);
  uint8_t bytes[8];
  require(length <= sizeof(bytes));
  require(fix_access_blob(value, 0, bytes, length) == length);
  fix_close(value);
  return load_le(bytes, length);
}
static uint64_t integer_field(fix_handle parent, uint32_t index,
                              uint32_t length) {
  return integer(entry(parent, index), length);
}
static fix_handle make_tree(fix_handle *values, uint32_t length) {
  fix_handle result = fix_create_tree(values, length);
  for (uint32_t i = 0; i < length; ++i)
    fix_close(values[i]);
  return result;
}
static bool same_identity(fix_handle lhs, fix_handle rhs) {
  Bytes left = blob(fix_clone(lhs)), right = blob(fix_clone(rhs));
  bool same = bytes_equal(&left, right.data, right.len);
  free(left.data);
  free(right.data);
  return same;
}
static Stat read_stat(fix_handle value) {
  value = tree(fix_clone(value), 8);
  fix_handle fields[8];
  require(fix_access_tree(value, 0, fields, 8) == 8);
  fix_close(value);
  uint64_t mode = integer(fields[7], 8);
  require(mode <= MODE_MASK);
  return (Stat){.dev = integer(fields[0], 8),
                .filetype = (uint8_t)integer(fields[1], 1),
                .nlink = integer(fields[2], 8),
                .size = integer(fields[3], 8),
                .atim = integer(fields[4], 8),
                .mtim = integer(fields[5], 8),
                .ctim = integer(fields[6], 8),
                .mode = mode};
}
static fix_handle write_stat(const Stat *stat) {
  fix_handle values[] = {
      fix_create_blob_i64(stat->dev),
      fix_create_blob_from_range(0, &stat->filetype, 1),
      fix_create_blob_i64(stat->nlink), fix_create_blob_i64(stat->size),
      fix_create_blob_i64(stat->atim),  fix_create_blob_i64(stat->mtim),
      fix_create_blob_i64(stat->ctim),  fix_create_blob_i64(stat->mode)};
  return make_tree(values, 8);
}
static size_t read_node(Filesystem *fs, size_t parent, fix_handle input_tree,
                        uint32_t input_index, bool stream) {
  require(fs->count < SIZE_MAX);
  fs->nodes = reserve(fs->nodes, &fs->cap, fs->count + 1, sizeof(Node));
  size_t index = fs->count++;
  fs->nodes[index] = (Node){.parent = parent,
                            .mount = parent == NONE ? input_index
                                                   : fs->nodes[parent].mount,
                            .input_tree = input_tree,
                            .input_index = input_index,
                            .stream = stream,
                            .read_only = parent != NONE &&
                                         fs->nodes[parent].read_only};
  return index;
}
static Bytes *byte_list(fix_handle value, size_t *count) {
  value = force(value);
  require(fix_is_object(value) && fix_get_data_type(value) == FIX_TREE);
  *count = local_length(value);
  require(*count <= SIZE_MAX / sizeof(Bytes));
  Bytes *list = malloc(*count * sizeof(Bytes));
  require(list || !*count);
  fix_handle *items = all_entries(value, count);
  for (size_t i = 0; i < *count; ++i)
    list[i] = blob(items[i]);
  free(items);
  fix_close(value);
  return list;
}
static fix_handle original(const Filesystem *fs, size_t index) {
  require(index < fs->count);
  const Node *node = &fs->nodes[index];
  if (node->owns_input)
    return fix_clone(node->input_tree);
  require(node->input_index != NONE);
  return entry(node->input_tree, node->input_index);
}
static void check_file_data(fix_handle contents) {
  if (fix_get_data_type(contents) == FIX_BLOB)
    return;
  fix_handle error = force(fix_clone(contents));
  if (fix_get_data_type(error) == FIX_TREE && fix_len(error) == 2) {
    fix_handle marker = entry(error, 0);
    fix_handle detail = entry(error, 1);
    bool failed = fix_is_blob_obj(marker) && fix_is_blob_obj(detail);
    fix_close(detail);
    fix_close(marker);
    if (failed) {
      fix_exit(error);
    }
  }
  require(false);
}
static void load_node(Filesystem *fs, size_t index, unsigned fields) {
  fields &= ~fs->nodes[index].loaded;
  if (fs->nodes[index].loaded & (NODE_CONTENT | NODE_SIZE))
    fields &= ~NODE_STAT_SIZE;
  if (fields & (NODE_SIZE | NODE_STAT_SIZE | NODE_CONTENT))
    fields |= NODE_STAT & ~fs->nodes[index].loaded;
  if (!fields)
    return;
  fix_handle descriptor = force(original(fs, index));
  require(fix_is_object(descriptor) && fix_get_data_type(descriptor) == FIX_TREE);
  size_t length = local_length(descriptor);
  require(length == 3 || length == 4);
  fix_handle parts[4];
  require(fix_access_tree(descriptor, 0, parts, length) == length);
  fix_close(descriptor);
  // Write-only captures carry their committed length in worker snapshots.
  const Node *input_node = &fs->nodes[index];
  bool capture = length == 4 && is_coordinated() && input_node->stream &&
                 (input_node->input_index == 1 || input_node->input_index == 2);
  if (length == 4 && !capture) {
    Node *node = &fs->nodes[index];
    require(node->parent == NONE && !node->stream &&
            integer(fix_clone(parts[3]), 1) == 1);
    node->read_only = true;
  }
  if (fields & NODE_NAME) {
    fs->nodes[index].name = blob(fix_clone(parts[0]));
    if (fs->nodes[index].parent != NONE) {
      const Bytes *name = &fs->nodes[index].name;
      require(name->len && !bytes_equal(name, (const uint8_t *)".", 1) &&
              !bytes_equal(name, (const uint8_t *)"..", 2));
      for (size_t i = 0; i < name->len; ++i)
        require(name->data[i] && name->data[i] != '/');
    }
  }
  if (fields & NODE_STAT) {
    Node *node = &fs->nodes[index];
    if (node->stream) {
      node->stat = (Stat){.filetype = 2,
                          .mode = SYNTHETIC_MODE,
                          .nlink = 1,
                          .atim = state.time,
                          .mtim = state.time,
                          .ctim = state.time};
    } else {
      node->stat = read_stat(parts[1]);
    }
    node->stat.ino = index + 1;
    node->loaded |= NODE_STAT;
  }
  if (fields & (NODE_SIZE | NODE_STAT_SIZE)) {
    Node *node = &fs->nodes[index];
    if (node_character_device(node)) {
      node->stat.size = 0;
      node->loaded |= NODE_SIZE;
    } else if (capture) {
      node->stat.size = integer(fix_clone(parts[3]), 8);
      node->loaded |= NODE_SIZE;
    } else if (!(node->loaded & NODE_CONTENT)) {
      fix_handle contents = fix_clone(parts[2]);
      if ((fields & NODE_SIZE) || fix_is_data(contents)) {
        contents = resolve(contents, false);
        if (node->stat.filetype != 3)
          check_file_data(contents);
        node->stat.size = fix_len(contents);
        node->loaded |= NODE_SIZE;
      }
      fix_close(contents);
    }
  }
  fs->nodes[index].loaded |= fields & NODE_NAME;
  if (fields & NODE_CONTENT) {
    fix_handle contents = force(fix_clone(parts[2]));
    if (!node_directory(&fs->nodes[index])) {
      require(fix_is_object(contents) &&
              fix_get_data_type(contents) == FIX_TREE);
      size_t count;
      fix_handle *children = all_entries(contents, &count);
      for (size_t i = 0; i < count; ++i) {
        size_t child = read_node(fs, index, children[i], i, false);
        fs->nodes[child].owns_input = true;
        fs->nodes[child].directory_position = i;
        indices_push(&fs->nodes[index].children, child);
      }
      free(children);
      fix_close(contents);
    } else if (node_character_device(&fs->nodes[index])) {
      if (fix_is_blob_obj(contents) && fix_len(contents) == sizeof(uint64_t))
        fs->nodes[index].bytes = blob(contents);
      else
        fix_close(contents);
    } else {
      if (!node_file(&fs->nodes[index]) ||
          fs->nodes[index].stat.filetype == SYMBOLIC_LINK)
        fs->nodes[index].bytes = blob(contents);
      else
        fix_close(contents);
    }
    fs->nodes[index].loaded |= NODE_CONTENT;
  }
  for (size_t i = 0; i < length; ++i)
    fix_close(parts[i]);
}
static void lookup_load(Filesystem *fs, size_t index, unsigned fields) {
  if (fs->nodes[index].detached_identity)
    fs->nodes[index].detached_observed = true;
  load_node(fs, index, fields);
}
void fs_load(Filesystem *fs, size_t index, unsigned fields) {
  if (fs->nodes[index].pipe_id)
    return;
  if (fs->nodes[index].detached_identity)
    fs->nodes[index].detached_observed = true;
  if (!fs->nodes[index].stream ||
      (fields & (NODE_SIZE | NODE_STAT_SIZE | NODE_CONTENT)))
    fs_observe_mount(fs, index);
  load_node(fs, index, fields);
  if (fs->observe_path) {
    bool directory = fs->nodes[index].stat.filetype == 3;
    unsigned access =
        directory ? ((fields & (NODE_CONTENT | NODE_SIZE | NODE_STAT_SIZE))
                         ? PATH_LIST
                         : PATH_BIND)
                  : PATH_VALUE;
    fs->observe_path(fs, index, NULL, access);
  }
}
static fix_handle select_blob_range(fix_handle contents, uint64_t start,
                                    uint64_t end) {
  uint32_t type = fix_get_type(contents);
  if (type == FIX_THUNK || type == FIX_OBJECT) {
    fix_handle target = type == FIX_THUNK ? fix_create_shallow_encode(contents)
                                          : fix_create_ref(contents);
    fix_close(contents);
    contents = target;
  }
  fix_handle fields[] = {contents, fix_create_blob_i64(start),
                         fix_create_blob_i64(end)};
  fix_handle range = make_tree(fields, 3);
  fix_handle selection = fix_create_selection_thunk(range);
  fix_close(range);
  return strict(selection);
}
static Bytes read_blob_range(fix_handle contents, uint64_t start, size_t size,
                            uint64_t length) {
  uint32_t type = fix_get_type(contents);
  if (!start && size == length &&
      (type != FIX_ENCODE || fix_get_encode_type(contents) == FIX_STRICT)) {
    contents = force(contents);
  } else if (type != FIX_OBJECT || start > UINT32_MAX) {
    contents = force(select_blob_range(contents, start, start + size));
    start = 0;
  }
  require(fix_is_blob_obj(contents));
  Bytes bytes = bytes_allocate(size);
  require(fix_access_blob(contents, start, bytes.data, size) == size);
  fix_close(contents);
  return bytes;
}
Bytes fs_read_range(Filesystem *fs, size_t index, uint64_t start, size_t size) {
  enum { READ_CACHE_LIMIT = 128 << 20 };
  uint64_t length = fs->nodes[index].stat.size;
  if (fs->read_cache_node == index + 1)
    return read_blob_range(fix_clone(fs->read_cache), start, size, length);

  fix_handle descriptor = original(fs, index);
  fix_handle contents = entry(descriptor, 2);
  fix_close(descriptor);
  if (length <= READ_CACHE_LIMIT && size < length && !fix_is_blob_obj(contents)) {
    if (fs->read_cache_node)
      fix_close(fs->read_cache);
    fs->read_cache = force(contents);
    fs->read_cache_node = index + 1;
    contents = fix_clone(fs->read_cache);
  }
  return read_blob_range(contents, start, size, length);
}

enum { PIPE_CHUNK_SIZE = 1 << 20 };

Bytes pipe_write(Node *pipe, size_t count) {
  Bytes *tail = &pipe->bytes;
  if (tail->len == PIPE_CHUNK_SIZE) {
    indices_push(&pipe->pipe_chunks,
                 fix_create_blob_from_range(0, tail->data, tail->len));
    tail->len = 0;
  }
  size_t start = tail->len;
  size_t room = PIPE_CHUNK_SIZE - start;
  size_t length = count < room ? count : room;
  bytes_resize(tail, start + length);
  pipe->pipe_size += length;
  return (Bytes){.data = tail->data + start, .len = length};
}

Bytes pipe_read(Node *pipe, size_t count) {
  bool stored = pipe->pipe_has_backing;
  Indices *chunks = &pipe->pipe_chunks;
  if (stored)
    pipe->pipe_backing = force(pipe->pipe_backing);
  size_t head = pipe->pipe_head;
  size_t offset = pipe->pipe_offset;
  size_t end = stored ? fix_len(pipe->pipe_backing) : chunks->len;
  bool tail = head == end;
  fix_handle chunk = tail     ? 0
                     : stored ? entry(pipe->pipe_backing, head)
                              : fix_clone(chunks->data[head]);
  size_t length = tail ? pipe->bytes.len : fix_len(chunk);
  require(length > offset);
  size_t remaining = length - offset;
  size_t size = count < remaining ? count : remaining;
  Bytes bytes = tail ? (Bytes){.data = pipe->bytes.data + offset, .len = size}
                     : read_blob_range(chunk, offset, size, length);
  pipe->pipe_size -= size;
  pipe->pipe_offset += size;
  if (size == remaining) {
    pipe->pipe_offset = 0;
    if (tail) {
      pipe->bytes.len = 0;
    } else {
      if (!stored)
        fix_close(chunks->data[head]);
      if (++pipe->pipe_head == end) {
        pipe->pipe_head = 0;
        if (stored) {
          fix_close(pipe->pipe_backing);
          pipe->pipe_has_backing = false;
        } else {
          chunks->len = 0;
        }
      }
    }
  }
  return bytes;
}

static void clear_pipe(Node *pipe) {
  if (pipe->pipe_has_backing)
    fix_close(pipe->pipe_backing);
  size_t first = pipe->pipe_has_backing ? 0 : pipe->pipe_head;
  for (size_t i = first; i < pipe->pipe_chunks.len; ++i)
    fix_close(pipe->pipe_chunks.data[i]);
  free(pipe->pipe_chunks.data);
  free(pipe->bytes.data);
  pipe->bytes = (Bytes){0};
  pipe->pipe_chunks = (Indices){0};
  pipe->pipe_has_backing = false;
  pipe->pipe_head = pipe->pipe_offset = 0;
  pipe->pipe_size = 0;
  pipe->pipe_clock = 0;
}
static fix_handle write_node(const Filesystem *fs, size_t index);
static fix_handle write_directory(const Filesystem *fs, const Indices *children) {
  require(children->len <= SIZE_MAX / sizeof(fix_handle));
  fix_handle *values = malloc(children->len * sizeof(fix_handle));
  require(values || !children->len);
  size_t count = 0;
  for (size_t i = 0; i < children->len; ++i)
    if (children->data[i] != NONE)
      values[count++] = write_node(fs, children->data[i]);
  fix_handle result = make_tree(values, count);
  free(values);
  return result;
}
static fix_handle write_node(const Filesystem *fs, size_t index) {
  const Node *node = &fs->nodes[index];
  if (!node->changed)
    return original(fs, index);
  fix_handle descriptor = node->input_index == NONE && !node->owns_input
                              ? fix_create_blob_from_range(0, NULL, 0)
                              : original(fs, index);
  fix_handle name =
      node->changed & NODE_NAME
          ? fix_create_blob_from_range(0, node->name.data, node->name.len)
          : entry(descriptor, 0);
  fix_handle metadata = !node->stream && (node->changed & NODE_STAT)
                            ? write_stat(&node->stat)
                            : entry(descriptor, 1);
  fix_handle contents;
  if (!(node->changed & NODE_CONTENT)) {
    contents = entry(descriptor, 2);
  } else {
    require(node->loaded & NODE_CONTENT);
    contents =
        !node_directory(node)
            ? write_directory(fs, &node->children)
            : fix_create_blob_from_range(0, node->bytes.data, node->bytes.len);
  }
  fix_handle fields[] = {name, metadata, contents};
  fix_close(descriptor);
  return make_tree(fields, 3);
}
static fix_handle filesystem_snapshot(void) {
  Filesystem *fs = &state.fs;
  if (fs->snapshot_dirty) {
    fix_close(fs->snapshot);
    fs->snapshot = write_directory(fs, &fs->roots);
    fs->snapshot_dirty = false;
  }
  return fix_clone(fs->snapshot);
}

static void load_filesystem(fix_handle descriptors) {
  descriptors = force(descriptors);
  require(fix_is_object(descriptors) &&
          fix_get_data_type(descriptors) == FIX_TREE);
  for (uint32_t i = 0; i < local_length(descriptors); ++i)
    indices_push(&state.fs.roots,
                 read_node(&state.fs, NONE, descriptors, i, i < 3));
  state.fs.input_roots = descriptors;
  state.fs.snapshot = fix_clone(descriptors);
  fs_init(&state.fs, !guest_is_wali());
}

static void destroy_filesystem(Filesystem *fs) {
  for (size_t i = 0; i < fs->count; ++i) {
    Node *node = &fs->nodes[i];
    if (node->owns_input)
      fix_close(node->input_tree);
    if (node->detached_identity)
      fix_close(node->detached_identity);
    if (node->pipe_id) {
      clear_pipe(node);
      if (node->pipe_named)
        fix_close(node->pipe_identity);
    }
  }
  if (fs->files)
    for (size_t i = 0; i < fs->file_count; ++i)
      if (fs->files[i].named)
        fs->release_open_file(&fs->files[i]);
  if (fs->read_cache_node)
    fix_close(fs->read_cache);
  fix_close(fs->input_roots);
  fix_close(fs->snapshot);
  fs_destroy(fs);
}

enum {
  CONTEXT_SPAWN_PID = 5,
  CONTEXT_CWD,
  CONTEXT_CHILDREN,
  CONTEXT_SIGNAL_MASK,
  CONTEXT_SIGCHLD,
  CONTEXT_INODES,
  CONTEXT_INODE_CURSOR,
  CONTEXT_SPAWN_END,
  CONTEXT_PGID,
  CONTEXT_NAMES,
  CONTEXT_UMASK,
  CONTEXT_FIELDS,
};

enum ProcessEffect { EFFECT_POLL, EFFECT_EXEC, EFFECT_YIELD, EFFECT_PID_REFILL,
                     EFFECT_GETPGID, EFFECT_KILL };
enum {
  RESUME_CHANGES,
  RESUME_PIPES,
  RESUME_FILES,
  RESUME_DATA,
  RESUME_SPAWN_PID,
  RESUME_NAMES,
  RESUME_DETACHED,
  RESUME_PPID,
  RESUME_SIGNALS,
  RESUME_TIME,
  RESUME_INODES,
  RESUME_INODE_CURSOR,
  RESUME_SPAWN_END,
  RESUME_PGID,
  RESUME_FIELDS,
};
enum {
  REQUEST_TRANSACTION,
  REQUEST_EFFECT,
  REQUEST_DATA,
  REQUEST_PIPES,
  REQUEST_FILES,
  REQUEST_PIPE_RECORDS,
  REQUEST_FIELDS,
};
enum {
  TRANSACTION_RESOURCES,
  TRANSACTION_STATUS,
  TRANSACTION_SIGNAL,
  TRANSACTION_ORPHANS,
  TRANSACTION_SUBTREE,
  TRANSACTION_INODE_CURSOR,
  TRANSACTION_PID_CURSOR,
  TRANSACTION_FIELDS,
};

enum {
  RESOURCE_PIPES,
  RESOURCE_FILES,
  RESOURCE_ACCESSES,
  RESOURCE_WRITES,
  RESOURCE_PIPE_ACCESSES,
  RESOURCE_TIME,
  RESOURCE_INODES,
  RESOURCE_PATHS,
  RESOURCE_NAMES,
  RESOURCE_DETACHED,
  RESOURCE_FIELDS,
};

enum {
  RECORD_PID,
  RECORD_PGID,
  RECORD_STATE,
  RECORD_TASK,
  RECORD_DATA,
  RECORD_PIPES,
  RECORD_FILES,
  RECORD_PIPE_RECORDS,
  RECORD_LEASES,
  RECORD_SPAWN,
  RECORD_SUBTREE,
  RECORD_STATUS,
  RECORD_SIGNAL,
  RECORD_EXECED,
  RECORD_INODE_SEQUENCE,
  RECORD_NAMES,
  RECORD_SIGNALS,
  RECORD_FIELDS,
};

enum WaitSelection { WAIT_ANY_CHILD, WAIT_CHILD_PID, WAIT_CHILD_GROUP };

typedef struct {
  uint32_t begin, end;
} PidRange;

typedef struct {
  uint32_t pid, pgid;
} Member;

static uint32_t pid = 1, ppid, pgid = 1;
static uint32_t spawn_pid, spawn_end;
static uint32_t read_pipe(uint32_t id);
static fix_handle process_effect(enum ProcessEffect effect, fix_handle data);

static struct {
  Descriptor *descriptors;
  Descriptor cwd;
  size_t count, capacity;
  uint32_t pid, ppid, pgid, exit_status, umask;
  fix_handle job;
  uint64_t clock_read;
  bool active, exec;
} vfork;

uint32_t flatware_pid(void) { return pid; }
uint32_t flatware_ppid(void) { return ppid; }

static fix_handle application(fix_handle *fields, uint32_t count) {
  fix_handle combination = make_tree(fields, count);
  fix_handle thunk = fix_create_application_thunk(combination);
  fix_close(combination);
  return thunk;
}

static void release_open_file(OpenFile *file) {
  fix_close(file->identity);
}

static fix_handle open_file_identity(OpenFile *file) {
  if (!file->named) {
    file->identity = fix_create_blob_i64(allocate_inode());
    file->named = true;
  }
  return fix_clone(file->identity);
}

static fix_handle pipe_identity(Node *node) {
  if (!node->pipe_named) {
    require(node->inode);
    node->pipe_identity = fix_create_blob_i64(node->inode);
    node->pipe_named = true;
  }
  return fix_clone(node->pipe_identity);
}

size_t fs_root_path(Filesystem *fs, size_t node, Bytes *path) {
  size_t root = node, prefix = 0;
  while (fs->nodes[root].parent != NONE) {
    load_node(fs, root, NODE_NAME);
    require(fs->nodes[root].name.len < SIZE_MAX - prefix);
    prefix += fs->nodes[root].name.len + 1;
    root = fs->nodes[root].parent;
  }
  if (prefix) {
    size_t previous = path->len;
    require(prefix <= SIZE_MAX - previous);
    bytes_resize(path, prefix + previous);
    if (previous)
      memmove(path->data + prefix, path->data, previous);
    while (node != root) {
      Bytes name = fs->nodes[node].name;
      path->data[--prefix] = '/';
      prefix -= name.len;
      memcpy(path->data + prefix, name.data, name.len);
      node = fs->nodes[node].parent;
    }
  }
  if (path->len)
    --path->len;
  for (size_t i = 0; i < fs->roots.len; ++i)
    if (fs->roots.data[i] == root)
      return i;
  return NONE;
}

static uint64_t coordinated_inode(Filesystem *fs, size_t index, bool copy_up) {
  Node *node = &fs->nodes[index];
  if (node->inode && (!copy_up || !(node->inode & LOWER_INODE)))
    return node->inode;
  Bytes path = {0};
  size_t root = fs_root_path(fs, index, &path);
  uint64_t ino = root == NONE ? allocate_inode()
                             : inode_resolve(&inode_edits, root, path);
  if (copy_up && (ino & LOWER_INODE)) {
    ino = allocate_inode();
    inode_assign(&inode_edits, root, &path, ino);
  }
  free(path.data);
  node->inode = ino;
  return ino;
}

typedef struct {
  size_t root, node, parent;
  Bytes path;
  unsigned access;
  uint64_t mtim, ctim;
} PathAccess;
typedef struct {
  PathAccess *items;
  size_t count, capacity;
} PathAccesses;

static PathAccesses worker_paths;
static void clear_paths(PathAccesses *log) {
  for (size_t i = 0; i < log->count; ++i)
    free(log->items[i].path.data);
  log->count = 0;
}

static PathAccess *record_path(PathAccesses *log, size_t root, size_t node,
                              size_t parent, Bytes path, unsigned access) {
  log->items =
      reserve(log->items, &log->capacity, log->count + 1, sizeof(*log->items));
  PathAccess *item = &log->items[log->count++];
  *item = (PathAccess){.root = root, .node = node, .parent = parent,
                       .path = path, .access = access};
  return item;
}

static bool in_created_directory(const Filesystem *fs, size_t index) {
  for (; index != NONE; index = fs->nodes[index].parent) {
    const Node *node = &fs->nodes[index];
    if (node->stat.filetype == 3 && (node->observed_path & PATH_CREATE))
      return true;
  }
  return false;
}

static void observe_path(Filesystem *fs, size_t index, const Bytes *name,
                         unsigned access) {
  bool writes = access & (PATH_PUT | PATH_CREATE | PATH_MEMBERS | PATH_REMOVE);
  if (!WALI_COHERENCE && !writes && access != PATH_COARSE)
    return;
  if (WALI_COHERENCE && writes)
    fs->writes_started = true;
  Node *node = &fs->nodes[index];
  if (access == PATH_STAT && (node->observed_path & PATH_MEMBERS))
    access = PATH_BIND;
  bool prefix = WALI_COHERENCE && !fs->writes_started && fs->observing_metadata &&
                (access & (PATH_BIND | PATH_VALUE | PATH_LIST | PATH_STAT));
  unsigned *observed = prefix ? &node->observed_prefix : &node->observed_path;
  if (!fs->mount_versions || node->read_only || node->stream || node->pipe_id ||
      node->detached_identity ||
      (!name && (*observed & access) == access))
    return;
  if (access != PATH_COARSE &&
      in_created_directory(fs, name || (access & PATH_MEMBERS) ? index
                                                             : node->parent))
    return;
  Bytes path = {0};
  size_t root = fs_root_path(fs, index, &path);
  if (root == NONE) {
    free(path.data);
    return;
  }
  MountVersion *version = &fs->mount_versions[root];
  version->access |= MOUNT_READ;
  if (access == PATH_COARSE || (!path.len && node->stat.filetype != 3))
    version->access |= MOUNT_COARSE;
  if (version->access & MOUNT_COARSE) {
    free(path.data);
    return;
  }
  if (name) {
    size_t offset = path.len;
    require(offset < SIZE_MAX &&
            name->len <= SIZE_MAX - offset - (offset != 0));
    bytes_resize(&path, offset + (offset != 0) + name->len);
    if (offset)
      path.data[offset++] = '/';
    memcpy(path.data + offset, name->data, name->len);
  } else
    *observed |= access;
  PathAccess *item = record_path(&worker_paths, root, index, node->parent, path,
                                 access | (prefix ? PATH_READ_PREFIX : 0));
  if (access == PATH_STAT) {
    item->mtim = node->stat.mtim;
    item->ctim = node->stat.ctim;
  }
}

static fix_handle path_log(void) {
  fix_handle *records = malloc(worker_paths.count * sizeof(*records));
  require(records || !worker_paths.count);
  size_t count = 0;
  for (size_t i = 0; i < worker_paths.count; ++i) {
    PathAccess *item = &worker_paths.items[i];
    if (state.fs.mount_versions[item->root].access & MOUNT_COARSE)
      continue;
    fix_handle fields[] = {
        fix_create_blob_i32(item->root),
        fix_create_blob_from_range(0, item->path.data, item->path.len),
        fix_create_blob_i32(item->access), 0, 0};
    size_t length = 3;
    if (item->access & PATH_PUT) {
      fix_handle leaf = write_node(&state.fs, item->node);
      size_t start = item->path.len;
      while (start && item->path.data[start - 1] != '/')
        --start;
      fix_handle descriptor[] = {
          fix_create_blob_from_range(0, item->path.data + start,
                                     item->path.len - start),
          entry(leaf, 1), entry(leaf, 2)};
      fix_close(leaf);
      fields[length++] = make_tree(descriptor, 3);
    }
    if (item->access & (PATH_CREATE | PATH_REMOVE))
      fields[length++] =
          fix_create_blob_i64(state.fs.nodes[item->parent].stat.mtim);
    if (item->access & PATH_MEMBERS)
      fields[length++] =
          fix_create_blob_i64(state.fs.nodes[item->node].stat.mtim);
    if (item->access & PATH_STAT) {
      fields[length++] = fix_create_blob_i64(item->mtim);
      fields[length++] = fix_create_blob_i64(item->ctim);
    }
    records[count++] = make_tree(fields, length);
  }
  fix_handle result = make_tree(records, count);
  free(records);
  clear_paths(&worker_paths);
  return result;
}

static fix_handle mount_accesses(void) {
  Filesystem *fs = &state.fs;
  Bytes flags = bytes_allocate(fs->roots.len);
  for (size_t i = 0; i < flags.len; ++i)
    flags.data[i] = fs->mount_versions[i].access;
  fix_handle result = fix_create_blob_from_range(0, flags.data, flags.len);
  free(flags.data);
  return result;
}

static fix_handle mount_writes(void) {
  Filesystem *fs = &state.fs;
  fix_handle *writes = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < fs->roots.len; ++i) {
    uint8_t access = fs->mount_versions[i].access;
    if (!(access & (MOUNT_WRITE | MOUNT_APPEND)))
      continue;
    fix_handle value;
    if (access & MOUNT_APPEND) {
      require((i == 1 || i == 2) && !(access & MOUNT_WRITE));
      Bytes *pending = &fs->output[i - 1];
      value = fix_create_blob_from_range(0, pending->data, pending->len);
      pending->len = 0;
    } else {
      value = write_node(fs, fs->roots.data[i]);
    }
    fix_handle fields[] = {fix_create_blob_i32(i), value};
    writes = reserve(writes, &capacity, count + 1, sizeof(fix_handle));
    writes[count++] = make_tree(fields, 2);
  }
  fix_handle result = make_tree(writes, count);
  free(writes);
  return result;
}

static fix_handle detached_descriptor(Filesystem *fs, size_t index) {
  load_node(fs, index, NODE_STAT);
  Stat stat = fs->nodes[index].stat;
  stat.nlink = 0;
  fix_handle node = write_node(fs, index);
  fix_handle fields[] = {entry(node, 0), write_stat(&stat), entry(node, 2)};
  fix_close(node);
  return make_tree(fields, 3);
}

static size_t find_detached(fix_handle identity) {
  for (size_t i = 0; i < state.fs.count; ++i) {
    fix_handle current = state.fs.nodes[i].detached_identity;
    if (current && same_identity(current, identity))
      return i;
  }
  return NONE;
}

static size_t load_detached(fix_handle record) {
  fix_handle identity = entry(record, 0);
  Filesystem *fs = &state.fs;
  size_t index = find_detached(identity);
  if (index == NONE) {
    index = read_node(fs, NONE, entry(record, 1), NONE, false);
    fs->nodes[index].owns_input = true;
    fs->nodes[index].detached_identity = fix_clone(identity);
    Bytes name = blob(fix_clone(identity));
    require(name.len == 12);
    fs->nodes[index].inode = load_le(name.data, 8);
    fs->nodes[index].mount = load_le(name.data + 8, 4);
    free(name.data);
    load_node(fs, index, NODE_STAT);
  }
  fix_close(identity);
  fix_close(record);
  return index;
}

static fix_handle detached_record(Filesystem *fs, size_t index) {
  Node *node = &fs->nodes[index];
  if (!node->detached_identity) {
    uint8_t identity[12];
    put_le(identity, coordinated_inode(fs, index, false), 8);
    put_le(identity + 8, node->mount, 4);
    node->detached_identity = fix_create_blob_from_range(0, identity, sizeof(identity));
  }
  fix_handle fields[] = {fix_clone(node->detached_identity),
                         detached_descriptor(fs, index)};
  return make_tree(fields, 2);
}

static void refresh_detached(fix_handle records) {
  for (size_t i = 0; i < state.fs.count; ++i) {
    state.fs.nodes[i].detached_changed = false;
    state.fs.nodes[i].detached_observed = false;
  }
  for (size_t i = 0, count = local_length(records); i < count; ++i) {
    fix_handle record = entry(records, i);
    fix_handle identity = entry(record, 0);
    size_t index = find_detached(identity);
    if (index != NONE) {
      Node *node = &state.fs.nodes[index];
      if (node->owns_input)
        fix_close(node->input_tree);
      free(node->name.data);
      free(node->bytes.data);
      free(node->children.data);
      node->name = (Bytes){0};
      node->bytes = (Bytes){0};
      node->children = (Indices){0};
      node->input_tree = entry(record, 1);
      node->owns_input = true;
      node->parent = node->input_index = NONE;
      node->loaded = node->changed = 0;
    }
    fix_close(identity);
    fix_close(record);
  }
}

static void change_name(Filesystem *fs, size_t node, size_t parent,
                        const Bytes *name) {
  size_t old_parent = fs->nodes[node].parent;
  bool directory = fs->nodes[node].stat.filetype == 3;
  observe_path(fs, node, NULL,
               directory ? PATH_COARSE : PATH_REMOVE | PATH_VALUE);
  observe_path(fs, old_parent, NULL, PATH_MEMBERS);
  if (parent != NONE)
    observe_path(fs, parent, NULL, directory ? PATH_COARSE : PATH_MEMBERS);
  Bytes old_path = {0}, new_path = {0};
  size_t old_root = fs_root_path(fs, node, &old_path);
  require(old_root != NONE);
  size_t new_root = DESCRIPTOR_DETACHED;
  fix_handle target;
  if (parent == NONE) {
    target = detached_record(fs, node);
    inode_remove(&inode_edits, old_root, &old_path);
  } else {
    new_root = fs_root_path(fs, parent, &new_path);
    require(new_root != NONE);
    size_t prefix = new_path.len;
    require(prefix < SIZE_MAX &&
            name->len <= SIZE_MAX - prefix - (prefix != 0));
    bytes_resize(&new_path, prefix + (prefix != 0) + name->len);
    if (prefix)
      new_path.data[prefix++] = '/';
    memcpy(new_path.data + prefix, name->data, name->len);
    if (!directory && fs->observe_path && !in_created_directory(fs, parent)) {
      record_path(&worker_paths, new_root, node, parent,
                  bytes_copy(new_path.data, new_path.len),
                  PATH_CREATE | PATH_PUT);
      fs->nodes[node].observed_path = PATH_CREATE | PATH_PUT;
    }
    target = fix_create_blob_from_range(0, new_path.data, new_path.len);
    inode_assign(&inode_edits, old_root, &old_path,
                 coordinated_inode(fs, node, false));
    inode_move(&inode_edits, old_root, &old_path, new_root, &new_path);
  }
  fix_handle fields[] = {
      fix_create_blob_i32(old_root),
      fix_create_blob_from_range(0, old_path.data, old_path.len),
      fix_create_blob_i32(new_root), target};
  namespace_edits = reserve(namespace_edits, &namespace_capacity,
                            namespace_count + 1, sizeof(fix_handle));
  namespace_edits[namespace_count++] = make_tree(fields, 4);
  free(old_path.data);
  free(new_path.data);
}

static fix_handle rebase_path(size_t *root, Bytes *path, fix_handle edits) {
  if (!edits)
    return 0;
  for (size_t i = 0, count = local_length(edits); i < count; ++i) {
    fix_handle edit = entry(edits, i);
    if (*root != integer_field(edit, 0, 4)) {
      fix_close(edit);
      continue;
    }
    Bytes old = blob(entry(edit, 1));
    size_t prefix = old.len;
    Bytes front = {.data = path->data, .len = prefix};
    bool matches = prefix <= path->len &&
                   (prefix == path->len || path->data[prefix] == '/') &&
                   bytes_equal(&front, old.data, prefix);
    free(old.data);
    if (!matches) {
      fix_close(edit);
      continue;
    }
    *root = integer_field(edit, 2, 4);
    fix_handle target = entry(edit, 3);
    fix_close(edit);
    if (*root == DESCRIPTOR_DETACHED)
      return target;
    Bytes new = blob(target);
    size_t suffix = path->len - prefix;
    size_t length = new.len + suffix;
    if (length > path->len)
      bytes_resize(path, length);
    memmove(path->data + new.len, path->data + prefix, suffix);
    memcpy(path->data, new.data, new.len);
    path->len = length;
    free(new.data);
  }
  return 0;
}

static size_t restore_open_node(Filesystem *previous, size_t index,
                                size_t *restored, fix_handle edits) {
  if (restored[index] != NONE)
    return restored[index];
  size_t node = NONE;
  if (!previous->nodes[index].detached_identity) {
    Bytes path = {0};
    size_t root = fs_root_path(previous, index, &path);
    fix_handle detached = root != NONE ? rebase_path(&root, &path, edits) : 0;
    if (detached) {
      node = load_detached(detached);
    } else if (root != NONE && root < state.fs.roots.len) {
      node = state.fs.roots.data[root];
      if (path.len &&
          fs_resolve(&state.fs, mount_base(root), &path, false, &node))
        node = NONE;
    }
    free(path.data);
  }
  if (node == NONE)
    node = load_detached(detached_record(previous, index));
  restored[index] = node;
  return node;
}

static void restore_filesystem(fix_handle snapshot, uint64_t revision,
                               fix_handle edits) {
  Filesystem previous = state.fs;
  state.fs = (Filesystem){.next_pipe = previous.next_pipe,
                          .read_pipe = read_pipe,
                          .release_open_file = release_open_file,
                          .inode = previous.inode,
                          .change_name = previous.change_name,
                          .load_internal = previous.load_internal,
                          .observe_path = previous.observe_path};
  fix_handle old_input = current_input();
  fix_handle fields[] = {entry(old_input, 0), entry(old_input, 1),
                         entry(old_input, 2), entry(old_input, 3),
                         fix_clone(snapshot), entry(old_input, 5),
                         entry(old_input, 6)};
  fix_handle new_input = make_tree(fields, 7);
  set_input(new_input);
  load_filesystem(fix_clone(snapshot));
  free(state.fs.files);
  state.fs.files = previous.files;
  state.fs.file_count = previous.file_count;
  state.fs.file_cap = previous.file_cap;
  size_t *nodes = malloc(previous.count * sizeof(size_t));
  require(nodes || !previous.count);
  for (size_t i = 0; i < previous.count; ++i) {
    Node *node = &previous.nodes[i];
    if (node->pipe_id && node->stat.nlink) {
      size_t index = read_node(&state.fs, NONE, 0, NONE, false);
      state.fs.nodes[index] = *node;
      *node = (Node){0};
      nodes[i] = index;
    } else {
      nodes[i] = NONE;
    }
  }
  size_t count = previous.descriptor_count;
  Descriptor *restored = NULL;
  size_t capacity = 0;
  restored = reserve(restored, &capacity, count, sizeof(Descriptor));
  memset(restored, 0, count * sizeof(Descriptor));
  for (size_t i = 0; i < count; ++i) {
    Descriptor descriptor = previous.descriptors[i];
    if (!descriptor.active)
      continue;
    size_t node = restore_open_node(&previous, descriptor.node, nodes, edits);
    if (node != NONE) {
      descriptor.node = node;
      restored[i] = descriptor;
    } else {
      fs_close_descriptor(&previous, i);
    }
  }
  if (previous.cwd.active) {
    size_t node = restore_open_node(&previous, previous.cwd.node, nodes, edits);
    if (node != NONE) {
      state.fs.cwd = previous.cwd;
      state.fs.cwd.node = node;
    }
  }
  free(nodes);
  fix_close(old_input);
  // Keep zero reserved for absent handles after releasing the initial input.
  if (!old_input)
    require(fix_create_blob_i32(0) == 0);
  free(state.fs.descriptors);
  state.fs.descriptors = restored;
  state.fs.descriptor_count = count;
  state.fs.descriptor_cap = capacity;
  state.fs.revision = revision;
  state.fs.mount_versions = previous.mount_versions;
  previous.mount_versions = NULL;
  memcpy(state.fs.output, previous.output, sizeof(previous.output));
  memset(previous.output, 0, sizeof(previous.output));
  previous.files = NULL;
  destroy_filesystem(&previous);
}

enum { FILE_INHERITED = 1, FILE_CHANGED = 2, FILE_OBSERVED = 4 };

static fix_handle open_file_record(size_t slot, OpenFile *file,
                                   uint32_t properties) {
  fix_handle fields[] = {fix_create_blob_i32(slot), open_file_identity(file),
                         fix_create_blob_i64(file->offset),
                         fix_create_blob_i32(file->flags),
                         fix_create_blob_i32(properties)};
  return make_tree(fields, 5);
}

static fix_handle open_file_state(bool changes_only) {
  Filesystem *fs = &state.fs;
  fix_handle *records = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < fs->file_count; ++i) {
    OpenFile *file = &fs->files[i];
    if (changes_only ? !(file->changed || file->observed) : !file->references)
      continue;
    records = reserve(records, &capacity, count + 1, sizeof(fix_handle));
    uint32_t properties = (file->inherited ? FILE_INHERITED : 0) |
                          (file->changed ? FILE_CHANGED : 0) |
                          (file->observed ? FILE_OBSERVED : 0);
    records[count++] = open_file_record(i + 1, file, properties);
  }
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static void install_open_files(fix_handle records) {
  Filesystem *fs = &state.fs;
  size_t count;
  fix_handle *items = all_entries(records, &count);
  for (size_t i = 0; i < count; ++i) {
    fix_handle fields[5];
    entries(items[i], 0, fields, 5);
    fix_close(items[i]);
    size_t id = integer(fields[0], 4);
    fix_handle identity = fields[1];
    uint64_t offset = integer(fields[2], 8);
    uint16_t flags = integer(fields[3], 4);
    uint32_t properties = integer(fields[4], 4);
    if (!id) {
      fix_close(identity);
      continue;
    }
    if (id > fs->file_count) {
      fs->files = reserve(fs->files, &fs->file_cap, id, sizeof(OpenFile));
      memset(fs->files + fs->file_count, 0,
             (id - fs->file_count) * sizeof(OpenFile));
      fs->file_count = id;
    }
    OpenFile *file = fs_open_file(fs, id);
    if (file->named)
      release_open_file(file);
    file->identity = identity;
    file->named = true;
    file->offset = offset;
    file->flags = flags;
    file->inherited = properties & FILE_INHERITED;
    file->changed = properties & FILE_CHANGED;
    file->observed = properties & FILE_OBSERVED;
  }
  free(items);
}

static bool references_node(const Descriptor *descriptors, size_t count,
                            size_t node) {
  for (size_t i = 0; i < count; ++i)
    if (descriptors[i].active && descriptors[i].node == node)
      return true;
  return false;
}

static size_t pipe_node(uint32_t id) {
  for (size_t i = 0; i < state.fs.count; ++i)
    if (state.fs.nodes[i].pipe_id == id && state.fs.nodes[i].stat.nlink)
      return i;
  return NONE;
}

static fix_handle open_pipes(bool exec) {
  Filesystem *fs = &state.fs;
  if (!fs->next_pipe)
    return make_tree(NULL, 0);
  size_t rights_capacity = 0;
  uint32_t *rights =
      reserve(NULL, &rights_capacity, fs->count, sizeof(*rights));
  memset(rights, 0, fs->count * sizeof(*rights));
  for (size_t fd = 0; fd < fs->descriptor_count; ++fd) {
    const Descriptor *d = &fs->descriptors[fd];
    if (d->active && (!exec || !d->close_on_exec))
      rights[d->node] |= d->rights & (READ | WRITE);
  }
  fix_handle *records = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < fs->count; ++i) {
    Node *node = &fs->nodes[i];
    if (!node->pipe_id || !node->stat.nlink || !rights[i])
      continue;
    fix_handle fields[] = {fix_create_blob_i32(node->pipe_id),
                           fix_create_blob_i32(rights[i]),
                           pipe_identity(node)};
    records = reserve(records, &capacity, count + 1, sizeof(fix_handle));
    records[count++] = make_tree(fields, 3);
  }
  fix_handle result = make_tree(records, count);
  free(rights);
  free(records);
  return result;
}

static fix_handle pipe_record(Node *node, bool shared, bool pending,
                              bool changed) {
  bool tail = node->bytes.len != 0;
  size_t offset = node->pipe_offset;
  fix_handle contents;
  if (node->pipe_has_backing && !node->pipe_head && !node->pipe_chunks.len &&
      !tail) {
    contents = fix_clone(node->pipe_backing);
  } else {
    size_t stored =
        node->pipe_has_backing ? local_length(node->pipe_backing) : 0;
    size_t total = stored + node->pipe_chunks.len;
    size_t count = total - node->pipe_head + tail;
    require(count <= SIZE_MAX / sizeof(fix_handle));
    fix_handle *chunks = malloc(count * sizeof(fix_handle));
    require(chunks || !count);
    size_t added = 0;
    for (size_t i = node->pipe_head; i < total; ++i)
      chunks[added++] = i < stored
                            ? entry(node->pipe_backing, i)
                            : fix_clone(node->pipe_chunks.data[i - stored]);
    if (tail) {
      size_t start = added ? 0 : offset;
      chunks[added++] = fix_create_blob_from_range(0, node->bytes.data + start,
                                                   node->bytes.len - start);
      if (start)
        offset = 0;
    }
    contents = make_tree(chunks, added);
    free(chunks);
  }
  fix_handle fields[] = {fix_create_blob_i32(node->pipe_id),
                         fix_create_blob_i32(shared),
                         fix_create_blob_i32(pending),
                         fix_create_blob_i32(changed),
                         fix_create_blob_i64(node->pipe_size),
                         fix_create_blob_i32(offset),
                         contents, pipe_identity(node),
                         fix_create_blob_i64(node->pipe_clock)};
  return make_tree(fields, 9);
}

static void install_pipes(fix_handle records) {
  for (size_t i = 0, count = local_length(records); i < count; ++i) {
    fix_handle record = entry(records, i);
    uint32_t id = integer_field(record, 0, 4);
    if (!id) {
      fix_close(record);
      continue;
    }
    fix_handle identity = entry(record, 7);
    size_t index = pipe_node(id);
    if (index == NONE) {
      index = read_node(&state.fs, NONE, 0, NONE, false);
      state.fs.nodes[index] =
          (Node){.stat = {.ino = id, .filetype = 6, .nlink = 1},
                 .parent = NONE, .input_index = NONE,
                 .loaded = NODE_ALL, .pipe_id = id};
      if (state.fs.next_pipe < id)
        state.fs.next_pipe = id;
    }
    Node *node = &state.fs.nodes[index];
    node->inode = integer(fix_clone(identity), 8);
    if (!node->pipe_named) {
      node->pipe_identity = fix_clone(identity);
      node->pipe_named = true;
    } else {
      require(same_identity(node->pipe_identity, identity));
    }
    clear_pipe(node);
    node->pipe_size = integer_field(record, 4, 8);
    node->pipe_offset = integer_field(record, 5, 4);
    node->pipe_clock = integer_field(record, 8, 8);
    node->pipe_has_backing = node->pipe_size != 0;
    if (node->pipe_has_backing)
      node->pipe_backing = entry(record, 6);
    node->pipe_observed = false;
    node->pipe_writers_observed = false;
    node->pipe_shared = integer_field(record, 1, 4) != 0;
    node->pipe_pending = integer_field(record, 2, 4) != 0;
    node->pipe_changed = integer_field(record, 3, 4) != 0;
    fix_close(identity);
    fix_close(record);
  }
}

static void restore_mounts(fix_handle changes, fix_handle edits, bool external) {
  Filesystem *fs = &state.fs;
  size_t count = local_length(changes);
  require(fs->revision < UINT64_MAX);
  uint64_t revision = fs->revision + external;
  fix_handle *roots = NULL;
  for (size_t i = 0; i < count; ++i) {
    fix_handle change = entry(changes, i);
    size_t index = integer_field(change, 0, 4);
    require(index < fs->roots.len);
    if (external)
      fs->mount_versions[index].revision = revision;
    fix_handle replacement = entry(change, 1);
    if (index == 1 || index == 2) {
      Node *node = &fs->nodes[fs->roots.data[index]];
      node->stat.size = integer(replacement, 8);
      node->loaded |= NODE_SIZE;
    } else {
      if (!roots) {
        roots = malloc(fs->roots.len * sizeof(*roots));
        require(roots);
        memset(roots, 0, fs->roots.len * sizeof(*roots));
      }
      roots[index] = replacement;
    }
    fix_close(change);
  }
  fs->revision = revision;
  if (!roots)
    return;
  for (size_t i = 0; i < fs->roots.len; ++i) {
    if (roots[i])
      continue;
    size_t index = fs->roots.data[i];
    fix_handle descriptor = write_node(fs, index);
    if (i == 1 || i == 2) {
      load_node(fs, index, NODE_SIZE);
      fix_handle fields[] = {entry(descriptor, 0), entry(descriptor, 1),
                             entry(descriptor, 2),
                             fix_create_blob_i64(fs->nodes[index].stat.size)};
      fix_close(descriptor);
      descriptor = make_tree(fields, 4);
    }
    roots[i] = descriptor;
  }
  fix_handle snapshot = make_tree(roots, fs->roots.len);
  free(roots);
  restore_filesystem(snapshot, revision, edits);
  fix_close(snapshot);
}

static fix_handle byte_tree(const Bytes *items, size_t count) {
  fix_handle *fields = NULL;
  size_t capacity = 0;
  fields = reserve(fields, &capacity, count, sizeof(fix_handle));
  for (size_t i = 0; i < count; ++i)
    fields[i] = fix_create_blob_from_range(0, items[i].data, items[i].len);
  fix_handle result = make_tree(fields, count);
  free(fields);
  return result;
}

static bool open_location(size_t node, fix_handle fields[2]) {
  if (state.fs.nodes[node].pipe_id) {
    fields[0] = fix_create_blob_i32(DESCRIPTOR_PIPE);
    fields[1] = fix_create_blob_i32(state.fs.nodes[node].pipe_id);
    return true;
  }
  if (state.fs.nodes[node].detached_identity) {
    fields[0] = fix_create_blob_i32(DESCRIPTOR_DETACHED);
    fields[1] = detached_record(&state.fs, node);
    return true;
  }
  Bytes path = {0};
  size_t root = fs_root_path(&state.fs, node, &path);
  if (root != NONE) {
    fields[0] = fix_create_blob_i32(root);
    fields[1] = fix_create_blob_from_range(0, path.data, path.len);
  }
  free(path.data);
  return root != NONE;
}

static fix_handle current_directory(void) {
  Descriptor cwd = state.fs.cwd;
  fix_handle fields[4];
  if (!cwd.active || !open_location(cwd.node, fields))
    return make_tree(NULL, 0);
  fields[2] = fix_create_blob_i64(cwd.rights);
  fields[3] = fix_create_blob_i64(cwd.inheriting);
  return make_tree(fields, 4);
}

static fix_handle descriptor_table(void) {
  fix_handle *records = NULL;
  size_t capacity = 0;
  records = reserve(records, &capacity, state.fs.descriptor_count,
                    sizeof(fix_handle));
  for (size_t i = 0; i < state.fs.descriptor_count; ++i) {
    const Descriptor *descriptor = &state.fs.descriptors[i];
    fix_handle fields[8];
    if (!descriptor->active || descriptor->close_on_exec ||
        !open_location(descriptor->node, fields)) {
      records[i] = make_tree(NULL, 0);
    } else {
      OpenFile *file = fs_open_file(&state.fs, descriptor->file);
      fields[2] = fix_create_blob_i64(file->offset);
      fields[3] = fix_create_blob_i64(descriptor->rights);
      fields[4] = fix_create_blob_i64(descriptor->inheriting);
      fields[5] = fix_create_blob_i32(file->flags);
      fields[6] = fix_create_blob_i32(descriptor->preopen);
      fields[7] = fix_create_blob_i32(descriptor->file);
      records[i] = make_tree(fields, 8);
    }
  }
  fix_handle result = make_tree(records, state.fs.descriptor_count);
  free(records);
  return result;
}

static size_t location_node(fix_handle root_field, fix_handle location) {
  size_t root = integer(root_field, 4);
  if (root == DESCRIPTOR_PIPE) {
    size_t node = pipe_node(integer(location, 4));
    require(node != NONE);
    return node;
  }
  if (root == DESCRIPTOR_DETACHED)
    return load_detached(location);
  require(root < state.fs.roots.len);
  size_t node = state.fs.roots.data[root];
  Bytes path = blob(location);
  require(!path.len ||
          !fs_resolve(&state.fs, mount_base(root), &path, false, &node));
  free(path.data);
  return node;
}

static void install_descriptors(fix_handle table) {
  size_t count = local_length(table), capacity = 0;
  Descriptor *descriptors = reserve(NULL, &capacity, count, sizeof(Descriptor));
  memset(descriptors, 0, count * sizeof(Descriptor));
  for (size_t i = 0; i < state.fs.descriptor_count; ++i)
    fs_close_descriptor(&state.fs, i);
  fix_handle *records = all_entries(table, &count);
  for (size_t i = 0; i < count; ++i) {
    size_t length = local_length(records[i]);
    if (length) {
      require(length == 8);
      fix_handle fields[8];
      entries(records[i], 0, fields, 8);
      size_t node = location_node(fields[0], fields[1]);
      size_t file = integer(fields[7], 4);
      ++fs_open_file(&state.fs, file)->references;
      descriptors[i] = (Descriptor){.node = node,
                                    .file = file,
                                    .rights = integer(fields[3], 8),
                                    .inheriting = integer(fields[4], 8),
                                    .preopen = integer(fields[6], 4) != 0,
                                    .active = true};
      fix_close(fields[2]);
      fix_close(fields[5]);
    }
    fix_close(records[i]);
  }
  free(records);
  free(state.fs.descriptors);
  state.fs.descriptors = descriptors;
  state.fs.descriptor_count = count;
  state.fs.descriptor_cap = capacity;
  if (!guest_is_wali()) {
    for (size_t index = 3; index < state.fs.roots.len; ++index) {
      Descriptor mount = state.fs.mounts[index];
      uint32_t fd;
      if (mount.active)
        require(!fs_add_descriptor(&state.fs, mount, 3, &fd));
    }
  }
}

static fix_handle runnable(fix_handle procedure) {
  while (!fix_is_tag(procedure)) {
    fix_handle next = entry(procedure, 1);
    fix_close(procedure);
    procedure = force(next);
  }
  return procedure;
}

static fix_handle file_contents(size_t node) {
  if (state.fs.nodes[node].changed & NODE_CONTENT) {
    Bytes bytes = state.fs.nodes[node].bytes;
    return fix_create_blob_from_range(0, bytes.data, bytes.len);
  }
  fix_handle descriptor = original(&state.fs, node);
  fix_handle result = entry(descriptor, 2);
  fix_close(descriptor);
  return result;
}

static fix_handle wasm_file(fix_handle contents) {
  switch (fix_get_type(contents)) {
  case FIX_OBJECT:
    {
    fix_handle reference = fix_create_ref(contents);
    fix_close(contents);
    return reference;
    }
  case FIX_THUNK:
    return shallow(contents);
  case FIX_REF:
  case FIX_ENCODE:
    return contents;
  default:
    __builtin_unreachable();
  }
}

static fix_handle compile_wasm(fix_handle compiler, fix_handle module,
                               uint64_t size) {
  uint64_t memory = integer_field(current_input(), 0, 8);
  if (size != UINT64_MAX) {
    uint64_t units = size / (128 << 10) + (size % (128 << 10) != 0);
    memory = (512 + (units + 1) * 4) << 20;
  }
  fix_handle fields[] = {fix_create_blob_i64(memory), fix_clone(compiler),
                         module};
  fix_handle job = application(fields, 3);
  fix_advise(job, "fix::canonicalize", 17, "", 0);
  return job;
}

void flush_log(void) {
  Bytes *log = &state.fs.log;
  if (!log->len)
    return;
  fix_advise(current_input(), "fix::log", 8, log->data, (uint32_t)log->len);
  log->len = 0;
}

static fix_handle loader_input(fix_handle contents) {
  if (fix_get_type(contents) == FIX_REF) {
    fix_handle thunk = fix_create_identification_thunk(contents);
    fix_close(contents);
    return strict(thunk);
  }
  if (fix_get_type(contents) == FIX_THUNK)
    return strict(contents);
  if (fix_get_type(contents) == FIX_ENCODE &&
      fix_get_encode_type(contents) == FIX_SHALLOW) {
    fix_handle fields[] = {make_tree(&contents, 1), fix_create_blob_i64(0)};
    fix_handle range = make_tree(fields, 2);
    fix_handle thunk = fix_create_selection_thunk(range);
    fix_close(range);
    return strict(thunk);
  }
  return contents;
}

static fix_handle prepare_wasm(fix_handle compiler, size_t loader,
                               size_t libraries, fix_handle module,
                               uint64_t size) {
  fix_handle entries;
  if (libraries != NONE) {
    observe_path(&state.fs, libraries, NULL, PATH_COARSE);
    fix_handle descriptor = write_node(&state.fs, libraries);
    entries = entry(descriptor, 2);
    fix_close(descriptor);
  } else {
    entries = make_tree(NULL, 0);
  }
  fix_handle source = file_contents(loader);
  uint64_t loader_size = fix_is_data(source) ? fix_len(source) : UINT64_MAX;
  uint64_t memory = size == UINT64_MAX ? integer_field(current_input(), 0, 8)
                                     : (256ull << 20) + size * 12;
  fix_handle job[] = {
      fix_create_blob_i64(memory),
      strict(compile_wasm(compiler, wasm_file(source), loader_size)),
      loader_input(module), entries, fix_clone(compiler),
      fix_create_blob_i64(size)};
  fix_handle thunk = application(job, 6);
  fix_advise(thunk, "fix::canonicalize", 17, "", 0);
  return strict(thunk);
}

static uint32_t exec_compiler(fix_handle *result) {
  fix_handle callable = entry(current_input(), 1);
  if (fix_is_tag(callable) || local_length(callable) != 3) {
    fix_close(callable);
    return NOTSUP;
  }
  fix_handle compiler = entry(callable, 2);
  fix_handle adapter_tag = runnable(callable);
  fix_handle compiler_tag = runnable(fix_clone(compiler));
  fix_handle author = entry(adapter_tag, 0);
  fix_handle compiler_author = entry(compiler_tag, 0);
  bool trusted = fix_equals(author, compiler_author) == 1;
  fix_close(adapter_tag);
  fix_close(compiler_tag);
  fix_close(author);
  fix_close(compiler_author);
  if (!trusted) {
    fix_close(compiler);
    return NOTCAPABLE;
  }
  *result = compiler;
  return 0;
}

uint32_t flatware_load_exec(size_t node, size_t loader, size_t libraries,
                            const Bytes *path, unsigned depth, ExecImage *image) {
  fix_handle compiler;
  uint32_t error = exec_compiler(&compiler);
  if (error)
    return error;
  fix_handle source = file_contents(node);
  uint64_t size = fix_is_data(source) ? fix_len(source) : UINT64_MAX;
  if (loader != NONE) {
    fix_handle fields[] = {
        prepare_wasm(compiler, loader, libraries, source, size),
        fix_create_blob_from_range(0, path->data, path->len),
        fix_create_blob_i32(depth)};
    image->program = make_tree(fields, 3);
  } else {
    image->program = compile_wasm(compiler, wasm_file(source), size);
  }
  image->compiler = compiler;
  return 0;
}


static fix_handle continue_guest(fix_handle limit, fix_handle continuation,
                                 fix_handle reply) {
  fix_handle fields[] = {limit, continuation, reply};
  return application(fields, 3);
}

static uint64_t output_size(fix_handle root, size_t index) {
  if (!WALI_LAUNCHER)
    return integer_field(root, 3, 8);
  size_t node = state.fs.roots.data[index];
  load_node(&state.fs, node, NODE_CONTENT);
  return state.fs.nodes[node].bytes.len;
}

static bool mounts_changed_since(uint64_t revision) {
  Filesystem *fs = &state.fs;
  for (size_t i = 0; i < fs->roots.len; ++i)
    if (fs->mount_versions[i].revision > revision)
      return true;
  return false;
}

typedef struct {
  size_t child, sibling;
  uint8_t byte;
  uint64_t binding, value, members, membership_time;
} BatchPath;

typedef struct EditedDirectory EditedDirectory;

static struct {
  BatchPath *nodes;
  size_t *roots;
  EditedDirectory **mount_edits;
  size_t count, capacity;
} batch_paths;

static size_t add_batch_path(uint8_t byte, size_t sibling) {
  size_t index = ++batch_paths.count;
  batch_paths.nodes = reserve(batch_paths.nodes, &batch_paths.capacity,
                              index, sizeof(BatchPath));
  batch_paths.nodes[index - 1] = (BatchPath){.sibling = sibling, .byte = byte};
  return index;
}

static BatchPath *batch_path(size_t root, const Bytes *path, bool insert) {
  if (!batch_paths.roots) {
    if (!insert)
      return NULL;
    size_t size = state.fs.roots.len * sizeof(size_t);
    batch_paths.roots = malloc(size);
    require(batch_paths.roots);
    memset(batch_paths.roots, 0, size);
  }
  size_t index = batch_paths.roots[root];
  if (!index) {
    if (!insert)
      return NULL;
    index = add_batch_path(0, 0);
    batch_paths.roots[root] = index;
  }
  // Each trie level has at most one edge per byte value.
  for (size_t i = 0; i < path->len; ++i) {
    size_t first = batch_paths.nodes[index - 1].child, child = first;
    while (child && batch_paths.nodes[child - 1].byte != path->data[i])
      child = batch_paths.nodes[child - 1].sibling;
    if (!child) {
      if (!insert)
        return NULL;
      child = add_batch_path(path->data[i], first);
      batch_paths.nodes[index - 1].child = child;
    }
    index = child;
  }
  return &batch_paths.nodes[index - 1];
}

static void clear_batch_paths(void) {
  batch_paths.count = 0;
  if (batch_paths.roots)
    memset(batch_paths.roots, 0, state.fs.roots.len * sizeof(size_t));
}

enum { CHECK_PATHS = 16, OBSERVED_PATH = 32, WROTE_PATH = 64 };

static bool validate_paths(Bytes *flags, fix_handle transaction,
                           uint64_t revision, bool read_prefix) {
  fix_handle paths = entry(transaction, RESOURCE_PATHS);
  bool valid = true;
  for (size_t i = 0, count = local_length(paths); i < count && valid; ++i) {
    fix_handle row = entry(paths, i);
    size_t root = integer_field(row, 0, 4);
    require(root < flags->len);
    if (flags->data[root] & CHECK_PATHS) {
      unsigned access = integer_field(row, 2, 4);
      uint8_t seen = (access & (PATH_PUT | PATH_REMOVE)) ? WROTE_PATH : 0;
      flags->data[root] |= OBSERVED_PATH | seen;
      Bytes path = blob(entry(row, 1));
      const BatchPath *prior = batch_path(root, &path, false);
      if (prior && !(read_prefix && (access & PATH_READ_PREFIX))) {
        valid = prior->binding <= revision &&
                (prior->value <= revision || !(access & (PATH_VALUE | PATH_PUT)));
        if (valid && prior->members > revision) {
          valid = !(access & PATH_LIST);
          if (access & PATH_STAT)
            valid = prior->membership_time == integer_field(row, 3, 8) &&
                    prior->membership_time == integer_field(row, 4, 8);
        }
      }
      free(path.data);
    }
    fix_close(row);
  }
  fix_close(paths);
  for (size_t i = 0; i < flags->len && valid; ++i) {
    unsigned access = flags->data[i];
    if (access & CHECK_PATHS)
      valid = (access & OBSERVED_PATH) &&
              (!(access & MOUNT_WRITE) || (access & WROTE_PATH));
  }
  return valid;
}

static bool validate_mounts(Bytes *flags, fix_handle transaction,
                            uint64_t revision, bool read_prefix) {
  Filesystem *fs = &state.fs;
  require(flags->len == fs->roots.len);
  bool check_capacity = false, check_paths = false;
  for (size_t i = 0; i < flags->len; ++i) {
    if (!flags->data[i] || fs->mount_versions[i].revision <= revision)
      continue;
    if (flags->data[i] & (MOUNT_READ | MOUNT_WRITE)) {
      if (i < 3 || (flags->data[i] & MOUNT_COARSE) ||
          fs->mount_versions[i].coarse_revision > revision)
        return false;
      flags->data[i] |= CHECK_PATHS;
      check_paths = true;
      continue;
    }
    check_capacity = true;
  }
  if (check_paths && !validate_paths(flags, transaction, revision, read_prefix))
    return false;
  if (check_capacity) {
    fix_handle writes = entry(transaction, RESOURCE_WRITES);
    for (size_t i = 0, count = local_length(writes); i < count; ++i) {
      fix_handle write = entry(writes, i);
      size_t index = integer_field(write, 0, 4);
      require(index < fs->roots.len);
      bool fits = true;
      if ((flags->data[index] & MOUNT_APPEND) &&
          fs->mount_versions[index].revision > revision) {
        fix_handle suffix = entry(write, 1);
        size_t used = fs->nodes[fs->roots.data[index]].bytes.len;
        fits = local_length(suffix) <= SIZE_MAX - used;
        fix_close(suffix);
      }
      fix_close(write);
      if (!fits) {
        fix_close(writes);
        return false;
      }
    }
    fix_close(writes);
  }
  return true;
}

typedef struct {
  fix_handle descriptor;
  Bytes name;
  EditedDirectory *directory;
} EditedChild;

struct EditedDirectory {
  fix_handle descriptor;
  uint64_t membership_time;
  EditedChild *children;
  size_t count, capacity;
  bool membership_changed, update_times;
};

static EditedDirectory *edit_directory(fix_handle descriptor) {
  fix_handle contents = entry(descriptor, 2);
  if (!WALI_COHERENCE && fix_get_data_type(contents) != FIX_TREE) {
    fix_close(contents);
    return NULL;
  }
  EditedDirectory *edit = malloc(sizeof(*edit));
  require(edit);
  *edit = (EditedDirectory){.descriptor = fix_clone(descriptor)};
  size_t count = local_length(contents);
  require(count <= SIZE_MAX / sizeof(fix_handle));
  fix_handle *children = malloc(count * sizeof(*children));
  require(children || !count);
  entries(contents, 0, children, count);
  fix_close(contents);
  edit->children = reserve(NULL, &edit->capacity, count, sizeof(EditedChild));
  edit->count = count;
  for (size_t i = 0; i < count; ++i)
    edit->children[i] = (EditedChild){.descriptor = children[i]};
  free(children);
  return edit;
}

static void discard_edit(EditedDirectory *edit);

static void discard_child_edit(EditedChild *child) {
  if (child->directory)
    discard_edit(child->directory);
  free(child->name.data);
  fix_close(child->descriptor);
}

static void discard_edit(EditedDirectory *edit) {
  for (size_t i = 0; i < edit->count; ++i)
    discard_child_edit(&edit->children[i]);
  free(edit->children);
  fix_close(edit->descriptor);
  free(edit);
}

static bool stage_file_edit(EditedDirectory **edit, fix_handle descriptor,
                            const Bytes *path, size_t start, fix_handle row,
                            unsigned access) {
  if (!*edit)
    *edit = edit_directory(descriptor);
  EditedDirectory *directory = *edit;
  if (!directory)
    return false;
  size_t end = start;
  while (end < path->len && path->data[end] != '/')
    ++end;
  require(start < end);
  bool last = end == path->len;
  size_t index = 0;
  if (WALI_COHERENCE && last && (access & PATH_CREATE)) {
    index = directory->count;
  } else {
    for (; index < directory->count; ++index) {
      EditedChild *child = &directory->children[index];
      if (!child->name.data)
        child->name = blob(entry(child->descriptor, 0));
      if (bytes_equal(&child->name, path->data + start, end - start))
        break;
    }
  }
  bool found = index < directory->count;
  if (!last) {
    if (!found)
      return false;
    EditedChild *child = &directory->children[index];
    return stage_file_edit(&child->directory, child->descriptor, path, end + 1,
                           row, access);
  }
  bool remove = access & PATH_REMOVE;
  bool create = access & PATH_CREATE;
  require(!WALI_COHERENCE || (remove ? found : found != create));
  if (found)
    discard_child_edit(&directory->children[index]);
  if (remove && found) {
    --directory->count;
    memmove(directory->children + index, directory->children + index + 1,
            (directory->count - index) * sizeof(*directory->children));
  }
  if (!remove) {
    if (!found) {
      directory->children = reserve(directory->children, &directory->capacity,
                                    ++directory->count,
                                    sizeof(*directory->children));
      directory->membership_changed = true;
    }
    directory->children[index] = (EditedChild){.descriptor = entry(row, 3)};
  }
  if (create || remove) {
    directory->membership_changed = true;
    directory->update_times = true;
    directory->membership_time = integer_field(row, remove ? 3 : 4, 8);
  }
  return true;
}

static fix_handle finish_directory(EditedDirectory *edit) {
  fix_handle *children = malloc(edit->count * sizeof(*children));
  require(children || !edit->count);
  for (size_t i = 0; i < edit->count; ++i) {
    EditedChild *child = &edit->children[i];
    if (child->directory) {
      children[i] = finish_directory(child->directory);
      fix_close(child->descriptor);
    } else {
      children[i] = child->descriptor;
    }
    free(child->name.data);
  }
  fix_handle metadata = entry(edit->descriptor, 1);
  if (edit->membership_changed) {
    Stat stat = read_stat(metadata);
    fix_close(metadata);
    stat.size = edit->count;
    if (edit->update_times)
      stat.mtim = stat.ctim = edit->membership_time;
    metadata = write_stat(&stat);
  }
  fix_handle fields[] = {entry(edit->descriptor, 0), metadata,
                         make_tree(children, edit->count)};
  free(children);
  free(edit->children);
  fix_close(edit->descriptor);
  free(edit);
  return make_tree(fields, 3);
}

static void publish_mount_edits(void) {
  if (!batch_paths.mount_edits)
    return;
  Filesystem *fs = &state.fs;
  fix_handle current = filesystem_snapshot();
  fix_handle *roots = malloc(fs->roots.len * sizeof(*roots));
  require(roots);
  entries(current, 0, roots, fs->roots.len);
  fix_close(current);
  for (size_t i = 0; i < fs->roots.len; ++i) {
    if (batch_paths.mount_edits[i]) {
      fix_close(roots[i]);
      roots[i] = finish_directory(batch_paths.mount_edits[i]);
    }
  }
  fix_handle snapshot = make_tree(roots, fs->roots.len);
  free(roots);
  fix_close(fs->snapshot);
  fs->snapshot = snapshot;
  free(batch_paths.mount_edits);
  batch_paths.mount_edits = NULL;
}

static bool commit_paths(fix_handle paths, size_t root, bool replay,
                         fix_handle *descriptor) {
  bool changed = false;
  EditedDirectory *local_edit = NULL;
  EditedDirectory **edit = &local_edit;
  if (replay && WALI_COHERENCE) {
    if (!batch_paths.mount_edits) {
      size_t count = state.fs.roots.len;
      require(count <= SIZE_MAX / sizeof(*batch_paths.mount_edits));
      size_t bytes = count * sizeof(*batch_paths.mount_edits);
      batch_paths.mount_edits = malloc(bytes);
      require(batch_paths.mount_edits);
      memset(batch_paths.mount_edits, 0, bytes);
    }
    edit = &batch_paths.mount_edits[root];
  }
  for (size_t i = 0, count = local_length(paths); i < count; ++i) {
    fix_handle row = entry(paths, i);
    unsigned access = integer_field(row, 2, 4);
    if (integer_field(row, 0, 4) == root &&
        (access & (PATH_PUT | PATH_REMOVE | PATH_MEMBERS))) {
      Bytes path = blob(entry(row, 1));
      if (access & (PATH_PUT | PATH_REMOVE)) {
        changed = true;
        if (replay && !stage_file_edit(edit, *descriptor, &path, 0, row, access)) {
          require(!WALI_COHERENCE);
          if (local_edit)
            discard_edit(local_edit);
          fix_close(*descriptor);
          *descriptor = 0;
          free(path.data);
          fix_close(row);
          return false;
        }
      }
      if (WALI_COHERENCE) {
        BatchPath *prior = batch_path(root, &path, true);
        uint64_t revision = state.fs.revision + 1;
        if (access & (PATH_CREATE | PATH_REMOVE))
          prior->binding = revision;
        if (access & PATH_PUT)
          prior->value = revision;
        if (access & PATH_MEMBERS) {
          prior->members = revision;
          prior->membership_time = integer_field(row, 3, 8);
        }
      }
      free(path.data);
    }
    fix_close(row);
  }
  if (local_edit) {
    fix_close(*descriptor);
    *descriptor = finish_directory(local_edit);
  }
  return changed;
}

static void commit_mounts(const Bytes *flags, fix_handle writes,
                          fix_handle result, uint64_t origin, bool has_peers) {
  Filesystem *fs = &state.fs;
  require(flags->len == fs->roots.len);
  size_t count = local_length(writes);
  if (!count)
    return;
  fix_handle current = filesystem_snapshot();
  fix_handle *roots = malloc(fs->roots.len * sizeof(fix_handle));
  require(roots);
  entries(current, 0, roots, fs->roots.len);
  fix_close(current);
  require(fs->revision < UINT64_MAX);
  uint64_t revision = fs->revision + 1;
  for (size_t i = 0; i < count; ++i) {
    fix_handle write = entry(writes, i);
    size_t index = integer_field(write, 0, 4);
    require(index < fs->roots.len);
    fix_handle replacement;
    if (flags->data[index] & MOUNT_APPEND) {
      require(index == 1 || index == 2);
      fix_handle suffix = force(entry(write, 1));
      size_t size = local_length(suffix);
      uint64_t start = output_size(roots[index], index);
      require(size <= SIZE_MAX - start);
      if (WALI_LAUNCHER) {
        Bytes *output = &fs->nodes[fs->roots.data[index]].bytes;
        bytes_resize(output, start + size);
        require(fix_access_blob(suffix, 0, output->data + start, size) == size);
      }
      fix_close(suffix);
      fix_handle fields[] = {entry(roots[index], 0), entry(roots[index], 1),
                             entry(roots[index], 2),
                             fix_create_blob_i64(start + size)};
      replacement = make_tree(fields, 4);
    } else {
      require(flags->data[index] & MOUNT_WRITE);
      MountVersion *version = &fs->mount_versions[index];
      bool replay = version->revision > origin;
      replacement = replay ? fix_clone(roots[index]) : entry(write, 1);
      if ((WALI_COHERENCE && has_peers) || replay) {
        fix_handle paths = entry(result, RESOURCE_PATHS);
        bool fine = index >= 3 && !(flags->data[index] & MOUNT_COARSE) &&
                    commit_paths(paths, index, replay, &replacement);
        fix_close(paths);
        if (!fine) {
          if (!WALI_COHERENCE && replay) {
            if (replacement)
              fix_close(replacement);
            replacement = entry(write, 1);
          } else {
            require(!replay);
            version->coarse_revision = revision;
          }
        }
      }
    }
    fix_close(roots[index]);
    roots[index] = replacement;
    fs->mount_versions[index].revision = revision;
    fix_close(write);
  }
  fix_handle snapshot = make_tree(roots, fs->roots.len);
  free(roots);
  fix_close(fs->snapshot);
  fs->snapshot = snapshot;
  fs->revision = revision;
}

static void commit_filesystem_transaction(fix_handle result, uint64_t origin, bool has_peers) {
  Bytes flags = blob(entry(result, RESOURCE_ACCESSES));
  fix_handle writes = entry(result, RESOURCE_WRITES);
  commit_mounts(&flags, writes, result, origin, has_peers);
  fix_close(writes);
  free(flags.data);
}
typedef struct {
  fix_handle identity, value;
  uint64_t revision, writer_revision;
  size_t references, writers;
  size_t next;
  uint32_t hash;
  bool external;
} SharedResource;

typedef struct {
  SharedResource *items;
  size_t count, capacity;
  size_t *buckets, bucket_count;
} SharedResources;

enum ProcessState { PROCESS_LOAD, PROCESS_JOB, PROCESS_RESUME, PROCESS_POLL,
                    PROCESS_RELAY, PROCESS_SELF, PROCESS_EXITED };

typedef struct {
  size_t from, own_begin, own_end;
} NamespaceView;

typedef struct {
  PidRange *data;
  size_t len, capacity;
} PidRanges;

typedef struct {
  int32_t target;
  uint32_t number, sender, signal;
} Signal;

typedef struct {
  fix_handle task, data, pipes, files, subtree, names;
  uint64_t revision;
  PidRanges leases;
  Signal *signals;
  size_t signal_count, signal_capacity, signals_sent;
  uint32_t inode_sequence, pid, ppid, pgid, status, spawn, spawn_end;
  enum ProcessState state;
  enum ProcessEffect relay;
  uint8_t terminating_signal;
  bool execed, yielded;
  NamespaceView namespace;
} Process;

typedef struct {
  SharedResources files, pipes, detached;
  uint64_t detached_revision, time;
  fix_handle *namespace_edits;
  size_t namespace_base, namespace_count, namespace_capacity;
  fix_handle inodes;
} Resources;

typedef struct {
  Process **data;
  fix_handle *jobs;
  size_t count, capacity, job_capacity;
  uint64_t deadline;
} ProcessWave;

typedef struct {
  fix_handle *data, *keys;
  size_t len, capacity, key_capacity;
} Records;

typedef struct {
  Process **processes;
  size_t count, capacity;
  Process *self;
  Resources resources;
  PidRanges leases, free_pids, escaped;
  uint32_t next_pid;
  fix_handle *orphans, *retired;
  size_t orphan_count, orphan_capacity, retired_count, retired_capacity;
  Records outgoing;
  ProcessWave wave;
  bool active, terminate;
} Owner;

static Owner owner;

static void commit_names(Resources *resources, fix_handle edits) {
  size_t count = local_length(edits);
  if (!count)
    return;
  size_t offset = resources->namespace_count - resources->namespace_base;
  resources->namespace_edits = reserve(resources->namespace_edits,
                                          &resources->namespace_capacity,
                                          offset + count, sizeof(fix_handle));
  entries(edits, 0, resources->namespace_edits + offset, count);
  resources->namespace_count += count;
}

static fix_handle names_since(const Resources *resources,
                               NamespaceView view) {
  size_t count = resources->namespace_count - view.from;
  fix_handle *edits = malloc(count * sizeof(fix_handle));
  require(edits || !count);
  size_t added = 0;
  for (size_t i = view.from; i < resources->namespace_count; ++i)
    if (i < view.own_begin || i >= view.own_end)
      edits[added++] =
          fix_clone(resources->namespace_edits[i - resources->namespace_base]);
  fix_handle result = make_tree(edits, added);
  free(edits);
  return result;
}

static uint32_t identity_hash(fix_handle identity) {
  Bytes bytes = blob(fix_clone(identity));
  uint32_t hash = bytes_hash(bytes.data, bytes.len, 0);
  free(bytes.data);
  return hash;
}

static void index_resource(SharedResources *resources, size_t index) {
  SharedResource *resource = &resources->items[index];
  size_t bucket = resource->hash & (resources->bucket_count - 1);
  resource->next = resources->buckets[bucket];
  resources->buckets[bucket] = index + 1;
}

static void rebuild_index(SharedResources *resources) {
  size_t old_count = resources->bucket_count;
  size_t count = old_count ? old_count : 16;
  while (resources->count > count / 2) {
    require(count <= SIZE_MAX / sizeof(size_t) / 2);
    count *= 2;
  }
  if (count != old_count) {
    free(resources->buckets);
    resources->buckets = malloc(count * sizeof(size_t));
    require(resources->buckets);
    resources->bucket_count = count;
  }
  memset(resources->buckets, 0, count * sizeof(size_t));
  for (size_t i = 0; i < resources->count; ++i)
    index_resource(resources, i);
}

static SharedResource *find_hashed_resource(SharedResources *resources,
                                            fix_handle identity, uint32_t hash) {
  if (!resources->count)
    return NULL;
  size_t bucket = hash & (resources->bucket_count - 1);
  for (size_t index = resources->buckets[bucket]; index;) {
    SharedResource *resource = &resources->items[index - 1];
    if (resource->hash == hash && same_identity(resource->identity, identity))
      return resource;
    index = resource->next;
  }
  return NULL;
}

static SharedResource *find_resource(SharedResources *resources,
                                     fix_handle identity) {
  if (!resources->count)
    return NULL;
  return find_hashed_resource(resources, identity, identity_hash(identity));
}

static fix_handle latest_detached(SharedResources *detached, fix_handle target) {
  fix_handle identity = entry(target, 0);
  SharedResource *resource = find_resource(detached, identity);
  fix_close(identity);
  if (resource) {
    fix_close(target);
    return fix_clone(resource->value);
  }
  return target;
}

static fix_handle rebase_location(fix_handle record, fix_handle edits,
                                  SharedResources *detached) {
  size_t count = local_length(record);
  if (!count)
    return record;
  size_t root = integer_field(record, 0, 4);
  if (root == DESCRIPTOR_PIPE)
    return record;
  Bytes path = {0};
  fix_handle target;
  if (root == DESCRIPTOR_DETACHED) {
    target = entry(record, 1);
  } else {
    path = blob(entry(record, 1));
    target = rebase_path(&root, &path, edits);
  }
  fix_handle fields[8];
  require(count >= 2 && count <= 8);
  entries(record, 2, fields + 2, count - 2);
  fields[0] = fix_create_blob_i32(root);
  fields[1] = target ? latest_detached(detached, target)
                     : fix_create_blob_from_range(0, path.data, path.len);
  free(path.data);
  fix_close(record);
  return make_tree(fields, count);
}

static fix_handle rebase_descriptor_table(fix_handle table, fix_handle edits,
                                          SharedResources *detached) {
  size_t count = local_length(table);
  fix_handle *records = malloc(count * sizeof(fix_handle));
  require(records || !count);
  for (size_t i = 0; i < count; ++i)
    records[i] = rebase_location(entry(table, i), edits, detached);
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static SharedResource *store_resource(SharedResources *resources,
                                      fix_handle record,
                                      uint32_t identity_field, bool changed) {
  fix_handle identity = entry(record, identity_field);
  uint32_t hash = identity_hash(identity);
  SharedResource *resource = find_hashed_resource(resources, identity, hash);
  uint64_t revision = state.fs.revision;
  if (changed) {
    require(revision < UINT64_MAX);
    revision = ++state.fs.revision;
  }
  if (!resource) {
    resources->items =
        reserve(resources->items, &resources->capacity, resources->count + 1,
                sizeof(SharedResource));
    resource = &resources->items[resources->count++];
    *resource = (SharedResource){.identity = identity, .value = record,
                                 .revision = revision, .hash = hash};
    if (resources->count > resources->bucket_count / 2)
      rebuild_index(resources);
    else
      index_resource(resources, resources->count - 1);
    return resource;
  }
  fix_close(identity);
  if (changed) {
    resource->revision = revision;
    fix_close(resource->value);
    resource->value = record;
  } else {
    fix_close(record);
  }
  return resource;
}

static void commit_detached(Resources *resources, fix_handle records) {
  for (size_t i = 0, count = local_length(records); i < count; ++i) {
    fix_handle record = entry(records, i);
    if (integer_field(record, 2, 4)) {
      store_resource(&resources->detached, record, 0, true);
      resources->detached_revision = state.fs.revision;
    } else {
      fix_close(record);
    }
  }
}

static fix_handle detached_since(const Resources *resources,
                                 uint64_t revision) {
  fix_handle *records = NULL;
  size_t count = 0, capacity = 0;
  if (resources->detached_revision > revision) {
    for (size_t i = 0; i < resources->detached.count; ++i) {
      const SharedResource *resource = &resources->detached.items[i];
      if (resource->revision > revision) {
        records = reserve(records, &capacity, count + 1, sizeof(*records));
        records[count++] = fix_clone(resource->value);
      }
    }
  }
  fix_handle changes = make_tree(records, count);
  free(records);
  return changes;
}

static void store_resources(SharedResources *resources, fix_handle records,
                            uint32_t identity_field, bool changes) {
  size_t count;
  fix_handle *items = all_entries(records, &count);
  for (size_t i = 0; i < count; ++i) {
    bool changed = changes &&
                   (identity_field == 7 ||
                    (integer_field(items[i], 4, 4) & FILE_CHANGED));
    store_resource(resources, items[i], identity_field, changed);
  }
  free(items);
}

static bool valid_resources(SharedResources *resources, fix_handle records,
                            size_t identity_field, uint64_t revision) {
  for (size_t i = 0, count = local_length(records); i < count; ++i) {
    fix_handle record = entry(records, i);
    fix_handle identity = entry(record, identity_field);
    SharedResource *resource = find_resource(resources, identity);
    fix_close(identity);
    fix_close(record);
    if (resource && resource->revision > revision)
      return false;
  }
  return true;
}

static bool valid_pipes(SharedResources *pipes, fix_handle records,
                         uint64_t revision) {
  for (size_t i = 0, count = local_length(records); i < count; ++i) {
    fix_handle record = entry(records, i);
    fix_handle identity = entry(record, 0);
    unsigned access = integer_field(record, 1, 4);
    SharedResource *pipe = find_resource(pipes, identity);
    fix_close(identity);
    fix_close(record);
    if (pipe && (((access & PIPE_CONTENTS) && pipe->revision > revision) ||
                 ((access & PIPE_WRITERS) && pipe->writer_revision > revision)))
      return false;
  }
  return true;
}

static bool valid_transaction(Resources *resources, fix_handle transaction,
                              fix_handle detached, uint64_t revision,
                              bool read_prefix) {
  if (revision == state.fs.revision)
    return true;
  Bytes flags = blob(entry(transaction, RESOURCE_ACCESSES));
  fix_handle files = entry(transaction, RESOURCE_FILES);
  fix_handle pipes = entry(transaction, RESOURCE_PIPE_ACCESSES);
  read_prefix = read_prefix && (!detached || !local_length(detached));
  bool valid = validate_mounts(&flags, transaction, revision, read_prefix) &&
               valid_resources(&resources->files, files, 1, revision) &&
               valid_pipes(&resources->pipes, pipes, revision) &&
               (!detached ||
                valid_resources(&resources->detached, detached, 0, revision));
  free(flags.data);
  fix_close(files);
  fix_close(pipes);
  return valid;
}

static void commit_transaction(Resources *resources,
                               fix_handle transaction, uint64_t origin, bool has_peers) {
  uint64_t time = integer_field(transaction, RESOURCE_TIME, 8);
  if (resources->time < time)
    resources->time = time;
  commit_filesystem_transaction(transaction, origin, has_peers);
  fix_handle files = entry(transaction, RESOURCE_FILES);
  fix_handle pipes = entry(transaction, RESOURCE_PIPES);
  store_resources(&resources->files, files, 1, true);
  store_resources(&resources->pipes, pipes, 7, true);
  fix_close(files);
  fix_close(pipes);
}

static void change_writers(Resources *resources, fix_handle from,
                           fix_handle to, bool add) {
  size_t from_count, to_count, writer_count = 0;
  fix_handle *sources = all_entries(from, &from_count);
  fix_handle *writers = all_entries(to, &to_count);
  for (size_t i = 0; i < to_count; ++i) {
    fix_handle fields[3];
    entries(writers[i], 0, fields, 3);
    fix_close(writers[i]);
    fix_close(fields[0]);
    if (integer(fields[1], 4) & WRITE)
      writers[writer_count++] = fields[2];
    else
      fix_close(fields[2]);
  }
  for (size_t i = 0; i < from_count; ++i) {
    fix_handle fields[3];
    entries(sources[i], 0, fields, 3);
    fix_close(sources[i]);
    fix_close(fields[0]);
    fix_handle identity = fields[2];
    if (integer(fields[1], 4) & WRITE) {
      bool kept = false;
      for (size_t j = 0; j < writer_count && !kept; ++j)
        kept = same_identity(writers[j], identity);
      if (!kept) {
        SharedResource *pipe = find_resource(&resources->pipes, identity);
        require(pipe && (add || pipe->writers));
        size_t prior = pipe->writers;
        pipe->writers = add ? pipe->writers + 1 : pipe->writers - 1;
        if (prior < 2 || pipe->writers < 2) {
          require(state.fs.revision < UINT64_MAX);
          pipe->writer_revision = ++state.fs.revision;
        }
      }
    }
    fix_close(identity);
  }
  for (size_t i = 0; i < writer_count; ++i)
    fix_close(writers[i]);
  free(sources);
  free(writers);
}

static void reference_resources(SharedResources *resources, fix_handle records,
                                uint32_t identity_field, bool add) {
  size_t count;
  fix_handle *items = all_entries(records, &count);
  for (size_t i = 0; i < count; ++i) {
    fix_handle identity = entry(items[i], identity_field);
    SharedResource *resource = find_resource(resources, identity);
    require(resource && (add || resource->references));
    resource->references = add ? resource->references + 1
                                : resource->references - 1;
    fix_close(identity);
    fix_close(items[i]);
  }
  free(items);
}

static void set_process_resources(Resources *resources, Process *process,
                                  fix_handle pipes, fix_handle files) {
  if (fix_equals(pipes, process->pipes) == 1 &&
      fix_equals(files, process->files) == 1) {
    fix_close(pipes);
    fix_close(files);
    return;
  }
  store_resources(&resources->files, files, 1, false);
  change_writers(resources, process->pipes, pipes, false);
  change_writers(resources, pipes, process->pipes, true);
  reference_resources(&resources->pipes, process->pipes, 2, false);
  reference_resources(&resources->files, process->files, 1, false);
  reference_resources(&resources->pipes, pipes, 2, true);
  reference_resources(&resources->files, files, 1, true);
  fix_close(process->pipes);
  fix_close(process->files);
  process->pipes = pipes;
  process->files = files;
}
static fix_handle process_resources(Resources *resources,
                                    const Process *process, bool pipe) {
  size_t count;
  fix_handle *records = all_entries(pipe ? process->pipes : process->files,
                                    &count);
  for (size_t i = 0; i < count; ++i) {
    fix_handle record[3];
    entries(records[i], 0, record, pipe ? 3 : 2);
    fix_close(records[i]);
    fix_handle identity = record[pipe ? 2 : 1];
    SharedResource *resource =
        find_resource(pipe ? &resources->pipes : &resources->files, identity);
    require(resource);
    fix_handle fields[9];
    uint32_t length = pipe ? 9 : 5;
    fields[0] = record[0];
    entries(resource->value, 1, fields + 1, length - 1);
    if (pipe) {
      fix_close(fields[2]);
      fix_close(fields[3]);
      size_t own_writer = !!(integer(record[1], 4) & WRITE);
      fields[2] = fix_create_blob_i32(resource->writers > own_writer ||
                                      resource->external);
      fields[3] = fix_create_blob_i32(0);
    } else {
      fix_close(fields[4]);
      fields[4] = fix_create_blob_i32(FILE_INHERITED);
    }
    records[i] = make_tree(fields, length);
    fix_close(identity);
  }
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static void close_process_task(Process *process) {
  if (process->task)
    fix_close(process->task);
  if (process->data)
    fix_close(process->data);
  process->task = process->data = 0;
}

static enum ProcessState executable_state(fix_handle program) {
  return fix_is_object(program) && fix_get_data_type(program) == FIX_TREE
             ? PROCESS_LOAD : PROCESS_JOB;
}

static enum ProcessState job_state(fix_handle job) {
  fix_handle closure = entry(job, 1);
  fix_handle program = entry(closure, 1);
  enum ProcessState state = executable_state(program);
  fix_close(program);
  fix_close(closure);
  return state;
}

static fix_handle script_arguments(fix_handle *script, fix_handle path,
                                   fix_handle arguments) {
  size_t count = local_length(arguments);
  size_t trailing = count ? count - 1 : 0;
  bool option = fix_len(script[1]) != 0;
  require(trailing <= SIZE_MAX / sizeof(fix_handle) - 3);
  size_t total = trailing + 2 + option;
  fix_handle *next = malloc(total * sizeof(*next));
  require(next);
  size_t at = 0;
  next[at++] = script[0];
  if (option)
    next[at++] = script[1];
  else
    fix_close(script[1]);
  next[at++] = path;
  if (trailing)
    entries(arguments, 1, next + at, trailing);
  fix_handle result = make_tree(next, total);
  free(next);
  return result;
}

static fix_handle loader_script(fix_handle result) {
  if (!fix_is_tag(result) || local_length(result) != 3)
    return 0;
  fix_handle kind = entry(result, 2);
  fix_handle marker = fix_create_blob_from_range(0, "Script", 6);
  bool script = fix_equals(kind, marker) == 1;
  fix_close(marker);
  fix_close(kind);
  return script ? entry(result, 1) : 0;
}

static void free_resources(SharedResources *resources) {
  for (size_t i = 0; i < resources->count; ++i) {
    fix_close(resources->items[i].identity);
    fix_close(resources->items[i].value);
  }
  free(resources->items);
  free(resources->buckets);
}

typedef struct {
  uint64_t revision;
  size_t names;
} TransactionOrigin;

static TransactionOrigin transaction_origin(const Resources *resources) {
  return (TransactionOrigin){state.fs.revision, resources->namespace_count};
}

static bool publish_resources(Resources *resources, fix_handle transaction,
                              uint64_t revision, size_t namespace_base,
                              bool has_peers, bool read_prefix,
                              NamespaceView *namespace, bool *refresh) {
  fix_handle detached = entry(transaction, RESOURCE_DETACHED);
  bool valid = !WALI_COHERENCE ||
               valid_transaction(resources, transaction, detached, revision, read_prefix);
  fix_handle inodes = 0;
  if (valid) {
    fix_handle edits = entry(transaction, RESOURCE_INODES);
    inodes = inode_apply(resources->inodes, edits);
    fix_close(edits);
  }
  if (inodes) {
    fix_close(resources->inodes);
    resources->inodes = inodes;
    *refresh = mounts_changed_since(revision) || resources->detached_revision > revision;
    commit_transaction(resources, transaction, revision, has_peers);
    *namespace = (NamespaceView){.from = namespace_base,
                                 .own_begin = resources->namespace_count};
    fix_handle names = entry(transaction, RESOURCE_NAMES);
    commit_names(resources, names);
    fix_close(names);
    commit_detached(resources, detached);
    namespace->own_end = resources->namespace_count;
  }
  fix_close(detached);
  return inodes != 0;
}

static bool plain_tree(fix_handle value) {
  return fix_is_object(value) && fix_get_data_type(value) == FIX_TREE &&
         !fix_is_tag(value);
}

static void close_handle(fix_handle value) {
  if (value)
    fix_close(value);
}

static fix_handle concat_trees(fix_handle first, fix_handle second) {
  size_t before = local_length(first), after = local_length(second);
  if (!after) {
    fix_close(second);
    return first;
  }
  if (!before) {
    fix_close(first);
    return second;
  }
  require(before + after <= SIZE_MAX / sizeof(fix_handle));
  fix_handle *items = malloc((before + after) * sizeof(fix_handle));
  require(items);
  entries(first, 0, items, before);
  entries(second, 0, items + before, after);
  fix_close(first);
  fix_close(second);
  fix_handle result = make_tree(items, before + after);
  free(items);
  return result;
}

static fix_handle unseen_names(const Process *process) {
  fix_handle extra = process->names ? fix_clone(process->names)
                                    : make_tree(NULL, 0);
  return concat_trees(extra, names_since(&owner.resources, process->namespace));
}

static void add_range(PidRanges *ranges, PidRange range) {
  if (range.begin == range.end)
    return;
  ranges->data = reserve(ranges->data, &ranges->capacity, ranges->len + 1,
                         sizeof(PidRange));
  ranges->data[ranges->len++] = range;
}

static bool in_ranges(const PidRanges *ranges, uint32_t target) {
  for (size_t i = 0; i < ranges->len; ++i)
    if (target >= ranges->data[i].begin && target < ranges->data[i].end)
      return true;
  return false;
}

static fix_handle range_blob(const PidRange *ranges, size_t count) {
  return fix_create_blob_from_range(0, ranges, count * sizeof(PidRange));
}

static void read_ranges(PidRanges *ranges, fix_handle value) {
  Bytes bytes = blob(value);
  require(bytes.len % sizeof(PidRange) == 0);
  for (size_t offset = 0; offset < bytes.len; offset += sizeof(PidRange)) {
    PidRange range;
    memcpy(&range, bytes.data + offset, sizeof(range));
    add_range(ranges, range);
  }
  free(bytes.data);
}

enum { ROOT_LEASE = 1 << 16, CHILD_LEASE = 1024, MINIMUM_LEASE = 16 };

static PidRange take_lease(void) {
  if (owner.free_pids.len)
    return owner.free_pids.data[--owner.free_pids.len];
  uint32_t count;
  if (WALI_LAUNCHER) {
    count = (uint32_t)INT32_MAX + 1 - owner.next_pid;
    if (count > ROOT_LEASE)
      count = ROOT_LEASE;
    PidRange range = {owner.next_pid, owner.next_pid + count};
    owner.next_pid += count;
    return range;
  }
  count = (spawn_end - spawn_pid) / 2;
  if (count > CHILD_LEASE)
    count = CHILD_LEASE;
  if (count < MINIMUM_LEASE)
    count = spawn_end - spawn_pid;
  if (count < MINIMUM_LEASE)
    return (PidRange){0, 0};
  PidRange range = {spawn_pid, spawn_pid + count};
  spawn_pid += count;
  return range;
}

static bool grant_lease(Process *process) {
  PidRange range = take_lease();
  if (range.begin == range.end)
    return false;
  process->spawn = range.begin;
  process->spawn_end = range.end;
  add_range(&process->leases, range);
  return true;
}

static void release_lease(Process *process) {
  if (process->spawn_end - process->spawn >= MINIMUM_LEASE)
    add_range(&owner.free_pids, (PidRange){process->spawn, process->spawn_end});
  process->spawn = process->spawn_end;
}

static Process *add_process(uint32_t child, uint32_t parent, uint32_t group,
                            enum ProcessState initial, fix_handle task,
                            fix_handle data) {
  Process *process = malloc(sizeof(*process));
  require(process);
  *process = (Process){.pid = child, .ppid = parent, .pgid = group,
                       .state = initial, .task = task, .data = data,
                       .revision = state.fs.revision};
  if (initial != PROCESS_EXITED) {
    process->pipes = make_tree(NULL, 0);
    process->files = make_tree(NULL, 0);
  }
  owner.processes = reserve(owner.processes, &owner.capacity, owner.count + 1,
                            sizeof(Process *));
  owner.processes[owner.count++] = process;
  return process;
}

static void free_process(Process *process) {
  close_process_task(process);
  close_handle(process->pipes);
  close_handle(process->files);
  close_handle(process->subtree);
  close_handle(process->names);
  free(process->leases.data);
  free(process->signals);
  free(process);
}

static void remove_process(Process *process) {
  size_t i = 0;
  while (owner.processes[i] != process)
    ++i;
  memmove(owner.processes + i, owner.processes + i + 1,
          (--owner.count - i) * sizeof(Process *));
  free_process(process);
}

static bool is_self(uint32_t target) { return !WALI_LAUNCHER && target == pid; }

static bool adopts_orphans(void) { return WALI_LAUNCHER || pid == 1; }

static bool is_child(const Process *process) {
  return process != owner.self;
}

static bool has_children(void) {
  return owner.count > (owner.self != NULL);
}

static uint32_t child_status(const Process *child) {
  return child->terminating_signal ? child->terminating_signal
                                   : (child->status & 255u) << 8;
}

static void store_live_pipes(fix_handle manifest) {
  for (size_t i = 0, count = local_length(manifest); i < count; ++i) {
    fix_handle record = entry(manifest, i);
    size_t node = pipe_node(integer_field(record, 0, 4));
    fix_close(record);
    require(node != NONE);
    store_resource(&owner.resources.pipes,
                   pipe_record(&state.fs.nodes[node], true, false, false), 7,
                   false);
  }
}

static void exit_process(Process *process, uint32_t status) {
  close_process_task(process);
  process->state = PROCESS_EXITED;
  process->status = status;
  release_lease(process);
  set_process_resources(&owner.resources, process, make_tree(NULL, 0),
                        make_tree(NULL, 0));
  fix_close(process->pipes);
  fix_close(process->files);
  process->pipes = process->files = 0;
  close_handle(process->subtree);
  process->subtree = 0;
  process->signal_count = process->signals_sent = 0;
  if (!WALI_LAUNCHER)
    wali_queue_sigchld(true);
}

static bool member_matches(const Signal *signal, uint32_t target,
                           uint32_t group) {
  if (signal->target > 0)
    return target == signal->number;
  if (signal->target == -1)
    return target != 1 && target != signal->sender;
  return group == signal->number;
}

static Member *subtree_members(const Process *process, size_t *count) {
  *count = 0;
  if (!process->subtree)
    return NULL;
  Bytes bytes = blob(fix_clone(process->subtree));
  require(bytes.len % sizeof(Member) == 0);
  *count = bytes.len / sizeof(Member);
  return (Member *)bytes.data;
}

static bool subtree_matches(const Process *process, const Signal *signal) {
  size_t count;
  Member *members = subtree_members(process, &count);
  bool found = false;
  for (size_t i = 0; i < count && !found; ++i)
    found = members[i].pid != process->pid &&
            member_matches(signal, members[i].pid, members[i].pgid);
  free(members);
  return found;
}

static bool has_descendants(const Process *process) {
  size_t count;
  free(subtree_members(process, &count));
  return count > 1;
}

static void queue_signal(Process *process, const Signal *signal) {
  process->signals = reserve(process->signals, &process->signal_capacity,
                             process->signal_count + 1, sizeof(Signal));
  process->signals[process->signal_count++] = *signal;
}

static bool deliver_signal(const Signal *signal) {
  bool found = false;
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!is_child(process))
      continue;
    bool own = member_matches(signal, process->pid, process->pgid);
    bool below = process->state < PROCESS_EXITED &&
                 subtree_matches(process, signal);
    found |= own || below;
    if ((!own && !below) || signal->signal != WALI_SIGKILL ||
        process->state == PROCESS_EXITED || (!below && !process->ppid))
      continue;
    if (own && process->ppid && !has_descendants(process)) {
      process->terminating_signal = WALI_SIGKILL;
      exit_process(process, 0);
    } else {
      queue_signal(process, signal);
    }
  }
  if (!WALI_LAUNCHER && member_matches(signal, pid, pgid)) {
    found = true;
    owner.terminate |= signal->signal == WALI_SIGKILL && ppid;
  }
  return found;
}

static Process *pid_owner(uint32_t target) {
  for (size_t i = 0; i < owner.count; ++i)
    if (is_child(owner.processes[i]) && owner.processes[i]->pid == target)
      return owner.processes[i];
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (is_child(process) && process->state < PROCESS_EXITED &&
        in_ranges(&process->leases, target))
      return process;
  }
  return NULL;
}

static bool owns_pid(uint32_t target) {
  return WALI_LAUNCHER || (in_ranges(&owner.leases, target) &&
                           !in_ranges(&owner.escaped, target));
}

static bool routes_locally(uint32_t target) {
  return is_self(target) || pid_owner(target) || owns_pid(target);
}

static bool route_signal(const Signal *signal, bool *found) {
  if (signal->target == -1 ? !WALI_LAUNCHER : !routes_locally(signal->number))
    return false;
  *found = deliver_signal(signal);
  return true;
}

static int32_t member_group(const Process *process, uint32_t target) {
  if (process->pid == target)
    return process->pgid;
  size_t count;
  Member *members = subtree_members(process, &count);
  int32_t group = -3;
  for (size_t i = 0; i < count; ++i)
    if (members[i].pid == target)
      group = members[i].pgid;
  free(members);
  return group;
}

static int32_t local_group(uint32_t target, bool *relay) {
  *relay = false;
  if (is_self(target))
    return pgid;
  Process *process = pid_owner(target);
  if (process)
    return member_group(process, target);
  *relay = !owns_pid(target);
  return -3;
}

static int group_known(uint32_t group) {
  if (!WALI_LAUNCHER && group == pgid)
    return 1;
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!is_child(process))
      continue;
    size_t count;
    Member *members = subtree_members(process, &count);
    bool found = process->pgid == group;
    for (size_t j = 0; j < count && !found; ++j)
      found = members[j].pid != process->pid && members[j].pgid == group;
    free(members);
    if (found)
      return 1;
  }
  return routes_locally(group) ? 0 : -1;
}

static fix_handle subtree_blob(void) {
  Member *members = NULL;
  size_t count = 0, capacity = 0;
  members = reserve(members, &capacity, 1, sizeof(Member));
  members[count++] = (Member){pid, pgid};
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!is_child(process) || process->state == PROCESS_EXITED)
      continue;
    size_t length;
    Member *below = subtree_members(process, &length);
    members = reserve(members, &capacity, count + length + 1, sizeof(Member));
    members[count++] = (Member){process->pid, process->pgid};
    for (size_t j = 0; j < length; ++j)
      if (below[j].pid != process->pid)
        members[count++] = below[j];
    free(below);
  }
  fix_handle result = fix_create_blob_from_range(0, members, count * sizeof(Member));
  free(members);
  return result;
}

static fix_handle manifest_records(fix_handle manifest) {
  size_t count = local_length(manifest);
  fix_handle *records = malloc(count * sizeof(fix_handle));
  require(records || !count);
  for (size_t i = 0; i < count; ++i) {
    fix_handle record = entry(manifest, i);
    fix_handle identity = entry(record, 2);
    SharedResource *pipe = find_resource(&owner.resources.pipes, identity);
    require(pipe);
    records[i] = fix_clone(pipe->value);
    fix_close(identity);
    fix_close(record);
  }
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static fix_handle process_record(Process *process) {
  if (process->state == PROCESS_RELAY) {
    close_handle(process->data);
    process->data = process->relay == EFFECT_PID_REFILL
                        ? make_tree(NULL, 0) : fix_create_blob_i32(-3);
    process->state = PROCESS_RESUME;
  }
  bool alive = process->state < PROCESS_EXITED;
  uint32_t spawn[] = {process->spawn, process->spawn_end};
  fix_handle fields[RECORD_FIELDS] = {
      fix_create_blob_i32(process->pid), fix_create_blob_i32(process->pgid),
      fix_create_blob_i32(process->state),
      process->task ? fix_clone(process->task) : make_tree(NULL, 0),
      process->data ? fix_clone(process->data) : make_tree(NULL, 0),
      alive ? fix_clone(process->pipes) : make_tree(NULL, 0),
      alive ? process_resources(&owner.resources, process, false)
            : make_tree(NULL, 0),
      alive ? manifest_records(process->pipes) : make_tree(NULL, 0),
      range_blob(process->leases.data, process->leases.len),
      fix_create_blob_from_range(0, spawn, sizeof(spawn)),
      process->subtree ? fix_clone(process->subtree)
                       : fix_create_blob_from_range(0, NULL, 0),
      fix_create_blob_i32(process->status),
      fix_create_blob_i32(process->terminating_signal),
      fix_create_blob_i32(process->execed),
      fix_create_blob_i32(process->inode_sequence), unseen_names(process),
      fix_create_blob_from_range(0, process->signals,
                                 process->signal_count * sizeof(Signal))};
  return make_tree(fields, RECORD_FIELDS);
}

static Process *process_from_record(fix_handle record, fix_handle names,
                                    uint32_t parent) {
  fix_handle fields[RECORD_FIELDS];
  entries(record, 0, fields, RECORD_FIELDS);
  fix_close(record);
  enum ProcessState initial = integer(fields[RECORD_STATE], 4);
  require(initial != PROCESS_SELF);
  bool alive = initial < PROCESS_EXITED;
  bool data = initial == PROCESS_RESUME || initial == PROCESS_POLL ||
              initial == PROCESS_RELAY;
  Process *process =
      add_process(integer(fields[RECORD_PID], 4), parent,
                  integer(fields[RECORD_PGID], 4), initial,
                  alive ? fields[RECORD_TASK] : 0, data ? fields[RECORD_DATA] : 0);
  if (!alive)
    fix_close(fields[RECORD_TASK]);
  if (!data)
    fix_close(fields[RECORD_DATA]);
  store_resources(&owner.resources.pipes, fields[RECORD_PIPE_RECORDS], 7, false);
  fix_close(fields[RECORD_PIPE_RECORDS]);
  if (alive) {
    set_process_resources(&owner.resources, process, fields[RECORD_PIPES],
                          fields[RECORD_FILES]);
  } else {
    fix_close(fields[RECORD_PIPES]);
    fix_close(fields[RECORD_FILES]);
  }
  read_ranges(&process->leases, fields[RECORD_LEASES]);
  Bytes spawn = blob(fields[RECORD_SPAWN]);
  require(spawn.len == 2 * sizeof(uint32_t));
  memcpy(&process->spawn, spawn.data, sizeof(uint32_t));
  memcpy(&process->spawn_end, spawn.data + sizeof(uint32_t), sizeof(uint32_t));
  free(spawn.data);
  process->subtree = fields[RECORD_SUBTREE];
  process->status = integer(fields[RECORD_STATUS], 4);
  process->terminating_signal = integer(fields[RECORD_SIGNAL], 4);
  process->execed = integer(fields[RECORD_EXECED], 4);
  process->inode_sequence = integer(fields[RECORD_INODE_SEQUENCE], 4);
  fix_close(fields[RECORD_NAMES]);
  process->names = names;
  Bytes signals = blob(fields[RECORD_SIGNALS]);
  require(signals.len % sizeof(Signal) == 0);
  for (size_t offset = 0; offset < signals.len; offset += sizeof(Signal)) {
    Signal signal;
    memcpy(&signal, signals.data + offset, sizeof(signal));
    queue_signal(process, &signal);
  }
  free(signals.data);
  process->revision = 0;
  size_t count = owner.resources.namespace_count;
  process->namespace = (NamespaceView){count, count, count};
  return process;
}

static fix_handle export_children(bool zombies) {
  fix_handle *records = malloc(owner.count * sizeof(fix_handle));
  require(records || !owner.count);
  size_t count = 0, kept = 0;
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!is_child(process)) {
      owner.processes[kept++] = process;
      continue;
    }
    if (zombies || process->state < PROCESS_EXITED)
      records[count++] = process_record(process);
    free_process(process);
  }
  owner.count = kept;
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static void adopt_orphans(Process *parent, fix_handle orphans,
                          NamespaceView namespace) {
  size_t count = local_length(orphans);
  for (size_t i = 0; i < count; ++i) {
    fix_handle record = entry(orphans, i);
    fix_handle names = concat_trees(entry(record, RECORD_NAMES),
                                    names_since(&owner.resources, namespace));
    if (adopts_orphans()) {
      process_from_record(record, names, 1);
      continue;
    }
    fix_handle fields[RECORD_FIELDS];
    entries(record, 0, fields, RECORD_FIELDS);
    fix_close(record);
    fix_close(fields[RECORD_NAMES]);
    fields[RECORD_NAMES] = names;
    owner.orphans = reserve(owner.orphans, &owner.orphan_capacity,
                            owner.orphan_count + 1, sizeof(fix_handle));
    owner.orphans[owner.orphan_count++] = make_tree(fields, RECORD_FIELDS);
  }
  if (count && !adopts_orphans())
    for (size_t i = 0; i < parent->leases.len; ++i)
      add_range(&owner.escaped, parent->leases.data[i]);
}

static fix_handle concat_blobs(fix_handle first, fix_handle second) {
  Bytes a = blob(first), b = blob(second);
  require(b.len <= SIZE_MAX - a.len);
  bytes_resize(&a, a.len + b.len);
  memcpy(a.data + a.len - b.len, b.data, b.len);
  fix_handle result = fix_create_blob_from_range(0, a.data, a.len);
  free(a.data);
  free(b.data);
  return result;
}

static void push_record(Records *records, fix_handle record, fix_handle key) {
  records->data = reserve(records->data, &records->capacity, records->len + 1,
                          sizeof(fix_handle));
  records->keys = reserve(records->keys, &records->key_capacity,
                          records->len + 1, sizeof(fix_handle));
  records->data[records->len] = record;
  records->keys[records->len++] = key;
}

static fix_handle take_records(Records *records) {
  fix_handle result = make_tree(records->data, records->len);
  for (size_t i = 0; i < records->len; ++i)
    close_handle(records->keys[i]);
  free(records->data);
  free(records->keys);
  *records = (Records){0};
  return result;
}

static size_t find_record(const Records *records, fix_handle key) {
  for (size_t i = 0; i < records->len; ++i)
    if (same_identity(records->keys[i], key))
      return i;
  return NONE;
}

static fix_handle with_field(fix_handle record, uint32_t field,
                             fix_handle value) {
  size_t count = local_length(record);
  fix_handle fields[16];
  require(count <= 16 && field < count);
  entries(record, 0, fields, count);
  fix_close(record);
  fix_close(fields[field]);
  fields[field] = value;
  return make_tree(fields, count);
}

enum ComposeRule { COMPOSE_LATEST, COMPOSE_PROPERTIES, COMPOSE_ACCESS,
                   COMPOSE_APPEND, COMPOSE_DETACHED };

static fix_handle compose_records(fix_handle (*transactions)[RESOURCE_FIELDS],
                                  size_t count, uint32_t field, uint32_t key,
                                  enum ComposeRule rule) {
  Records records = {0};
  for (size_t t = 0; t < count; ++t) {
    size_t length;
    fix_handle *items = all_entries(transactions[t][field], &length);
    fix_close(transactions[t][field]);
    for (size_t i = 0; i < length; ++i) {
      fix_handle record = items[i];
      fix_handle identity = entry(record, key);
      size_t prior = find_record(&records, identity);
      if (prior == NONE) {
        push_record(&records, record, identity);
        continue;
      }
      fix_close(identity);
      fix_handle previous = records.data[prior];
      switch (rule) {
      case COMPOSE_LATEST:
        break;
      case COMPOSE_PROPERTIES:
        record = with_field(record, 4,
                            fix_create_blob_i32(integer_field(record, 4, 4) |
                                                integer_field(previous, 4, 4)));
        break;
      case COMPOSE_ACCESS:
        record = with_field(record, 1,
                            fix_create_blob_i32(integer_field(record, 1, 4) |
                                                integer_field(previous, 1, 4)));
        break;
      case COMPOSE_APPEND:
        if (key == 0 && (integer_field(record, 0, 4) == 1 ||
                         integer_field(record, 0, 4) == 2))
          record = with_field(record, 1,
                              concat_blobs(entry(previous, 1), entry(record, 1)));
        break;
      case COMPOSE_DETACHED:
        if (!integer_field(record, 2, 4)) {
          fix_close(record);
          record = fix_clone(previous);
        }
        break;
      }
      fix_close(previous);
      records.data[prior] = record;
    }
    free(items);
  }
  return take_records(&records);
}

static fix_handle concat_field(fix_handle (*transactions)[RESOURCE_FIELDS],
                               size_t count, uint32_t field) {
  Records items = {0};
  for (size_t t = 0; t < count; ++t) {
    size_t length;
    fix_handle *values = all_entries(transactions[t][field], &length);
    fix_close(transactions[t][field]);
    for (size_t i = 0; i < length; ++i)
      push_record(&items, values[i], 0);
    free(values);
  }
  return take_records(&items);
}

static fix_handle compose(Records *queue) {
  size_t count = queue->len;
  require(count);
  if (count == 1) {
    fix_handle only = queue->data[0];
    queue->len = 0;
    return only;
  }
  fix_handle (*transactions)[RESOURCE_FIELDS] =
      malloc(count * sizeof(*transactions));
  require(transactions);
  for (size_t t = 0; t < count; ++t) {
    entries(queue->data[t], 0, transactions[t], RESOURCE_FIELDS);
    fix_close(queue->data[t]);
  }
  queue->len = 0;
  fix_handle c[RESOURCE_FIELDS];
  Bytes accesses = blob(transactions[0][RESOURCE_ACCESSES]);
  uint64_t time = integer(transactions[0][RESOURCE_TIME], 8);
  for (size_t t = 1; t < count; ++t) {
    Bytes more = blob(transactions[t][RESOURCE_ACCESSES]);
    require(more.len == accesses.len);
    for (size_t i = 0; i < more.len; ++i)
      accesses.data[i] |= more.data[i];
    free(more.data);
    uint64_t after = integer(transactions[t][RESOURCE_TIME], 8);
    if (after > time)
      time = after;
  }
  c[RESOURCE_ACCESSES] = fix_create_blob_from_range(0, accesses.data, accesses.len);
  free(accesses.data);
  c[RESOURCE_TIME] = fix_create_blob_i64(time);
  c[RESOURCE_PIPES] =
      compose_records(transactions, count, RESOURCE_PIPES, 7, COMPOSE_LATEST);
  c[RESOURCE_FILES] = compose_records(transactions, count, RESOURCE_FILES, 1,
                                      COMPOSE_PROPERTIES);
  c[RESOURCE_WRITES] =
      compose_records(transactions, count, RESOURCE_WRITES, 0, COMPOSE_APPEND);
  c[RESOURCE_PIPE_ACCESSES] = compose_records(
      transactions, count, RESOURCE_PIPE_ACCESSES, 0, COMPOSE_ACCESS);
  c[RESOURCE_INODES] = concat_field(transactions, count, RESOURCE_INODES);
  c[RESOURCE_PATHS] = concat_field(transactions, count, RESOURCE_PATHS);
  c[RESOURCE_NAMES] = concat_field(transactions, count, RESOURCE_NAMES);
  c[RESOURCE_DETACHED] = compose_records(transactions, count,
                                         RESOURCE_DETACHED, 0, COMPOSE_DETACHED);
  free(transactions);
  return make_tree(c, RESOURCE_FIELDS);
}

static fix_handle resume_reply(Process *process, fix_handle snapshot,
                               fix_handle data) {
  Resources *resources = &owner.resources;
  Filesystem *fs = &state.fs;
  fix_handle *changes = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < fs->roots.len; ++i) {
    if (fs->mount_versions[i].revision <= process->revision)
      continue;
    fix_handle root = entry(snapshot, i);
    fix_handle value = i == 1 || i == 2
                           ? fix_create_blob_i64(output_size(root, i))
                           : fix_clone(root);
    fix_close(root);
    fix_handle fields[] = {fix_create_blob_i32(i), value};
    changes = reserve(changes, &capacity, count + 1, sizeof(*changes));
    changes[count++] = make_tree(fields, 2);
  }
  fix_handle delta = make_tree(changes, count);
  free(changes);
  process->signals_sent = process->signal_count;
  uint64_t cursor = ((uint64_t)process->pid << 32) | process->inode_sequence;
  fix_handle fields[RESUME_FIELDS] = {
      delta,
      process_resources(resources, process, true),
      process_resources(resources, process, false),
      data,
      fix_create_blob_i32(process->spawn),
      count ? unseen_names(process) : make_tree(NULL, 0),
      detached_since(resources, process->revision),
      fix_create_blob_i32(process->ppid),
      fix_create_blob_from_range(0, process->signals,
                                 process->signal_count * sizeof(Signal)),
      fix_create_blob_i64(resources->time),
      fix_clone(resources->inodes),
      fix_create_blob_i64(cursor),
      fix_create_blob_i32(process->spawn_end),
      fix_create_blob_i32(process->pgid)};
  return make_tree(fields, RESUME_FIELDS);
}

static fix_handle process_attempt(Process *process, fix_handle snapshot,
                                  fix_handle limit) {
  Resources *resources = &owner.resources;
  if (process->state == PROCESS_RESUME) {
    fix_handle reply = resume_reply(process, snapshot, fix_clone(process->data));
    return strict(continue_guest(fix_clone(limit), fix_clone(process->task),
                                 reply));
  }
  fix_handle edits = unseen_names(process);
  fix_handle job[8], closure[3], context[CONTEXT_FIELDS];
  entries(process->task, 0, job, 8);
  entries(job[1], 0, closure, 3);
  entries(job[7], 0, context, CONTEXT_FIELDS);
  if (local_length(edits) || resources->detached.count) {
    fix_handle descriptors =
        rebase_descriptor_table(context[0], edits, &resources->detached);
    fix_close(context[0]);
    context[0] = descriptors;
    context[CONTEXT_CWD] =
        rebase_location(context[CONTEXT_CWD], edits, &resources->detached);
  }
  fix_close(job[1]);
  uint32_t replaced[] = {2, 3, 4, CONTEXT_SPAWN_PID, CONTEXT_SPAWN_END,
                         CONTEXT_PGID, CONTEXT_INODES, CONTEXT_INODE_CURSOR,
                         CONTEXT_NAMES};
  for (size_t i = 0; i < sizeof(replaced) / sizeof(*replaced); ++i)
    fix_close(context[replaced[i]]);
  context[2] = fix_create_blob_i32(process->ppid);
  context[3] = process_resources(resources, process, true);
  context[4] = process_resources(resources, process, false);
  context[CONTEXT_SPAWN_PID] = fix_create_blob_i32(process->spawn);
  context[CONTEXT_SPAWN_END] = fix_create_blob_i32(process->spawn_end);
  context[CONTEXT_PGID] = fix_create_blob_i32(process->pgid);
  context[CONTEXT_INODES] = fix_clone(resources->inodes);
  context[CONTEXT_INODE_CURSOR] = fix_create_blob_i64(
      ((uint64_t)process->pid << 32) | process->inode_sequence);
  context[CONTEXT_NAMES] = edits;
  fix_close(job[4]);
  fix_close(job[7]);
  if (process->state == PROCESS_LOAD) {
    fix_handle plan = closure[1];
    closure[1] = entry(plan, 0);
    fix_close(plan);
  } else {
    closure[1] = strict(closure[1]);
  }
  job[1] = make_tree(closure, 3);
  job[4] = fix_clone(snapshot);
  if (integer_field(job[6], 0, 8) < resources->time) {
    fix_handle clock[] = {fix_create_blob_i64(resources->time),
                         entry(job[6], 1)};
    fix_close(job[6]);
    job[6] = make_tree(clock, 2);
  }
  job[7] = make_tree(context, CONTEXT_FIELDS);
  return strict(application(job, 8));
}

static int64_t load_interpreter(Process *process, fix_handle context,
                                const Bytes *path, unsigned depth,
                                ExecImage *image) {
  fix_handle edits = unseen_names(process);
  fix_handle cwd = rebase_location(entry(context, CONTEXT_CWD), edits,
                                  &owner.resources.detached);
  fix_close(edits);
  Descriptor saved = state.fs.cwd;
  state.fs.cwd = (Descriptor){0};
  if (local_length(cwd)) {
    fix_handle location[4];
    entries(cwd, 0, location, 4);
    state.fs.cwd = (Descriptor){.node = location_node(location[0], location[1]),
                                .rights = integer(location[2], 8),
                                .inheriting = integer(location[3], 8),
                                .active = true};
  }
  fix_close(cwd);
  int64_t error = wali_prepare_exec(path, depth, image);
  state.fs.cwd = saved;
  return error;
}

static void resolve_loaded(Process *process, fix_handle loaded) {
  require(process->state == PROCESS_LOAD);
  fix_handle job[8], closure[3];
  entries(process->task, 0, job, 8);
  entries(job[1], 0, closure, 3);
  fix_handle load = closure[1];
  unsigned depth = integer_field(load, 2, 4);
  fix_handle interpreter_args = depth < 4 ? loader_script(loaded) : 0;
  int64_t error = 0;
  if (interpreter_args) {
    fix_handle script[2];
    entries(interpreter_args, 0, script, 2);
    fix_close(interpreter_args);
    Bytes interpreter = blob(fix_clone(script[0]));
    ExecImage image;
    error = load_interpreter(process, job[7], &interpreter, depth + 1, &image);
    free(interpreter.data);
    if (error) {
      fix_close(script[0]);
      fix_close(script[1]);
    } else {
      fix_handle arguments = script_arguments(script, entry(load, 1), job[2]);
      fix_close(job[2]);
      job[2] = arguments;
      fix_close(closure[2]);
      closure[1] = image.program;
      closure[2] = image.compiler;
    }
  } else {
    error = -8;
  }
  if (error) {
    for (size_t i = 0; i < 3; ++i)
      fix_close(closure[i]);
    for (size_t i = 0; i < 8; ++i)
      fix_close(job[i]);
    exit_process(process, error == -2 || error == -20 ? 127 : 126);
    return;
  }
  fix_close(load);
  fix_close(job[1]);
  process->state = executable_state(closure[1]);
  job[1] = make_tree(closure, 3);
  fix_close(process->task);
  process->task = make_tree(job, 8);
}

static Signal request_signal(fix_handle data) {
  Bytes bytes = blob(data);
  require(bytes.len == sizeof(Signal));
  Signal signal;
  memcpy(&signal, bytes.data, sizeof(signal));
  free(bytes.data);
  return signal;
}

static void relay_effect(Process *process, enum ProcessEffect effect) {
  process->state = PROCESS_RELAY;
  process->relay = effect;
}

static bool accept_effect(Process *process, enum ProcessEffect effect,
                          fix_handle request, fix_handle continuation,
                          uint64_t revision, NamespaceView namespace) {
  Resources *resources = &owner.resources;
  fix_handle records = entry(request, REQUEST_PIPE_RECORDS);
  store_resources(&resources->pipes, records, 7, false);
  fix_close(records);
  set_process_resources(resources, process, entry(request, REQUEST_PIPES),
                        entry(request, REQUEST_FILES));
  process->task = continuation;
  process->revision = revision;
  process->namespace = namespace;
  process->data = entry(request, REQUEST_DATA);
  process->state = PROCESS_RESUME;
  switch (effect) {
  case EFFECT_POLL:
    process->state = PROCESS_POLL;
    break;
  case EFFECT_EXEC:
    fix_close(continuation);
    process->task = process->data;
    process->data = 0;
    process->state = job_state(process->task);
    process->execed = true;
    break;
  case EFFECT_YIELD:
    process->yielded = true;
    break;
  case EFFECT_PID_REFILL:
    if (!grant_lease(process) && !WALI_LAUNCHER)
      relay_effect(process, effect);
    break;
  case EFFECT_GETPGID: {
    bool relay;
    int32_t group = local_group(integer(fix_clone(process->data), 4), &relay);
    if (relay) {
      relay_effect(process, effect);
    } else {
      fix_close(process->data);
      process->data = fix_create_blob_i32(group);
    }
    break;
  }
  case EFFECT_KILL: {
    Signal signal = request_signal(fix_clone(process->data));
    bool found;
    if (!route_signal(&signal, &found)) {
      relay_effect(process, effect);
      break;
    }
    if (process->state < PROCESS_EXITED) {
      fix_close(process->data);
      process->data = fix_create_blob_i32(found ? 0 : -3);
    }
    return found && signal.signal == WALI_SIGKILL;
  }
  }
  return false;
}

static void retire(fix_handle task) {
  owner.retired = reserve(owner.retired, &owner.retired_capacity,
                          owner.retired_count + 1, sizeof(fix_handle));
  owner.retired[owner.retired_count++] = fix_clone(task);
}

static bool resolve_attempt(Process *process, fix_handle result,
                            TransactionOrigin base, bool has_peers,
                            bool read_prefix) {
  fix_handle request = local_length(result) == 2 ? entry(result, 0) : 0;
  fix_handle transaction = request ? entry(request, REQUEST_TRANSACTION)
                                   : fix_clone(result);
  fix_handle shared = entry(transaction, TRANSACTION_RESOURCES);
  NamespaceView namespace;
  bool refresh, signal_boundary = false;
  bool valid = publish_resources(&owner.resources, shared, base.revision,
                                 base.names, has_peers,
                                 read_prefix && !request, &namespace, &refresh);
  if (valid) {
    if (!WALI_LAUNCHER)
      push_record(&owner.outgoing, fix_clone(shared), 0);
    uint64_t cursor = integer_field(transaction, TRANSACTION_INODE_CURSOR, 8);
    require((cursor >> 32) == process->pid);
    process->inode_sequence = (uint32_t)cursor;
    uint32_t next_pid = integer_field(transaction, TRANSACTION_PID_CURSOR, 4);
    require(next_pid >= process->spawn && next_pid <= process->spawn_end);
    process->spawn = next_pid;
    close_handle(process->subtree);
    process->subtree = entry(transaction, TRANSACTION_SUBTREE);
    size_t members;
    Member *subtree = subtree_members(process, &members);
    if (members) {
      require(subtree[0].pid == process->pid);
      process->pgid = subtree[0].pgid;
    }
    free(subtree);
    fix_handle orphans = entry(transaction, TRANSACTION_ORPHANS);
    adopt_orphans(process, orphans, namespace);
    fix_close(orphans);
    process->signal_count -= process->signals_sent;
    memmove(process->signals, process->signals + process->signals_sent,
            process->signal_count * sizeof(Signal));
    process->signals_sent = 0;
    close_handle(process->names);
    process->names = 0;
    if (process->state == PROCESS_RESUME)
      retire(process->task);
    if (request) {
      close_process_task(process);
      enum ProcessEffect effect = integer_field(request, REQUEST_EFFECT, 4);
      signal_boundary = accept_effect(process, effect, request, entry(result, 1),
                                      refresh ? base.revision : state.fs.revision,
                                      namespace);
    } else {
      process->terminating_signal =
          integer_field(transaction, TRANSACTION_SIGNAL, 4);
      exit_process(process, integer_field(transaction, TRANSACTION_STATUS, 4));
    }
  }
  fix_close(shared);
  if (request)
    fix_close(request);
  fix_close(transaction);
  return signal_boundary;
}

static bool is_attempt_result(fix_handle result) {
  if (!plain_tree(result))
    return false;
  size_t length = local_length(result);
  if (length != 2)
    return length == TRANSACTION_FIELDS;
  fix_handle request = entry(result, 0);
  bool valid = plain_tree(request) && local_length(request) == REQUEST_FIELDS;
  if (valid) {
    fix_handle transaction = entry(request, 0);
    valid = plain_tree(transaction) &&
            local_length(transaction) == TRANSACTION_FIELDS;
    fix_close(transaction);
  }
  fix_close(request);
  return valid;
}

static bool ready_process(Process *process) {
  if (process->state == PROCESS_LOAD || process->state == PROCESS_JOB ||
      process->state == PROCESS_RESUME)
    return true;
  if (process->state != PROCESS_POLL)
    return false;
  Resources *resources = &owner.resources;
  bool ready = process->signal_count ||
               (local_length(process->data) == 2 &&
                integer_field(process->data, 1, 8) <= resources->time);
  fix_handle pipes = entry(process->data, 0);
  for (size_t i = 0, count = local_length(pipes); !ready && i < count; ++i) {
    fix_handle watch = entry(pipes, i);
    fix_handle identity = entry(watch, 0);
    SharedResource *pipe = find_resource(&resources->pipes, identity);
    fix_close(identity);
    require(pipe);
    bool read = integer_field(watch, 1, 4);
    ready = (!pipe->writers && !pipe->external) ||
            (read && integer_field(pipe->value, 4, 8));
    fix_close(watch);
  }
  fix_close(pipes);
  if (!ready)
    return false;
  fix_close(process->data);
  process->data = make_tree(NULL, 0);
  process->state = PROCESS_RESUME;
  return true;
}

static void prepare_wave(ProcessWave *wave, fix_handle limit) {
  wave->count = 0;
  wave->deadline = UINT64_MAX;
  fix_handle snapshot = 0;
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!ready_process(process)) {
      if (process->state == PROCESS_POLL && local_length(process->data) == 2) {
        uint64_t deadline = integer_field(process->data, 1, 8);
        if (deadline < wave->deadline)
          wave->deadline = deadline;
      }
      continue;
    }
    if (!snapshot)
      snapshot = filesystem_snapshot();
    wave->data = reserve(wave->data, &wave->capacity, wave->count + 1,
                         sizeof(Process *));
    wave->jobs = reserve(wave->jobs, &wave->job_capacity, wave->count + 1,
                         sizeof(fix_handle));
    wave->data[wave->count] = process;
    wave->jobs[wave->count++] = process_attempt(process, snapshot, limit);
  }
  close_handle(snapshot);
}

static void run_wave(ProcessWave *wave, TransactionOrigin base) {
  size_t count = wave->count;
  fix_handle input = count == 1 ? wave->jobs[0] : make_tree(wave->jobs, count);
  fix_handle values = fix_eval(input);
  fix_close(input);
  if (count > 1 && (!plain_tree(values) || local_length(values) != count))
    fix_exit(values);
  bool read_prefix = base.revision == state.fs.revision;
  for (size_t i = 0; i < count; ++i) {
    Process *process = wave->data[i];
    fix_handle result = count == 1 ? fix_clone(values) : entry(values, i);
    bool boundary = false;
    if (process->state == PROCESS_EXITED) {
    } else if (process->state == PROCESS_LOAD && plain_tree(result) &&
               local_length(result) == 1) {
      publish_mount_edits();
      fix_handle loaded = entry(result, 0);
      resolve_loaded(process, loaded);
      fix_close(loaded);
    } else {
      if (!is_attempt_result(result))
        fix_exit(result);
      boundary = resolve_attempt(process, result, base, i + 1 < count,
                                 read_prefix);
    }
    fix_close(result);
    if (boundary)
      break;
  }
  fix_close(values);
  publish_mount_edits();
}

static size_t oldest_namespace(size_t oldest) {
  for (size_t i = 0; i < owner.count; ++i) {
    const Process *process = owner.processes[i];
    if (process->state < PROCESS_EXITED && process->namespace.from < oldest)
      oldest = process->namespace.from;
  }
  return oldest;
}

static void collect_inactive(void) {
  Resources *resources = &owner.resources;
  if (WALI_LAUNCHER)
    for (size_t i = owner.count; i; --i)
      if (owner.processes[i - 1]->state == PROCESS_EXITED &&
          owner.processes[i - 1]->ppid)
        remove_process(owner.processes[i - 1]);
  if (owner.retired_count) {
    fix_handle retired = make_tree(owner.retired, owner.retired_count);
    owner.retired_count = 0;
    fix_advise(retired, "wali::retire", 12, "", 0);
    fix_close(retired);
  }
  clear_batch_paths();
  size_t oldest = oldest_namespace(resources->namespace_count);
  size_t collected = oldest - resources->namespace_base;
  if (collected) {
    for (size_t i = 0; i < collected; ++i)
      fix_close(resources->namespace_edits[i]);
    memmove(resources->namespace_edits, resources->namespace_edits + collected,
            (resources->namespace_count - oldest) * sizeof(fix_handle));
    resources->namespace_base = oldest;
  }
  SharedResources *tables[] = {&resources->pipes, &resources->files};
  for (size_t i = 0; i < 2; ++i) {
    SharedResources *table = tables[i];
    size_t retained = 0;
    for (size_t j = 0; j < table->count; ++j) {
      SharedResource resource = table->items[j];
      if (resource.references) {
        table->items[retained++] = resource;
      } else {
        fix_close(resource.identity);
        fix_close(resource.value);
      }
    }
    if (retained != table->count) {
      table->count = retained;
      rebuild_index(table);
    }
  }
}

static bool run_owner_wave(void) {
  TransactionOrigin base = transaction_origin(&owner.resources);
  fix_handle limit = entry(current_input(), 0);
  prepare_wave(&owner.wave, limit);
  fix_close(limit);
  if (!owner.wave.count)
    return false;
  run_wave(&owner.wave, base);
  collect_inactive();
  return true;
}

static void owner_start(void) {
  if (owner.active)
    return;
  owner.active = true;
  owner.next_pid = 2;
  owner.resources = (Resources){
      .time = state.time,
      .inodes = inode_edits.snapshot ? fix_clone(inode_edits.snapshot)
                                     : make_tree(NULL, 0)};
  Filesystem *fs = &state.fs;
  if (!fs->revision)
    fs->revision = 1;
  for (size_t i = 0; i < fs->roots.len; ++i)
    if (!fs->mount_versions[i].revision)
      fs->mount_versions[i].revision = 1;
  if (!WALI_LAUNCHER)
    owner.self = add_process(pid, ppid, pgid, PROCESS_SELF, 0, 0);
}

static void owner_destroy(void) {
  for (size_t i = 0; i < owner.count; ++i)
    free_process(owner.processes[i]);
  free(owner.processes);
  Resources *resources = &owner.resources;
  free_resources(&resources->files);
  free_resources(&resources->pipes);
  free_resources(&resources->detached);
  for (size_t i = 0; i < resources->namespace_count - resources->namespace_base;
       ++i)
    fix_close(resources->namespace_edits[i]);
  free(resources->namespace_edits);
  close_handle(resources->inodes);
  free(owner.leases.data);
  free(owner.free_pids.data);
  free(owner.escaped.data);
  for (size_t i = 0; i < owner.orphan_count; ++i)
    fix_close(owner.orphans[i]);
  free(owner.orphans);
  for (size_t i = 0; i < owner.retired_count; ++i)
    fix_close(owner.retired[i]);
  free(owner.retired);
  for (size_t i = 0; i < owner.outgoing.len; ++i)
    fix_close(owner.outgoing.data[i]);
  free(owner.outgoing.data);
  free(owner.outgoing.keys);
  free(owner.wave.data);
  free(owner.wave.jobs);
  owner = (Owner){0};
}
static fix_handle new_pipes(void) {
  fix_handle *records = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < state.fs.count; ++i) {
    Node *node = &state.fs.nodes[i];
    if (node->pipe_id && node->stat.nlink && !node->pipe_shared) {
      records = reserve(records, &capacity, count + 1, sizeof(fix_handle));
      records[count++] = pipe_record(node, true, false, false);
    }
  }
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}


static void reset_observations(void) {
  clear_paths(&worker_paths);
  state.fs.writes_started = false;
  for (size_t i = 0; i < state.fs.count; ++i) {
    state.fs.nodes[i].observed_path = 0;
    state.fs.nodes[i].observed_prefix = 0;
  }
  for (size_t i = 0; i < state.fs.roots.len; ++i)
    state.fs.mount_versions[i].access = 0;
  for (size_t i = 0; i < state.fs.file_count; ++i) {
    state.fs.files[i].changed = false;
    state.fs.files[i].observed = false;
    if (!state.fs.files[i].references)
      state.fs.files[i].inherited = false;
  }
}

static void refresh_process(fix_handle reply, bool external) {
  fix_handle changes = entry(reply, RESUME_CHANGES);
  if (local_length(changes)) {
    fix_handle edits = entry(reply, RESUME_NAMES);
    restore_mounts(changes, edits, external);
    fix_close(edits);
  }
  fix_close(changes);
  reset_observations();
  fix_handle pipes = entry(reply, RESUME_PIPES);
  for (size_t i = 0; i < state.fs.count; ++i) {
    Node *node = &state.fs.nodes[i];
    if (!node->pipe_id)
      continue;
    node->pipe_changed = node->pipe_observed = node->pipe_pending = false;
    node->pipe_writers_observed = false;
    flatware_release_pipe(i);
  }
  install_pipes(pipes);
  fix_close(pipes);
  fix_handle files = entry(reply, RESUME_FILES);
  install_open_files(files);
  fix_close(files);
  fix_handle detached = entry(reply, RESUME_DETACHED);
  refresh_detached(detached);
  fix_close(detached);
}

static fix_handle pipe_wait_identity(uint32_t id) {
  size_t node = pipe_node(id);
  require(node != NONE);
  return pipe_identity(&state.fs.nodes[node]);
}

static fix_handle pipe_accesses(void) {
  if (!WALI_COHERENCE)
    return make_tree(NULL, 0);
  fix_handle *accesses = NULL;
  size_t count = 0, capacity = 0;
  for (size_t i = 0; i < state.fs.count; ++i) {
    Node *node = &state.fs.nodes[i];
    if (!node->pipe_shared)
      continue;
    unsigned access = (node->pipe_observed || node->pipe_changed ? PIPE_CONTENTS : 0) |
                      (node->pipe_writers_observed ? PIPE_WRITERS : 0);
    if (!access)
      continue;
    accesses = reserve(accesses, &capacity, count + 1, sizeof(fix_handle));
    fix_handle fields[] = {pipe_identity(node), fix_create_blob_i32(access)};
    accesses[count++] = make_tree(fields, 2);
  }
  fix_handle result = make_tree(accesses, count);
  free(accesses);
  return result;
}

static fix_handle resource_transaction(void) {
  fix_handle *records = NULL;
  size_t count = 0, capacity = 0;
  fix_handle *detached = NULL;
  size_t detached_count = 0, detached_capacity = 0;
  for (size_t i = 0; i < state.fs.count; ++i) {
    Node *node = &state.fs.nodes[i];
    if (node->pipe_shared && node->pipe_changed) {
      records = reserve(records, &capacity, count + 1, sizeof(fix_handle));
      records[count++] = pipe_record(node, true, false, true);
    }
    if (node->detached_identity &&
        (node->detached_changed || node->detached_observed)) {
      fix_handle fields[] = {
          fix_clone(node->detached_identity),
          node->detached_changed ? detached_descriptor(&state.fs, i)
                                 : make_tree(NULL, 0),
          fix_create_blob_i32(node->detached_changed)};
      detached = reserve(detached, &detached_capacity, detached_count + 1,
                         sizeof(fix_handle));
      detached[detached_count++] = make_tree(fields, 3);
    }
  }
  fix_handle resources[RESOURCE_FIELDS] = {
      make_tree(records, count), open_file_state(true),
      mount_accesses(), mount_writes(), pipe_accesses(),
      fix_create_blob_i64(state.time), inode_log(&inode_edits), path_log(),
      make_tree(namespace_edits, namespace_count),
      make_tree(detached, detached_count)};
  free(records);
  free(detached);
  namespace_count = 0;
  inode_reset(&inode_edits, fix_clone(inode_edits.snapshot));
  reset_observations();
  for (size_t i = 0; i < state.fs.count; ++i) {
    Node *node = &state.fs.nodes[i];
    node->pipe_changed = node->pipe_observed = false;
    node->pipe_writers_observed = false;
    node->detached_changed = node->detached_observed = false;
  }
  return make_tree(resources, RESOURCE_FIELDS);
}

static void set_output_roots(void) {
  Filesystem *fs = &state.fs;
  fix_handle *roots = malloc(fs->roots.len * sizeof(fix_handle));
  require(roots);
  entries(fs->snapshot, 0, roots, fs->roots.len);
  for (size_t i = 1; i <= 2 && i < fs->roots.len; ++i) {
    size_t node = fs->roots.data[i];
    load_node(fs, node, NODE_SIZE);
    uint64_t size = fs->nodes[node].stat.size - fs->output[i - 1].len;
    fix_handle fields[] = {entry(roots[i], 0), entry(roots[i], 1),
                           entry(roots[i], 2), fix_create_blob_i64(size)};
    fix_close(roots[i]);
    roots[i] = make_tree(fields, 4);
  }
  fix_close(fs->snapshot);
  fs->snapshot = make_tree(roots, fs->roots.len);
  free(roots);
}

static void seal(void) {
  if (owner.active) {
    fix_close(filesystem_snapshot());
    set_output_roots();
  }
  fix_handle shared = resource_transaction();
  if (owner.active) {
    Resources *resources = &owner.resources;
    NamespaceView view;
    bool refresh;
    require(publish_resources(resources, shared, state.fs.revision,
                              resources->namespace_count, false, false, &view,
                              &refresh));
    fix_handle pipes = open_pipes(false);
    store_live_pipes(pipes);
    set_process_resources(resources, owner.self, pipes, open_file_state(false));
    owner.self->revision = state.fs.revision;
    owner.self->namespace = (NamespaceView){.from = resources->namespace_count};
    inode_reset(&inode_edits, fix_clone(resources->inodes));
  }
  push_record(&owner.outgoing, shared, 0);
}

static fix_handle transaction(bool exiting, uint32_t signal) {
  seal();
  fix_handle children = exiting && owner.active ? export_children(false)
                                                : make_tree(NULL, 0);
  for (size_t i = 0, count = local_length(children); i < count; ++i) {
    owner.orphans = reserve(owner.orphans, &owner.orphan_capacity,
                            owner.orphan_count + 1, sizeof(fix_handle));
    owner.orphans[owner.orphan_count++] = entry(children, i);
  }
  fix_close(children);
  fix_handle fields[TRANSACTION_FIELDS] = {
      compose(&owner.outgoing), fix_create_blob_i32(state.exit_status),
      fix_create_blob_i32(signal), make_tree(owner.orphans, owner.orphan_count),
      exiting ? fix_create_blob_from_range(0, NULL, 0) : subtree_blob(),
      fix_create_blob_i64(inode_cursor), fix_create_blob_i32(spawn_pid)};
  owner.orphan_count = 0;
  return make_tree(fields, TRANSACTION_FIELDS);
}

static fix_handle process_result(void) {
  if (!is_coordinated()) {
    fix_handle result[] = {filesystem_snapshot(),
                           fix_create_blob_i32(state.exit_status)};
    return make_tree(result, 2);
  }
  return transaction(true, 0);
}

static fix_handle request_manifest(fix_handle own, bool pipe) {
  if (!owner.active)
    return own;
  uint32_t key = pipe ? 2 : 1;
  Records records = {0};
  size_t count;
  fix_handle *items = all_entries(own, &count);
  fix_close(own);
  for (size_t i = 0; i < count; ++i)
    push_record(&records, items[i], entry(items[i], key));
  free(items);
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (!is_child(process) || process->state == PROCESS_EXITED)
      continue;
    items = all_entries(pipe ? process->pipes : process->files, &count);
    for (size_t j = 0; j < count; ++j) {
      fix_handle record = items[j];
      fix_handle identity = entry(record, key);
      size_t found = find_record(&records, identity);
      if (found != NONE) {
        if (pipe) {
          uint32_t access = integer_field(records.data[found], 1, 4) |
                            integer_field(record, 1, 4);
          records.data[found] = with_field(records.data[found], 1,
                                           fix_create_blob_i32(access));
        }
        fix_close(identity);
        fix_close(record);
        continue;
      }
      if (pipe) {
        fix_handle fields[] = {fix_create_blob_i32(0), entry(record, 1),
                               fix_clone(identity)};
        push_record(&records, make_tree(fields, 3), identity);
      } else {
        SharedResource *file = find_resource(&owner.resources.files, identity);
        require(file);
        fix_handle fields[] = {fix_create_blob_i32(0), fix_clone(identity),
                               entry(file->value, 2), entry(file->value, 3),
                               fix_create_blob_i32(FILE_INHERITED)};
        push_record(&records, make_tree(fields, 5), identity);
      }
      fix_close(record);
    }
    free(items);
  }
  return take_records(&records);
}

static fix_handle request_pipe_records(fix_handle manifest) {
  size_t count = local_length(manifest);
  fix_handle *records = malloc(count * sizeof(fix_handle));
  require(records || !count);
  for (size_t i = 0; i < count; ++i) {
    fix_handle record = entry(manifest, i);
    uint32_t id = integer_field(record, 0, 4);
    if (id) {
      size_t node = pipe_node(id);
      require(node != NONE);
      records[i] = pipe_record(&state.fs.nodes[node], true, false, false);
    } else {
      fix_handle identity = entry(record, 2);
      SharedResource *pipe = find_resource(&owner.resources.pipes, identity);
      require(pipe);
      records[i] = fix_clone(pipe->value);
      fix_close(identity);
    }
    fix_close(record);
  }
  fix_handle result = make_tree(records, count);
  free(records);
  return result;
}

static fix_handle attach_children(fix_handle job) {
  if (!owner.active)
    return job;
  fix_handle fields[8], context[CONTEXT_FIELDS];
  entries(job, 0, fields, 8);
  fix_close(job);
  entries(fields[7], 0, context, CONTEXT_FIELDS);
  fix_close(fields[7]);
  fix_close(context[CONTEXT_CHILDREN]);
  context[CONTEXT_CHILDREN] = export_children(true);
  fields[7] = make_tree(context, CONTEXT_FIELDS);
  return make_tree(fields, 8);
}

static void absorb_resources(fix_handle pipes, fix_handle files) {
  Resources *resources = &owner.resources;
  for (size_t i = 0, count = local_length(pipes); i < count; ++i) {
    fix_handle record = entry(pipes, i);
    bool external = integer_field(record, 2, 4);
    store_resource(&resources->pipes, record, 7, true)->external = external;
  }
  for (size_t i = 0, count = local_length(files); i < count; ++i)
    store_resource(&resources->files, entry(files, i), 1, true);
}

static void refresh_own_pipes(void) {
  fix_handle pipes = process_resources(&owner.resources, owner.self, true);
  install_pipes(pipes);
  fix_close(pipes);
}

static void absorb_reply(fix_handle reply) {
  Resources *resources = &owner.resources;
  fix_handle names = entry(reply, RESUME_NAMES);
  commit_names(resources, names);
  fix_close(names);
  fix_handle pipes = entry(reply, RESUME_PIPES);
  fix_handle files = entry(reply, RESUME_FILES);
  absorb_resources(pipes, files);
  fix_close(pipes);
  fix_close(files);
  fix_handle detached = entry(reply, RESUME_DETACHED);
  commit_detached(resources, detached);
  fix_close(detached);
  if (resources->time < state.time)
    resources->time = state.time;
  fix_close(resources->inodes);
  resources->inodes = fix_clone(inode_edits.snapshot);
  owner.self->revision = state.fs.revision;
  owner.self->namespace = (NamespaceView){.from = resources->namespace_count};
  refresh_own_pipes();
}

static void terminate_self(void) {
  fix_exit(transaction(true, WALI_SIGKILL));
  __builtin_unreachable();
}

static void apply_signals(fix_handle signals) {
  Bytes bytes = blob(signals);
  require(bytes.len % sizeof(Signal) == 0);
  for (size_t offset = 0; offset < bytes.len; offset += sizeof(Signal)) {
    Signal signal;
    memcpy(&signal, bytes.data + offset, sizeof(signal));
    deliver_signal(&signal);
  }
  free(bytes.data);
  if (owner.terminate)
    terminate_self();
}

static fix_handle resume_worker(fix_handle reply) {
  inode_reset(&inode_edits, entry(reply, RESUME_INODES));
  inode_cursor = integer_field(reply, RESUME_INODE_CURSOR, 8);
  refresh_process(reply, true);
  spawn_pid = integer_field(reply, RESUME_SPAWN_PID, 4);
  spawn_end = integer_field(reply, RESUME_SPAWN_END, 4);
  if (!in_ranges(&owner.leases, spawn_pid))
    add_range(&owner.leases, (PidRange){spawn_pid, spawn_end});
  ppid = integer_field(reply, RESUME_PPID, 4);
  pgid = integer_field(reply, RESUME_PGID, 4);
  uint64_t now = integer_field(reply, RESUME_TIME, 8);
  if (state.time < now)
    state.time = now;
  if (owner.active)
    absorb_reply(reply);
  apply_signals(entry(reply, RESUME_SIGNALS));
  fix_handle result = entry(reply, RESUME_DATA);
  fix_close(reply);
  return result;
}

static fix_handle process_effect(enum ProcessEffect effect, fix_handle data) {
  fix_handle pipes = request_manifest(open_pipes(effect == EFFECT_EXEC), true);
  fix_handle files = request_manifest(open_file_state(false), false);
  fix_handle records = request_pipe_records(pipes);
  fix_handle result = transaction(false, 0);
  if (effect == EFFECT_EXEC)
    data = attach_children(data);
  fix_handle fields[REQUEST_FIELDS] = {result, fix_create_blob_i32(effect),
                                       data, pipes, files, records};
  fix_handle request = make_tree(fields, REQUEST_FIELDS);
  if (effect == EFFECT_EXEC) {
    fix_handle exit[] = {request, make_tree(NULL, 0)};
    fix_exit(make_tree(exit, 2));
  }
  fix_handle reply = fix_return_cc(request);
  fix_close(request);
  return resume_worker(reply);
}

static void refresh_self(void) {
  Process *self = owner.self;
  if (self->revision == state.fs.revision)
    return;
  fix_handle snapshot = filesystem_snapshot();
  fix_handle reply = resume_reply(self, snapshot, make_tree(NULL, 0));
  fix_close(snapshot);
  self->revision = state.fs.revision;
  self->namespace = (NamespaceView){.from = owner.resources.namespace_count};
  inode_reset(&inode_edits, entry(reply, RESUME_INODES));
  refresh_process(reply, false);
  if (state.time < owner.resources.time)
    state.time = owner.resources.time;
  fix_close(reply);
}

static void relay_child(Process *process) {
  enum ProcessEffect effect = process->relay;
  fix_handle data = process->data;
  process->data = 0;
  if (effect == EFFECT_PID_REFILL) {
    fix_close(data);
    data = make_tree(NULL, 0);
  }
  fix_handle reply = process_effect(effect, data);
  if (process->state != PROCESS_RELAY) {
    fix_close(reply);
    return;
  }
  process->state = PROCESS_RESUME;
  if (effect == EFFECT_PID_REFILL) {
    fix_close(reply);
    grant_lease(process);
    reply = make_tree(NULL, 0);
  }
  process->data = reply;
}

static bool run_children(void) {
  if (!owner.active || vfork.active || !has_children())
    return false;
  seal();
  if (!run_owner_wave())
    return false;
  refresh_self();
  if (owner.terminate)
    terminate_self();
  bool yielded = false;
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (process->state == PROCESS_RELAY)
      relay_child(process);
    yielded |= process->yielded;
    process->yielded = false;
  }
  if (yielded || owner.orphan_count)
    fix_close(process_effect(EFFECT_YIELD, make_tree(NULL, 0)));
  return true;
}

static void escape_poll(const PipeWatch *pipes, size_t count,
                        const uint64_t *deadline) {
  Records watches = {0};
  uint64_t limit = deadline ? *deadline : UINT64_MAX;
  for (size_t i = 0; i < count; ++i) {
    fix_handle fields[] = {pipe_wait_identity(pipes[i].id),
                           fix_create_blob_i32(pipes[i].read)};
    push_record(&watches, make_tree(fields, 2), 0);
  }
  for (size_t i = 0; i < owner.count; ++i) {
    Process *process = owner.processes[i];
    if (process->state != PROCESS_POLL)
      continue;
    fix_handle child = entry(process->data, 0);
    for (size_t j = 0, length = local_length(child); j < length; ++j)
      push_record(&watches, entry(child, j), 0);
    fix_close(child);
    if (local_length(process->data) == 2) {
      uint64_t time = integer_field(process->data, 1, 8);
      if (time < limit)
        limit = time;
    }
  }
  fix_handle fields[] = {take_records(&watches), fix_create_blob_i64(limit)};
  fix_close(process_effect(EFFECT_POLL,
                           make_tree(fields, limit == UINT64_MAX ? 1 : 2)));
}

static int32_t claim_child_pid(void) {
  if (spawn_pid == spawn_end)
    fix_close(process_effect(EFFECT_PID_REFILL, make_tree(NULL, 0)));
  return spawn_pid == spawn_end ? -11 : (int32_t)spawn_pid++;
}

static Process *add_child(uint32_t child, enum ProcessState initial,
                          fix_handle task, fix_handle pipes, fix_handle files,
                          uint32_t group) {
  owner_start();
  Process *process = add_process(child, pid, group, initial, task,
                                 initial == PROCESS_RESUME ? make_tree(NULL, 0)
                                                           : 0);
  size_t names = owner.resources.namespace_count;
  process->namespace = (NamespaceView){names, names, names + namespace_count};
  if (initial == PROCESS_EXITED) {
    fix_close(pipes);
    fix_close(files);
    wali_queue_sigchld(true);
    return process;
  }
  store_live_pipes(pipes);
  set_process_resources(&owner.resources, process, pipes, files);
  grant_lease(process);
  return process;
}

static void share_fork_resources(fix_handle child_pipes, bool exec) {
  for (size_t i = 0; i < state.fs.descriptor_count; ++i) {
    const Descriptor *descriptor = &state.fs.descriptors[i];
    if (descriptor->active && (!exec || !descriptor->close_on_exec))
      fs_open_file(&state.fs, descriptor->file)->inherited = true;
  }
  for (size_t i = 0, count = local_length(child_pipes); i < count; ++i) {
    fix_handle record = entry(child_pipes, i);
    size_t index = pipe_node(integer_field(record, 0, 4));
    require(index != NONE);
    Node *node = &state.fs.nodes[index];
    node->pipe_changed |= !node->pipe_shared;
    node->pipe_shared = true;
    node->pipe_pending |= (integer_field(record, 1, 4) & WRITE) != 0;
    fix_close(record);
  }
}

void flatware_yield(void) {
  if (!is_coordinated() || vfork.active)
    return;
  if (!run_children())
    fix_close(process_effect(EFFECT_YIELD, make_tree(NULL, 0)));
  wali_deliver_sigchld();
}

void flatware_poll_wait(const PipeWatch *pipes, size_t count,
                        const uint64_t *deadline) {
  if (!is_coordinated() || vfork.active) {
    require(deadline);
    state.time = *deadline;
    return;
  }
  for (;;) {
    if (!run_children()) {
      escape_poll(pipes, count, deadline);
      return;
    }
    if (count || !deadline || state.time >= *deadline ||
        wali_sigchld_pending())
      return;
  }
}

bool flatware_waits_for_sigchld(void) {
  return is_coordinated() && has_children() && wali_sigchld_interested();
}

bool flatware_vfork_active(void) { return vfork.active; }

void flatware_release_pipe(size_t node) {
  Filesystem *fs = &state.fs;
  Node *pipe = &fs->nodes[node];
  if (!pipe->pipe_id ||
      (pipe->pipe_shared && (pipe->pipe_changed || pipe->pipe_observed ||
                             pipe->pipe_writers_observed)) ||
      references_node(fs->descriptors, fs->descriptor_count, node) ||
      (vfork.active && references_node(vfork.descriptors, vfork.count, node)))
    return;
  clear_pipe(pipe);
  if (pipe->pipe_named) {
    fix_close(pipe->pipe_identity);
    pipe->pipe_named = false;
  }
  pipe->stat.nlink = 0;
}

int32_t flatware_vfork_begin(void) {
  if (!is_coordinated() || vfork.active)
    return -38;
  int32_t child_pid = claim_child_pid();
  if (child_pid < 0)
    return child_pid;
  Filesystem *fs = &state.fs;
  vfork.descriptors = fs->descriptors;
  vfork.cwd = fs->cwd;
  vfork.count = fs->descriptor_count;
  vfork.capacity = fs->descriptor_cap;
  vfork.pid = pid;
  vfork.ppid = ppid;
  vfork.pgid = pgid;
  vfork.exit_status = state.exit_status;
  vfork.umask = state.umask;
  vfork.clock_read = state.clock_read;
  vfork.active = true;
  vfork.exec = false;
  fs->descriptor_cap = 0;
  fs->descriptors =
      reserve(NULL, &fs->descriptor_cap, vfork.count, sizeof(Descriptor));
  memcpy(fs->descriptors, vfork.descriptors, vfork.count * sizeof(Descriptor));
  for (size_t i = 0; i < vfork.count; ++i)
    if (fs->descriptors[i].active)
      ++fs_open_file(fs, fs->descriptors[i].file)->references;
  ppid = pid;
  pid = child_pid;
  state.exit_status = 0;
  return 0;
}

uint32_t flatware_vfork_finish(uint32_t status) {
  require(vfork.active);
  uint32_t child_pid = pid, child_group = pgid;
  fix_handle task, child_files, child_pipes;
  if (vfork.exec) {
    task = vfork.job;
    child_files = open_file_state(false);
    child_pipes = open_pipes(true);
    share_fork_resources(child_pipes, true);
  } else {
    task = 0;
    status = status ? status : state.exit_status;
    child_files = make_tree(NULL, 0);
    child_pipes = make_tree(NULL, 0);
  }
  Descriptor *child_descriptors = state.fs.descriptors;
  size_t child_descriptor_count = state.fs.descriptor_count;
  state.fs.descriptors = vfork.descriptors;
  state.fs.cwd = vfork.cwd;
  state.fs.descriptor_count = vfork.count;
  state.fs.descriptor_cap = vfork.capacity;
  pid = vfork.pid;
  ppid = vfork.ppid;
  pgid = vfork.pgid;
  state.exit_status = vfork.exit_status;
  state.umask = vfork.umask;
  state.clock_read = vfork.clock_read;
  vfork.active = false;
  for (size_t i = 0; i < child_descriptor_count; ++i)
    if (child_descriptors[i].active) {
      flatware_release_pipe(child_descriptors[i].node);
      --fs_open_file(&state.fs, child_descriptors[i].file)->references;
    }
  free(child_descriptors);
  Process *child = add_child(child_pid,
                             task ? job_state(task) : PROCESS_EXITED, task,
                             child_pipes, child_files, child_group);
  child->execed = task != 0;
  child->status = status;
  return child_pid;
}

int32_t flatware_fork(void) {
  require(is_coordinated());
  int32_t child = claim_child_pid();
  if (child < 0)
    return child;
  fix_handle reply = fix_get_cc();
  if (fix_is_tag(reply)) {
    fix_handle pipes = open_pipes(false);
    fix_handle files = open_file_state(false);
    share_fork_resources(pipes, false);
    add_child(child, PROCESS_RESUME, reply, pipes, files, pgid);
    return child;
  }
  owner_destroy();
  for (size_t i = 0; i < namespace_count; ++i)
    fix_close(namespace_edits[i]);
  namespace_count = 0;
  state.fs.output[0].len = state.fs.output[1].len = 0;
  pid = child;
  wali_clear_sigchld();
  fix_close(resume_worker(reply));
  wali_deliver_sigchld();
  return 0;
}

static uint32_t read_pipe(uint32_t id) {
  size_t node = pipe_node(id);
  require(node != NONE);
  while (state.fs.nodes[node].pipe_pending && !state.fs.nodes[node].pipe_size) {
    if (vfork.active)
      return AGAIN;
    flatware_poll_wait(&(PipeWatch){.id = id, .read = true}, 1, NULL);
    if (wali_deliver_sigchld() == SIGNAL_INTERRUPT)
      return INTERRUPTED;
    node = pipe_node(id);
    require(node != NONE);
  }
  return 0;
}

uint32_t flatware_wait(int32_t requested, bool nonblocking, uint32_t *reaped,
                       uint32_t *status) {
  enum WaitSelection selection = requested == -1 ? WAIT_ANY_CHILD :
                                 requested > 0 ? WAIT_CHILD_PID : WAIT_CHILD_GROUP;
  uint32_t target = requested == 0 ? pgid :
                    requested < -1 ? (uint32_t)(-(int64_t)requested) :
                    requested > 0 ? (uint32_t)requested : 0;
  *reaped = *status = 0;
  if (vfork.active)
    return 10;
  bool interrupted = false;
  for (;;) {
    size_t matches = 0;
    for (size_t i = 0; i < owner.count; ++i) {
      Process *child = owner.processes[i];
      if (!is_child(child) ||
          (selection == WAIT_CHILD_PID && child->pid != target) ||
          (selection == WAIT_CHILD_GROUP && child->pgid != target))
        continue;
      ++matches;
      if (child->state != PROCESS_EXITED)
        continue;
      *reaped = child->pid;
      *status = child_status(child);
      remove_process(child);
      return 0;
    }
    if (!matches || nonblocking)
      return matches ? 0 : 10;
    if (interrupted)
      return 4;
    if (!run_children())
      escape_poll(NULL, 0, NULL);
    interrupted = wali_deliver_sigchld() == SIGNAL_INTERRUPT;
  }
}

static int32_t process_integer_effect(enum ProcessEffect effect,
                                      fix_handle data) {
  int32_t result = integer(process_effect(effect, data), 4);
  wali_deliver_sigchld();
  return result;
}

static Signal make_signal(int32_t target, int32_t number) {
  Signal signal = {.target = target > 0 || target == -1 ? target : 0,
                   .number = target > 0 ? (uint32_t)target :
                             target < -1 ? (uint32_t)(-(int64_t)target) : pgid,
                   .sender = pid, .signal = number};
  return signal;
}

static int32_t relay_signal(const Signal *signal) {
  return process_integer_effect(
      EFFECT_KILL, fix_create_blob_from_range(0, signal, sizeof(*signal)));
}

static bool group_exists(uint32_t group) {
  int known = group_known(group);
  if (known >= 0 || vfork.active)
    return known > 0;
  Signal probe = {.target = 0, .number = group, .sender = pid};
  return relay_signal(&probe) == 0;
}

int32_t flatware_getpgid(int32_t target) {
  if (target < 0)
    return -3;
  if (!target || (uint32_t)target == pid)
    return pgid;
  if (vfork.active && (uint32_t)target == ppid)
    return vfork.pgid;
  bool relay;
  int32_t group = local_group(target, &relay);
  if (!relay)
    return group;
  if (vfork.active)
    return -38;
  return process_integer_effect(EFFECT_GETPGID, fix_create_blob_i32(target));
}

int32_t flatware_setpgid(int32_t target, int32_t group) {
  if (!group)
    group = target ? target : (int32_t)pid;
  if (group < 0)
    return -22;
  if (!target || (uint32_t)target == pid) {
    if (!vfork.active && !ppid)
      return -1;
    if ((uint32_t)group != pid && !group_exists(group))
      return -1;
    pgid = group;
    return 0;
  }
  if (vfork.active)
    return -3;
  Process *child = pid_owner(target);
  if (!child || child->pid != (uint32_t)target)
    return -3;
  if (child->execed)
    return -13;
  if (group != target && !group_exists(group))
    return -1;
  child->pgid = group;
  return 0;
}

int32_t flatware_kill(int32_t target, int32_t number) {
  if (!is_coordinated() || vfork.active)
    return -38;
  Signal signal = make_signal(target, number);
  bool found;
  if (!route_signal(&signal, &found))
    return relay_signal(&signal);
  if (owner.terminate)
    terminate_self();
  return found ? 0 : -3;
}

static void install_children(fix_handle children, fix_handle pipes,
                             fix_handle files, fix_handle names) {
  owner_start();
  for (size_t i = 0, count = local_length(children); i < count; ++i) {
    fix_handle record = entry(children, i);
    process_from_record(record, entry(record, RECORD_NAMES), pid);
  }
  absorb_resources(pipes, files);
  fix_handle own = open_pipes(false);
  store_live_pipes(own);
  set_process_resources(&owner.resources, owner.self, own,
                        open_file_state(false));
  refresh_own_pipes();
  commit_names(&owner.resources, names);
  owner.self->namespace = (NamespaceView){.from = owner.resources.namespace_count};
}

static uint32_t run_personality(fix_handle job, fix_handle pipes,
                                fix_handle files);

uint32_t flatware_exec(ExecImage image, const Bytes *arguments, size_t argc,
                       const Bytes *environment, size_t envc) {
  fix_handle input = current_input();
  fix_handle closure[] = {entry(input, 0), image.program, image.compiler};
  fix_handle process[] = {
      descriptor_table(), fix_create_blob_i32(pid), fix_create_blob_i32(ppid),
      make_tree(NULL, 0), make_tree(NULL, 0), fix_create_blob_i32(spawn_pid),
      current_directory(), make_tree(NULL, 0),
      fix_create_blob_i64(wali_signal_mask()),
      fix_create_blob_i32(wali_sigchld_pending()), make_tree(NULL, 0),
      fix_create_blob_i64(0), fix_create_blob_i32(0), fix_create_blob_i32(pgid),
      make_tree(NULL, 0), fix_create_blob_i32(state.umask)};
  fix_handle clock[] = {fix_create_blob_i64(state.time),
                       fix_create_blob_i64(state.clock_read)};
  fix_handle job[] = {entry(input, 0),
                      make_tree(closure, 3),
                      byte_tree(arguments, argc),
                      byte_tree(environment, envc),
                      make_tree(NULL, 0),
                      entry(input, 5),
                      make_tree(clock, 2),
                      make_tree(process, CONTEXT_FIELDS)};
  if (vfork.active) {
    vfork.job = make_tree(job, 8);
    vfork.exec = true;
    return 0;
  }
  if (WALI_LAUNCHER) {
    state.exit_status = run_personality(make_tree(job, 8), open_pipes(true),
                                        open_file_state(false));
    return 0;
  }
  require(is_coordinated());
  fix_close(process_effect(EFFECT_EXEC, make_tree(job, 8)));
  __builtin_unreachable();
}

static uint32_t run_personality(fix_handle job, fix_handle pipes,
                                fix_handle files) {
  owner_start();
  Resources *resources = &owner.resources;
  fix_handle initial_pipes = new_pipes();
  store_resources(&resources->pipes, initial_pipes, 7, false);
  fix_close(initial_pipes);
  Process *init = add_process(1, 0, 1, job_state(job), job, 0);
  set_process_resources(resources, init, pipes, files);
  grant_lease(init);
  while (init->state != PROCESS_EXITED) {
    if (run_owner_wave())
      continue;
    require(owner.wave.deadline != UINT64_MAX &&
            owner.wave.deadline > resources->time);
    resources->time = owner.wave.deadline;
  }
  Filesystem *fs = &state.fs;
  fix_handle *roots = malloc(fs->roots.len * sizeof(fix_handle));
  require(roots);
  entries(fs->snapshot, 0, roots, fs->roots.len);
  for (size_t i = 1; i <= 2; ++i) {
    if (local_length(roots[i]) != 4)
      continue;
    Bytes *output = &fs->nodes[fs->roots.data[i]].bytes;
    fix_handle fields[] = {entry(roots[i], 0), entry(roots[i], 1),
                           fix_create_blob_from_range(0, output->data, output->len)};
    fix_close(roots[i]);
    roots[i] = make_tree(fields, 3);
  }
  fix_close(fs->snapshot);
  fs->snapshot = make_tree(roots, fs->roots.len);
  free(roots);
  uint32_t status = init->status;
  owner_destroy();
  free(batch_paths.nodes);
  free(batch_paths.roots);
  batch_paths.nodes = NULL;
  batch_paths.roots = NULL;
  batch_paths.count = batch_paths.capacity = 0;
  return status;
}
__attribute__((export_name("_fix_apply"))) fix_handle apply(fix_handle input) {
  uint64_t length = fix_len(input);
  require((length == 8 && !WALI_LAUNCHER) ||
          (length == 7 && !WALI_PROCESS));
  coordinated_input = length == 8;
  input = tree(input, length);
  set_input(input);
  state = (State){.umask = 022, .fs = {
      .read_pipe = is_coordinated() ? read_pipe : NULL,
      .release_open_file = release_open_file,
      .inode = is_coordinated() ? coordinated_inode : NULL,
      .change_name = is_coordinated() ? change_name : NULL}};
  fix_handle fields[8];
  entries(input, 0, fields, length);
  fix_close(fields[0]);
  fix_close(fields[1]);
  if (is_coordinated()) {
    fix_handle clock[2];
    entries(fields[6], 0, clock, 2);
    fix_close(fields[6]);
    state.time = integer(clock[0], 8);
    state.clock_read = integer(clock[1], 8);
  } else {
    state.time = integer(fields[6], 8);
  }
  mt19937_seed(&state.random, integer(fields[5], 8));
  state.arguments = byte_list(fields[2], &state.argument_count);
  size_t title_length = state.argument_count ? state.argument_count - 1 : 0;
  for (size_t i = 0; i < state.argument_count; ++i) {
    require(state.arguments[i].len <= SIZE_MAX - title_length);
    title_length += state.arguments[i].len;
  }
  Bytes title = bytes_allocate(title_length);
  size_t title_offset = 0;
  for (size_t i = 0; i < state.argument_count; ++i) {
    if (i)
      title.data[title_offset++] = ' ';
    memcpy(title.data + title_offset, state.arguments[i].data,
           state.arguments[i].len);
    title_offset += state.arguments[i].len;
  }
  fix_advise(input, "fix::title", 10, title.data, title.len);
  free(title.data);
  state.environment = byte_list(fields[3], &state.environment_count);
  load_filesystem(fields[4]);
  fix_handle children = 0, pipes = 0, files = 0, names = 0;
  if (!is_coordinated()) {
    wali_init_cwd();
  } else {
    fix_handle context[CONTEXT_FIELDS];
    require(local_length(fields[7]) == CONTEXT_FIELDS);
    entries(fields[7], 0, context, CONTEXT_FIELDS);
    fix_close(fields[7]);
    inode_reset(&inode_edits, context[CONTEXT_INODES]);
    inode_cursor = integer(context[CONTEXT_INODE_CURSOR], 8);
    spawn_pid = integer(context[CONTEXT_SPAWN_PID], 4);
    spawn_end = integer(context[CONTEXT_SPAWN_END], 4);
    add_range(&owner.leases, (PidRange){spawn_pid, spawn_end});
    wali_start_signals(integer(context[CONTEXT_SIGNAL_MASK], 8),
                       integer(context[CONTEXT_SIGCHLD], 4));
    pipes = context[3];
    install_pipes(pipes);
    files = context[4];
    install_open_files(files);
    children = context[CONTEXT_CHILDREN];
    names = context[CONTEXT_NAMES];
    install_descriptors(context[0]);
    fix_handle cwd = context[CONTEXT_CWD];
    if (local_length(cwd)) {
      fix_handle location[4];
      entries(cwd, 0, location, 4);
      state.fs.cwd = (Descriptor){.node = location_node(location[0], location[1]),
                                  .rights = integer(location[2], 8),
                                  .inheriting = integer(location[3], 8),
                                  .active = true};
    }
    fix_close(cwd);
    pid = integer(context[1], 4);
    ppid = integer(context[2], 4);
    pgid = integer(context[CONTEXT_PGID], 4);
    state.umask = integer(context[CONTEXT_UMASK], 4);
    fix_close(context[0]);
  }
  if (WALI_LAUNCHER || is_coordinated()) {
    size_t size = state.fs.roots.len * sizeof(MountVersion);
    state.fs.mount_versions = malloc(size);
    require(state.fs.mount_versions);
    memset(state.fs.mount_versions, 0, size);
    if (is_coordinated()) {
      state.fs.observe_path = observe_path;
      state.fs.load_internal = lookup_load;
    }
  }
  if (children) {
    if (local_length(children))
      install_children(children, pipes, files, names);
    fix_close(children);
    fix_close(pipes);
    fix_close(files);
    fix_close(names);
  }
  if (WALI_LAUNCHER) {
    wali_start_init();
  } else {
    wali_deliver_sigchld();
    guest_run();
  }
  input = current_input();
  fix_handle result = process_result();
  owner_destroy();
  fix_detach_blob(1, 0);
  destroy_filesystem(&state.fs);
  set_input(0);
  fix_close(input);
  for (size_t i = 0; i < state.argument_count; ++i)
    free(state.arguments[i].data);
  for (size_t i = 0; i < state.environment_count; ++i)
    free(state.environment[i].data);
  free(state.arguments);
  free(state.environment);
  free(namespace_edits);
  free(worker_paths.items);
  worker_paths = (PathAccesses){0};
  return result;
}
