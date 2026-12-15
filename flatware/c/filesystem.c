#include "flatware.h"
#define TRY(expression)                                                        \
  do {                                                                         \
    uint32_t error = (expression);                                             \
    if (error)                                                                 \
      return error;                                                            \
  } while (0)
uint64_t node_size(const Node *n) {
  if (node_character_device(n))
    return 0;
  if (!(n->loaded & NODE_CONTENT))
    return n->stat.size;
  return !node_file(n) || n->stat.filetype == SYMBOLIC_LINK ? n->bytes.len
         : !node_directory(n)              ? n->children.len - n->removed_children
                                                            : n->stat.size;
}
bool node_character_device(const Node *node) {
  return !node->stream && !node->stat.dev &&
         node->stat.filetype == CHARACTER_DEVICE;
}
bool fs_rdev(Filesystem *fs, size_t node, uint64_t *number) {
  *number = 0;
  if (!node_character_device(&fs->nodes[node]))
    return true;
  fs_load(fs, node, NODE_CONTENT);
  const Bytes *device = &fs->nodes[node].bytes;
  if (device->len != sizeof(*number))
    return false;
  *number = load_le(device->data, sizeof(*number));
  return true;
}
uint64_t fs_device(Filesystem *fs, size_t node) {
  uint64_t number;
  return fs_rdev(fs, node, &number) &&
                 (number == NULL_DEVICE || number == LOG_DEVICE)
             ? number
             : 0;
}
uint64_t fs_size(Filesystem *fs, size_t node) {
  if (fs->observe_path)
    fs->observe_path(fs, node, NULL,
                     fs->nodes[node].stat.filetype == 3 ? PATH_LIST
                                                        : PATH_VALUE);
  if (!(fs->nodes[node].loaded & NODE_CONTENT))
    fs_load(fs, node, NODE_SIZE);
  return node_size(&fs->nodes[node]);
}
uint64_t fs_inode(Filesystem *fs, size_t node) {
  return fs->inode ? fs->inode(fs, node, false) : fs->nodes[node].stat.ino;
}
uint64_t fs_stat_size(Filesystem *fs, size_t node) {
  fs_load(fs, node, NODE_STAT | NODE_STAT_SIZE);
  return node_size(&fs->nodes[node]);
}
static MountVersion *mount_version(Filesystem *fs, size_t root) {
  if (!fs->mount_versions || fs->nodes[root].pipe_id ||
      fs->nodes[root].read_only)
    return NULL;
  size_t index = fs->nodes[root].input_index;
  if (index == NONE)
    return NULL;
  require(index < fs->roots.len && fs->roots.data[index] == root);
  return &fs->mount_versions[index];
}
void fs_observe_mount(Filesystem *fs, size_t index) {
  if (!fs->mount_versions || fs->nodes[index].read_only ||
      fs->nodes[index].pipe_id || fs->nodes[index].detached_identity)
    return;
  while (fs->nodes[index].parent != NONE)
    index = fs->nodes[index].parent;
  MountVersion *version = mount_version(fs, index);
  if (version)
    version->access |= MOUNT_READ;
}
void fs_changed(Filesystem *fs, size_t index, unsigned fields) {
  require(fs->revision < UINT64_MAX);
  ++fs->revision;
  fs->writes_started |= fields != 0;
  Node *node = &fs->nodes[index];
  if (fs->inode && node->parent != NONE && node->stat.nlink &&
      node->stat.filetype != 3 && (fields & (NODE_STAT | NODE_CONTENT)) &&
      !(fields & NODE_NAME))
    fs->inode(fs, index, true);
  if (fields && fs->observe_path && fs->nodes[index].stat.filetype != 3)
    fs->observe_path(fs, index, NULL, PATH_PUT);
  fs->nodes[index].changed |= fields;
  if (fs->nodes[index].detached_identity) {
    fs->nodes[index].detached_changed |= fields != 0;
    return;
  }
  fs->snapshot_dirty |= fields != 0;
  size_t root = index;
  while (fs->nodes[root].parent != NONE) {
    root = fs->nodes[root].parent;
    fs->nodes[root].changed |= NODE_CONTENT;
  }
  if (fields) {
    MountVersion *version = mount_version(fs, root);
    if (version) {
      version->revision = fs->revision;
      version->access |= MOUNT_READ | MOUNT_WRITE;
    }
  }
}
void node_modified(Filesystem *fs, size_t index, uint64_t time) {
  Node *n = &fs->nodes[index];
  n->stat.size = node_size(n);
  if (!n->stream)
    n->stat.mtim = n->stat.ctim = time;
  fs_changed(fs, index, NODE_STAT | NODE_CONTENT);
}
uint32_t node_file(const Node *n) {
  if (n->stat.dev)
    return NOTSUP;
  return n->stat.filetype == 3                ? ISDIR
         : n->stat.filetype == 4 || n->stream ? 0
                                              : NOTSUP;
}
uint32_t node_directory(const Node *n) {
  if (n->stat.dev)
    return NOTSUP;
  return n->stat.filetype == 3 ? 0
         : n->stat.filetype == 4 || n->stat.filetype == CHARACTER_DEVICE ? NOTDIR
                                                                        : NOTSUP;
}
void stat_encode(const Stat *s, uint8_t output[64]) {
  memset(output, 0, 64);
  put_le(output, s->dev, 8);
  put_le(output + 8, s->ino, 8);
  output[16] = s->filetype;
  uint64_t fields[] = {s->nlink, s->size, s->atim, s->mtim, s->ctim};
  for (size_t i = 0; i < 5; i++)
    put_le(output + 24 + i * 8, fields[i], 8);
}
void fs_init(Filesystem *fs, bool preopen) {
  require(fs->roots.len >= 3);
  fs->descriptor_count = preopen ? fs->roots.len : 3;
  fs->descriptors = reserve(fs->descriptors, &fs->descriptor_cap,
                            fs->descriptor_count, sizeof(Descriptor));
  size_t mount_capacity = 0;
  fs->mounts =
      reserve(NULL, &mount_capacity, fs->roots.len, sizeof(Descriptor));
  for (size_t fd = 0; fd < fs->roots.len; fd++) {
    size_t index = fs->roots.data[fd];
    require(index < fs->count);
    fs_load(fs, index, NODE_NAME | NODE_STAT);
    Node *node = &fs->nodes[index];
    bool directory = node->stat.filetype == 3;
    require((fd >= 3 || !directory) && (!node->read_only || directory));
    uint64_t rights = fd == 0 ? READ | RIGHT(3) | RIGHT(21)
                      : fd < 3
                          ? WRITE | RIGHT(0) | RIGHT(3) | RIGHT(4) | RIGHT(21)
                      : directory ? DIRECTORY_RIGHTS
                                  : FILE_RIGHTS;
    Descriptor descriptor = {
        .node = index,
        .rights = rights,
        .inheriting = directory ? FILE_RIGHTS | DIRECTORY_RIGHTS : 0,
        .preopen = fd >= 3 && directory,
        .active = true};
    fs->mounts[fd] = descriptor;
    fs->mounts[fd].active = descriptor.preopen;
    if (fd < fs->descriptor_count) {
      bool append = fd == 1 || fd == 2;
      descriptor.file = fs_new_open_file(fs, append ? fs_size(fs, index) : 0,
                                         append ? 1 : 0);
      ++fs_open_file(fs, descriptor.file)->references;
      fs->descriptors[fd] = descriptor;
    }
  }
}
void fs_destroy(Filesystem *fs) {
  for (size_t i = 0; i < fs->count; i++) {
    free(fs->nodes[i].name.data);
    free(fs->nodes[i].bytes.data);
    free(fs->nodes[i].children.data);
  }
  free(fs->nodes);
  free(fs->roots.data);
  free(fs->name_slots);
  free(fs->descriptors);
  free(fs->mounts);
  free(fs->mount_versions);
  free(fs->output[0].data);
  free(fs->output[1].data);
  free(fs->log.data);
  free(fs->files);
  memset(fs, 0, sizeof(*fs));
}
uint32_t fs_descriptor(Filesystem *fs, uint32_t fd, uint64_t rights,
                       Descriptor **result) {
  if (fd >= fs->descriptor_count || !fs->descriptors[fd].active)
    return BADF;
  Descriptor *d = &fs->descriptors[fd];
  if ((d->rights & rights) != rights)
    return NOTCAPABLE;
  *result = d;
  return 0;
}
uint32_t fs_observe_descriptor(Filesystem *fs, uint32_t fd, uint64_t rights,
                               Descriptor **result) {
  TRY(fs_descriptor(fs, fd, rights, result));
  fs_load(fs, (*result)->node, NODE_STAT);
  return 0;
}
uint32_t fs_set_flags(Filesystem *fs, uint32_t fd, uint32_t flags) {
  Descriptor *d;
  TRY(fs_descriptor(fs, fd, RIGHT(3), &d));
  if (flags & ~31u)
    return INVAL;
  fs_update_open_file(fs, d->file, fs_open_file(fs, d->file)->offset, flags);
  return 0;
}
uint32_t fs_path_descriptor(Filesystem *fs, PathBase fd, uint64_t rights,
                            Descriptor **result) {
  if (fd <= UINT32_MAX)
    return fs_observe_descriptor(fs, fd, rights, result);
  size_t index = (uint32_t)fd;
  if (fd != PATH_CWD && index >= fs->roots.len)
    return BADF;
  Descriptor *directory = fd == PATH_CWD ? &fs->cwd : &fs->mounts[index];
  if (!directory->active)
    return BADF;
  if ((directory->rights & rights) != rights)
    return NOTCAPABLE;
  *result = directory;
  return 0;
}
static size_t name_slot(const Node *node, size_t capacity) {
  return bytes_hash(node->name.data, node->name.len, node->parent) &
         (capacity - 1);
}

static void insert_name(Filesystem *fs, size_t child) {
  size_t slot = name_slot(&fs->nodes[child], fs->name_capacity);
  while (fs->name_slots[slot] && fs->name_slots[slot] != NONE)
    slot = (slot + 1) & (fs->name_capacity - 1);
  if (!fs->name_slots[slot])
    ++fs->names_used;
  fs->name_slots[slot] = child + 1;
  ++fs->names_live;
}

static void index_name(Filesystem *fs, size_t child) {
  if (fs->names_used >= fs->name_capacity / 2) {
    size_t previous_capacity = fs->name_capacity;
    size_t *previous = fs->name_slots;
    if (!previous_capacity) {
      fs->name_capacity = 16;
    } else if (fs->names_live >= previous_capacity / 4) {
      require(previous_capacity <= SIZE_MAX / (2 * sizeof(size_t)));
      fs->name_capacity *= 2;
    }
    fs->name_slots = malloc(fs->name_capacity * sizeof(size_t));
    require(fs->name_slots);
    memset(fs->name_slots, 0, fs->name_capacity * sizeof(size_t));
    fs->names_used = fs->names_live = 0;
    for (size_t i = 0; i < previous_capacity; ++i)
      if (previous[i] && previous[i] != NONE)
        insert_name(fs, previous[i] - 1);
    free(previous);
  }
  require(child < SIZE_MAX - 1);
  insert_name(fs, child);
}

static void unindex_name(Filesystem *fs, size_t child) {
  size_t slot = name_slot(&fs->nodes[child], fs->name_capacity);
  while (fs->name_slots[slot] != child + 1) {
    require(fs->name_slots[slot]);
    slot = (slot + 1) & (fs->name_capacity - 1);
  }
  fs->name_slots[slot] = NONE;
  --fs->names_live;
}

static void add_child_node(Filesystem *fs, size_t parent, size_t child) {
  Node *directory = &fs->nodes[parent];
  if (directory->indexed_children == directory->children.len) {
    index_name(fs, child);
    ++directory->indexed_children;
  }
  fs->nodes[child].directory_position = directory->children.len;
  indices_push(&directory->children, child);
}

static size_t indexed_child(Filesystem *fs, size_t parent, const uint8_t *name,
                            size_t len) {
  if (!fs->name_capacity)
    return NONE;
  size_t slot = bytes_hash(name, len, parent) & (fs->name_capacity - 1);
  size_t found = NONE;
  for (size_t item; (item = fs->name_slots[slot]);
       slot = (slot + 1) & (fs->name_capacity - 1)) {
    if (item == NONE)
      continue;
    Node *child = &fs->nodes[item - 1];
    if (child->parent == parent && bytes_equal(&child->name, name, len) &&
        (found == NONE ||
         child->directory_position < fs->nodes[found].directory_position))
      found = item - 1;
  }
  return found;
}

static size_t find_child(Filesystem *fs, size_t parent, const uint8_t *name,
                         size_t len) {
  (fs->load_internal ? fs->load_internal : fs_load)(fs, parent, NODE_CONTENT);
  size_t found = indexed_child(fs, parent, name, len);
  if (found != NONE) {
    if (fs->observe_path)
      fs->observe_path(fs, found, NULL, PATH_BIND);
    return found;
  }
  Node *directory = &fs->nodes[parent];
  while (directory->indexed_children < directory->children.len) {
    size_t child = directory->children.data[directory->indexed_children++];
    if (child == NONE)
      continue;
    (fs->load_internal ? fs->load_internal : fs_load)(fs, child, NODE_NAME);
    index_name(fs, child);
    if (bytes_equal(&fs->nodes[child].name, name, len)) {
      if (fs->observe_path)
        fs->observe_path(fs, child, NULL, PATH_BIND);
      return child;
    }
  }
  if (fs->observe_path) {
    Bytes missing = {.data = (uint8_t *)name, .len = len};
    fs->observe_path(fs, parent, &missing, PATH_BIND);
  }
  return NONE;
}
static uint32_t walk(Filesystem *fs, size_t root, size_t node, const Bytes *path,
                     bool follow, unsigned links, size_t *output,
                     Bytes *missing) {
  if (!path->len)
    return INVAL;
  for (size_t i = 0; i < path->len; i++)
    if (!path->data[i])
      return INVAL;
  if (path->data[0] == '/')
    return NOTCAPABLE;
  for (size_t start = 0; start < path->len;) {
    size_t end = start;
    while (end < path->len && path->data[end] != '/')
      end++;
    size_t next = end;
    while (next < path->len && path->data[next] == '/')
      ++next;
    size_t len = end - start;
    if (len) {
      TRY(node_directory(&fs->nodes[node]));
      const uint8_t *part = path->data + start;
      if (len == 1 && part[0] == '.') {
      } else if (len == 2 && part[0] == '.' && part[1] == '.') {
        if (node == root || fs->nodes[node].parent == NONE)
          return NOTCAPABLE;
        node = fs->nodes[node].parent;
      } else {
        size_t child = find_child(fs, node, part, len);
        if (child == NONE) {
          if (missing && end == path->len) {
            *output = node;
            *missing = bytes_copy(part, len);
          }
          return NOENT;
        }
        fs_load(fs, child, NODE_STAT);
        if (fs->nodes[child].stat.filetype == SYMBOLIC_LINK &&
            (follow || next < path->len)) {
          if (!links)
            return LOOP;
          if (fs->nodes[child].stat.dev)
            return NOTSUP;
          size_t suffix = path->len - end;
          uint64_t size = fs_size(fs, child);
          if (!size)
            return NOENT;
          if (size > SIZE_MAX - suffix)
            return OVERFLOW;
          Node *link = &fs->nodes[child];
          Bytes target = link->loaded & NODE_CONTENT
                             ? bytes_copy(link->bytes.data, size)
                             : fs_read_range(fs, child, 0, size);
          size_t length = target.len;
          if (suffix) {
            bytes_resize(&target, length + suffix);
            memcpy(target.data + length, path->data + end, suffix);
          }
          uint32_t error = walk(fs, root, node, &target, follow, links - 1,
                                output, missing);
          free(target.data);
          return error;
        }
        node = child;
      }
    }
    fs_load(fs, node, NODE_STAT);
    start = next;
  }
  if (path->data[path->len - 1] == '/')
    TRY(node_directory(&fs->nodes[node]));
  *output = node;
  return 0;
}
static uint32_t resolve(Filesystem *fs, PathBase fd, const Bytes *path,
                        bool follow, size_t *output, Bytes *missing) {
  Descriptor *d;
  TRY(fs_path_descriptor(fs, fd, 0, &d));
  size_t root = d->node;
  if (fd == PATH_CWD)
    while (fs->nodes[root].parent != NONE)
      root = fs->nodes[root].parent;
  TRY(node_directory(&fs->nodes[root]));
  return walk(fs, root, d->node, path, follow, 40, output, missing);
}
uint32_t fs_resolve(Filesystem *fs, PathBase fd, const Bytes *path,
                    bool follow, size_t *output) {
  return resolve(fs, fd, path, follow, output, NULL);
}
uint32_t fs_readlink(Filesystem *fs, PathBase fd, const Bytes *path,
                     size_t capacity, Bytes *target) {
  Descriptor *directory;
  TRY(fs_path_descriptor(fs, fd, RIGHT(15), &directory));
  size_t node;
  TRY(fs_resolve(fs, fd, path, false, &node));
  const Node *link = &fs->nodes[node];
  if (link->stat.dev)
    return NOTSUP;
  if (link->stat.filetype != SYMBOLIC_LINK)
    return INVAL;
  uint64_t length = fs_size(fs, node);
  size_t count = length < capacity ? (size_t)length : capacity;
  if (!count)
    *target = (Bytes){0};
  else if (fs->nodes[node].loaded & NODE_CONTENT)
    *target = bytes_copy(fs->nodes[node].bytes.data, count);
  else
    *target = fs_read_range(fs, node, 0, count);
  return 0;
}
static uint32_t path_parent(Filesystem *fs, PathBase fd, const Bytes *path,
                            size_t *parent, Bytes *name) {
  if (!path->len)
    return INVAL;
  if (path->data[0] == '/')
    return NOTCAPABLE;
  size_t end = path->len;
  while (end && path->data[end - 1] == '/')
    end--;
  size_t split = end;
  while (split && path->data[split - 1] != '/')
    split--;
  size_t len = end - split;
  const uint8_t *part = path->data + split;
  if (!len || (len == 1 && part[0] == '.') ||
      (len == 2 && part[0] == '.' && part[1] == '.'))
    return INVAL;
  for (size_t i = 0; i < len; i++)
    if (!part[i])
      return INVAL;
  Bytes prefix = split ? (Bytes){.data = path->data, .len = split - 1}
                       : (Bytes){.data = (uint8_t *)".", .len = 1};
  TRY(fs_resolve(fs, fd, &prefix, true, parent));
  TRY(node_directory(&fs->nodes[*parent]));
  *name = (Bytes){.data = (uint8_t *)part, .len = len};
  return 0;
}
static uint32_t create(Filesystem *fs, size_t parent, const Bytes *name,
                       uint8_t filetype, uint32_t mode, uint64_t time,
                       size_t *out) {
  if (fs->nodes[parent].read_only)
    return ROFS;
  TRY(node_directory(&fs->nodes[parent]));
  if (find_child(fs, parent, name->data, name->len) != NONE)
    return EXIST;
  require(fs->count < SIZE_MAX);
  fs->nodes = reserve(fs->nodes, &fs->cap, fs->count + 1, sizeof(Node));
  size_t index = fs->count++;
  fs->nodes[index] = (Node){.name = bytes_copy(name->data, name->len),
                            .stat = {.ino = index + 1,
                                     .nlink = 1,
                                     .atim = time,
                                     .mtim = time,
                                     .ctim = time,
                                     .mode = mode & MODE_MASK,
                                     .filetype = filetype},
                            .parent = parent,
                            .mount = fs->nodes[parent].mount,
                            .input_index = NONE,
                            .loaded = NODE_ALL,
                            .changed = NODE_ALL};
  add_child_node(fs, parent, index);
  if (fs->observe_path) {
    fs->observe_path(fs, index, NULL, PATH_CREATE | PATH_PUT);
    fs->observe_path(fs, parent, NULL, PATH_MEMBERS);
  }
  node_modified(fs, parent, time);
  if (fs->inode)
    fs->inode(fs, index, true);
  *out = index;
  return 0;
}
uint32_t fs_open(Filesystem *fs, PathBase fd, const Bytes *path,
                 bool follow, uint32_t oflags, uint64_t rights,
                 uint64_t inheriting, uint32_t flags, uint32_t mode, uint64_t time,
                 uint32_t *out) {
  if ((oflags & ~15u) || (flags & ~31u))
    return INVAL;
  Descriptor *parent;
  TRY(fs_path_descriptor(fs, fd, RIGHT(13), &parent));
  if ((rights | inheriting) & ~parent->inheriting)
    return NOTCAPABLE;
  if (oflags & 8)
    TRY(fs_path_descriptor(fs, fd, RIGHT(19), &parent));
  bool exclusive = (oflags & 5) == 5;
  size_t node;
  Bytes missing = {0};
  uint32_t error = resolve(fs, fd, path, follow && !exclusive, &node,
                           (oflags & 1) && !(oflags & 2) ? &missing : NULL);
  if (!error) {
    if (exclusive)
      return EXIST;
    if (fs->nodes[node].stat.filetype == SYMBOLIC_LINK)
      return LOOP;
  } else if (error == NOENT && (oflags & 1)) {
    error = fs_path_descriptor(fs, fd, RIGHT(10), &parent);
    if (!error) {
      if (missing.len)
        error = create(fs, node, &missing, 4, mode, time, &node);
      else
        error = (oflags & 2) || path->data[path->len - 1] == '/' ? NOTDIR
                                                               : NOENT;
    }
    free(missing.data);
    if (error)
      return error;
  } else
    return error;
  bool directory = !node_directory(&fs->nodes[node]);
  bool character = node_character_device(&fs->nodes[node]);
  if (character) {
    uint64_t number;
    if (!fs_rdev(fs, node, &number))
      return INVAL;
    if (!fs_device(fs, node))
      return NXIO;
  }
  if (!character && fs->nodes[node].read_only &&
      ((rights & WRITE) || (oflags & 8)))
    return ROFS;
  if (!character && !directory && node_file(&fs->nodes[node]))
    return NOTSUP;
  if ((oflags & 2) && !directory)
    return NOTDIR;
  if ((oflags & 8) && !character) {
    if (directory)
      return ISDIR;
    bytes_resize(&fs->nodes[node].bytes, 0);
    fs->nodes[node].loaded |= NODE_CONTENT;
    node_modified(fs, node, time);
  }
  error = fs_add_descriptor(
      fs,
      (Descriptor){.node = node,
                   .rights =
                       rights & (directory ? DIRECTORY_RIGHTS : FILE_RIGHTS),
                   .inheriting = directory ? inheriting : 0,
                   .file = fs_new_open_file(fs, 0, flags),
                   .active = true},
      0,
      out);
  return error;
}

OpenFile *fs_open_file(Filesystem *fs, size_t file) {
  require(file && file <= fs->file_count);
  return &fs->files[file - 1];
}

OpenFile *fs_observe_file(Filesystem *fs, size_t file) {
  OpenFile *description = fs_open_file(fs, file);
  description->observed |= description->inherited;
  return description;
}

size_t fs_new_open_file(Filesystem *fs, uint64_t offset, uint16_t flags) {
  size_t slot = 0;
  while (slot < fs->file_count &&
         (fs->files[slot].references || fs->files[slot].inherited))
    ++slot;
  if (slot == fs->file_count) {
    fs->files = reserve(fs->files, &fs->file_cap, slot + 1, sizeof(OpenFile));
    ++fs->file_count;
  } else if (fs->files[slot].named) {
    fs->release_open_file(&fs->files[slot]);
  }
  fs->files[slot] = (OpenFile){.offset = offset, .flags = flags};
  return slot + 1;
}

void fs_update_open_file(Filesystem *fs, size_t id, uint64_t offset,
                         uint16_t flags) {
  OpenFile *file = fs_observe_file(fs, id);
  if (file->offset == offset && file->flags == flags)
    return;
  fs->writes_started |= file->inherited;
  file->offset = offset;
  file->flags = flags;
  file->changed = file->inherited;
}

void fs_close_descriptor(Filesystem *fs, uint32_t fd) {
  Descriptor *descriptor = &fs->descriptors[fd];
  if (descriptor->active) {
    fs->writes_started |= fs->nodes[descriptor->node].pipe_shared;
    OpenFile *file = fs_open_file(fs, descriptor->file);
    require(file->references);
    --file->references;
    descriptor->active = false;
  }
}

void fs_set_descriptor(Filesystem *fs, uint32_t slot, Descriptor descriptor) {
  if (!descriptor.file)
    descriptor.file = fs_new_open_file(fs, 0, 0);
  ++fs_open_file(fs, descriptor.file)->references;
  if (slot >= fs->descriptor_count) {
    size_t count = (size_t)slot + 1;
    fs->descriptors = reserve(fs->descriptors, &fs->descriptor_cap, count,
                              sizeof(Descriptor));
    memset(fs->descriptors + fs->descriptor_count, 0,
           (count - fs->descriptor_count) * sizeof(Descriptor));
    fs->descriptor_count = count;
  }
  fs_close_descriptor(fs, slot);
  fs->descriptors[slot] = descriptor;
}

uint32_t fs_add_descriptor(Filesystem *fs, Descriptor descriptor,
                           uint32_t minimum, uint32_t *out) {
  size_t slot = minimum;
  while (slot < fs->descriptor_count && fs->descriptors[slot].active)
    ++slot;
  if (slot >= UINT32_MAX)
    return OVERFLOW;
  fs_set_descriptor(fs, slot, descriptor);
  *out = (uint32_t)slot;
  return 0;
}

uint32_t fs_pipe(Filesystem *fs, bool close_on_exec, uint16_t flags,
                 uint32_t fds[2]) {
  size_t node = 0;
  while (node < fs->count &&
         (!fs->nodes[node].pipe_id || fs->nodes[node].stat.nlink))
    ++node;
  if (node == fs->count) {
    require(fs->count < SIZE_MAX);
    ++fs->count;
    fs->nodes = reserve(fs->nodes, &fs->cap, fs->count, sizeof(Node));
  }
  require(fs->next_pipe < UINT32_MAX);
  fs->nodes[node] = (Node){.stat = {.ino = node + 1, .filetype = 6, .nlink = 1},
                           .parent = NONE,
                           .input_index = NONE,
                           .loaded = NODE_ALL,
                           .pipe_id = ++fs->next_pipe};
  Descriptor descriptor = {.node = node,
                           .rights = READ | RIGHT(3),
                           .file = fs_new_open_file(fs, 0, flags),
                           .active = true,
                           .close_on_exec = close_on_exec};
  uint32_t error = fs_add_descriptor(fs, descriptor, 0, &fds[0]);
  if (!error) {
    descriptor.rights = WRITE | RIGHT(3);
    descriptor.file = fs_new_open_file(fs, 0, flags);
    error = fs_add_descriptor(fs, descriptor, 0, &fds[1]);
    if (error)
      fs_close_descriptor(fs, fds[0]);
  }
  if (error)
    fs->nodes[node].stat.nlink = 0;
  else if (fs->inode)
    fs->nodes[node].inode = fs_inode(fs, node);
  return error;
}
bool fs_pipe_has_writer(const Filesystem *fs, size_t node) {
  for (size_t i = 0; i < fs->descriptor_count; ++i) {
    const Descriptor *descriptor = &fs->descriptors[i];
    if (descriptor->active && descriptor->node == node &&
        (descriptor->rights & WRITE))
      return true;
  }
  return false;
}

uint32_t fs_read(Filesystem *fs, uint32_t fd, size_t count, bool positioned,
                  uint64_t offset, Bytes *out) {
  Descriptor *d;
  TRY(fs_observe_descriptor(fs, fd, READ, &d));
  Node *n = &fs->nodes[d->node];
  if (n->pipe_id) {
    if (positioned)
      return SPIPE;
    *out = (Bytes){0};
    bool blocking = count && !n->pipe_size && fs->read_pipe &&
                    !(fs_observe_file(fs, d->file)->flags & 4);
    if (blocking) {
      uint32_t status = fs->read_pipe(n->pipe_id);
      if (status) {
        if (status == AGAIN) {
          n->pipe_observed |= n->pipe_shared;
          n->pipe_writers_observed |= n->pipe_shared;
        }
        return status;
      }
      TRY(fs_observe_descriptor(fs, fd, READ, &d));
      n = &fs->nodes[d->node];
    }
    if (count)
      n->pipe_observed |= n->pipe_shared;
    if (n->pipe_size && count) {
      fs->writes_started |= n->pipe_shared;
      *out = pipe_read(n, count);
      n->pipe_changed = true;
    } else if (count) {
      bool local_writer = fs_pipe_has_writer(fs, d->node);
      n->pipe_writers_observed |= n->pipe_shared && (blocking || !local_writer);
      if (n->pipe_pending || local_writer)
        return AGAIN;
    }
    return 0;
  }
  if (positioned && n->stream)
    return SPIPE;
  if (positioned && !(d->rights & SEEK))
    return NOTCAPABLE;
  *out = (Bytes){0};
  if (fs_device(fs, d->node))
    return 0;
  TRY(node_file(n));
  if (!count)
    return 0;
  OpenFile *file = positioned ? NULL : fs_observe_file(fs, d->file);
  uint64_t position = positioned ? offset : file->offset;
  uint64_t size = fs_size(fs, d->node);
  uint64_t start = position < size ? position : size;
  size_t len = count < size - start ? count : size - start;
  if (!positioned && len > UINT64_MAX - position)
    return OVERFLOW;
  if (len)
    *out = n->loaded & NODE_CONTENT
               ? (Bytes){.data = n->bytes.data + start, .len = len}
               : fs_read_range(fs, d->node, start, len);
  if (!positioned)
    fs_update_open_file(fs, d->file, position + len, file->flags);
  return 0;
}
static bool output_stream(const Filesystem *fs, size_t node) {
  return (fs->roots.len > 1 && node == fs->roots.data[1]) ||
         (fs->roots.len > 2 && node == fs->roots.data[2]);
}

uint32_t fs_write(Filesystem *fs, uint32_t fd, size_t count, bool positioned,
                  uint64_t offset, uint64_t time, Bytes *out) {
  Descriptor *d;
  TRY(fs_observe_descriptor(fs, fd, WRITE, &d));
  if (fs->mount_versions && output_stream(fs, d->node)) {
    if (positioned)
      return SPIPE;
    Node *node = &fs->nodes[d->node];
    if (node->stat.size > SIZE_MAX || count > SIZE_MAX - node->stat.size)
      return OVERFLOW;
    *out = (Bytes){0};
    if (count) {
      fs->writes_started = true;
      Bytes *pending = &fs->output[node->input_index - 1];
      size_t start = pending->len;
      bytes_resize(pending, start + count);
      *out = (Bytes){.data = pending->data + start, .len = count};
      node->stat.size += count;
      fs->mount_versions[node->input_index].access |= MOUNT_APPEND;
    }
    return 0;
  }
  Node *n = &fs->nodes[d->node];
  uint64_t device = fs_device(fs, d->node);
  if (device) {
    if (positioned && !(d->rights & SEEK))
      return NOTCAPABLE;
    *out = (Bytes){.len = count};
    if (device == LOG_DEVICE) {
      size_t start = fs->log.len;
      bytes_resize(&fs->log, start + count);
      out->data = fs->log.data + start;
    }
    return 0;
  }
  if (n->read_only)
    return ROFS;
  if (n->pipe_id) {
    if (positioned)
      return SPIPE;
    *out = (Bytes){0};
    if (count > UINT64_MAX - n->pipe_size) {
      n->pipe_observed |= n->pipe_shared;
      return OVERFLOW;
    }
    if (count) {
      fs->writes_started |= n->pipe_shared;
      *out = pipe_write(n, count);
      n->pipe_changed = true;
    }
    return 0;
  }
  if (positioned && n->stream)
    return SPIPE;
  if (positioned && !(d->rights & SEEK))
    return NOTCAPABLE;
  bool captured = output_stream(fs, d->node);
  OpenFile *file = positioned || captured ? NULL : fs_observe_file(fs, d->file);
  uint64_t position = offset;
  if (!positioned)
    position = captured || (file->flags & 1) ? fs_size(fs, d->node)
                                             : file->offset;
  if (position > SIZE_MAX || count > SIZE_MAX - (size_t)position)
    return OVERFLOW;
  TRY(node_file(n));
  *out = (Bytes){0};
  if (!count)
    return 0;
  fs_load(fs, d->node, NODE_CONTENT);
  n = &fs->nodes[d->node];
  size_t end = (size_t)position + count;
  if (end > n->bytes.len) {
    n->bytes.data = reserve(n->bytes.data, &n->bytes.cap, end, 1);
    if (position > n->bytes.len)
      memset(n->bytes.data + n->bytes.len, 0, (size_t)position - n->bytes.len);
    n->bytes.len = end;
  }
  *out = (Bytes){.data = n->bytes.data + (size_t)position, .len = count};
  node_modified(fs, d->node, time);
  if (!positioned && !captured)
    fs_update_open_file(fs, d->file, end, file->flags);
  return 0;
}
uint32_t fs_seek(Filesystem *fs, uint32_t fd, int64_t delta, uint32_t whence,
                 uint64_t *output) {
  Descriptor *d;
  TRY(fs_observe_descriptor(fs, fd, 0, &d));
  Node *n = &fs->nodes[d->node];
  if (n->pipe_id)
    return SPIPE;
  if (fs_device(fs, d->node)) {
    TRY(fs_descriptor(fs, fd, SEEK, &d));
    *output = 0;
    return whence <= 4 ? 0 : INVAL;
  }
  TRY(node_file(n));
  if (n->stat.filetype == 2)
    return SPIPE;
  TRY(fs_descriptor(fs, fd, SEEK, &d));
  if (whence > 2)
    return INVAL;
  OpenFile *file = whence == 1 ? fs_observe_file(fs, d->file)
                               : fs_open_file(fs, d->file);
  uint64_t base = whence == 0   ? 0
                  : whence == 1 ? file->offset
                                : fs_size(fs, d->node),
           offset;
  if (delta < 0) {
    uint64_t magnitude = (uint64_t)(-(delta + 1)) + 1;
    if (magnitude > base)
      return INVAL;
    offset = base - magnitude;
  } else {
    if ((uint64_t)delta > UINT64_MAX - base)
      return INVAL;
    offset = base + (uint64_t)delta;
  }
  fs_update_open_file(fs, d->file, offset, file->flags);
  *output = offset;
  return 0;
}
uint32_t fs_resize(Filesystem *fs, size_t node, uint64_t size, uint64_t time) {
  if (fs->nodes[node].read_only)
    return ROFS;
  if (output_stream(fs, node))
    return INVAL;
  if (size > SIZE_MAX)
    return OVERFLOW;
  TRY(node_file(&fs->nodes[node]));
  if (size)
    fs_load(fs, node, NODE_CONTENT);
  bytes_resize(&fs->nodes[node].bytes, (size_t)size);
  fs->nodes[node].loaded |= NODE_CONTENT;
  node_modified(fs, node, time);
  return 0;
}
uint32_t fs_set_times(Filesystem *fs, size_t node, uint64_t atim, uint64_t mtim,
                      uint32_t flags, uint64_t time) {
  if (fs->nodes[node].read_only)
    return ROFS;
  if ((flags & ~15u) || (flags & 3) == 3 || (flags & 12) == 12)
    return INVAL;
  if (fs->observe_path && fs->nodes[node].stat.filetype == 3)
    fs->observe_path(fs, node, NULL, PATH_COARSE);
  Stat *stat = &fs->nodes[node].stat;
  if (flags & SET_ATIME)
    stat->atim = atim;
  if (flags & SET_ATIME_NOW)
    stat->atim = time;
  if (flags & SET_MTIME)
    stat->mtim = mtim;
  if (flags & SET_MTIME_NOW)
    stat->mtim = time;
  stat->ctim = time;
  fs_changed(fs, node, NODE_STAT);
  return 0;
}
uint32_t fs_set_mode(Filesystem *fs, size_t node, uint32_t mode, uint64_t time) {
  fs_load(fs, node, NODE_STAT);
  Node *target = &fs->nodes[node];
  if (target->read_only)
    return ROFS;
  if (fs->observe_path && target->stat.filetype == 3)
    fs->observe_path(fs, node, NULL, PATH_COARSE);
  target->stat.mode = mode & MODE_MASK;
  target->stat.ctim = time;
  fs_changed(fs, node, NODE_STAT);
  return 0;
}
uint32_t fs_mkdir(Filesystem *fs, PathBase fd, const Bytes *path, uint32_t mode,
                  uint64_t time) {
  Descriptor *d;
  TRY(fs_path_descriptor(fs, fd, RIGHT(9), &d));
  size_t parent, node;
  if (!fs_resolve(fs, fd, path, false, &node))
    return EXIST;
  Bytes name = {0};
  TRY(path_parent(fs, fd, path, &parent, &name));
  return create(fs, parent, &name, 3, mode, time, &node);
}
uint32_t fs_symlink(Filesystem *fs, const Bytes *target, PathBase fd,
                    const Bytes *path, uint64_t time) {
  Descriptor *d;
  TRY(fs_path_descriptor(fs, fd, RIGHT(24), &d));
  if (!target->len)
    return NOENT;
  for (size_t i = 0; i < target->len; ++i)
    if (!target->data[i])
      return INVAL;
  if (path->len && path->data[path->len - 1] == '/')
    return NOTDIR;
  size_t parent, node;
  Bytes name;
  TRY(path_parent(fs, fd, path, &parent, &name));
  TRY(create(fs, parent, &name, SYMBOLIC_LINK, 0777, time, &node));
  fs->nodes[node].bytes = bytes_copy(target->data, target->len);
  fs->nodes[node].stat.size = target->len;
  return 0;
}
static void remove_child(Filesystem *fs, size_t directory, size_t child) {
  Node *parent = &fs->nodes[directory];
  size_t position = fs->nodes[child].directory_position;
  require(position < parent->children.len &&
          parent->children.data[position] == child);
  if (position < parent->indexed_children)
    unindex_name(fs, child);
  parent->children.data[position] = NONE;
  ++parent->removed_children;
  if (parent->removed_children >= parent->children.len - parent->removed_children) {
    size_t retained = 0, indexed = 0;
    for (size_t i = 0; i < parent->children.len; ++i) {
      size_t entry = parent->children.data[i];
      if (entry != NONE) {
        indexed += i < parent->indexed_children;
        fs->nodes[entry].directory_position = retained;
        parent->children.data[retained++] = entry;
      }
    }
    parent->children.len = retained;
    parent->indexed_children = indexed;
    parent->removed_children = 0;
  }
}
uint32_t fs_unlink(Filesystem *fs, PathBase fd, const Bytes *path,
                   bool directory, uint64_t time) {
  Descriptor *d;
  TRY(fs_path_descriptor(fs, fd, RIGHT(directory ? 25 : 26), &d));
  size_t root = d->node, node;
  TRY(fs_resolve(fs, fd, path, false, &node));
  if (node == root || fs->nodes[node].parent == NONE)
    return NOTCAPABLE;
  Node *n = &fs->nodes[node];
  if (n->read_only)
    return ROFS;
  if (!node_directory(n)) {
    if (!directory)
      return ISDIR;
    if (fs_size(fs, node))
      return NOTEMPTY;
  } else if (directory)
    return NOTDIR;
  size_t parent = n->parent;
  n->stat.nlink = 0;
  n->stat.ctim = time;
  if (fs->change_name)
    fs->change_name(fs, node, NONE, NULL);
  remove_child(fs, parent, node);
  node_modified(fs, parent, time);
  if (n->detached_identity)
    n->changed |= NODE_STAT;
  else
    fs_changed(fs, node, NODE_STAT);
  return 0;
}
uint32_t fs_rename(Filesystem *fs, PathBase old_fd, const Bytes *old_path,
                   PathBase new_fd, const Bytes *new_path, uint64_t time) {
  Descriptor *d;
  TRY(fs_path_descriptor(fs, old_fd, RIGHT(16), &d));
  size_t root = d->node;
  TRY(fs_path_descriptor(fs, new_fd, RIGHT(17), &d));
  size_t node;
  TRY(fs_resolve(fs, old_fd, old_path, false, &node));
  if (fs->nodes[node].read_only)
    return ROFS;
  if (new_path->len && new_path->data[new_path->len - 1] == '/')
    TRY(node_directory(&fs->nodes[node]));
  if (node == root || fs->nodes[node].parent == NONE)
    return NOTCAPABLE;
  size_t old_parent = fs->nodes[node].parent, new_parent;
  Bytes name = {0};
  TRY(path_parent(fs, new_fd, new_path, &new_parent, &name));
  if (fs->inode && fs->nodes[node].mount != fs->nodes[new_parent].mount)
    return XDEV;
  if (fs->nodes[new_parent].read_only)
    return ROFS;
  for (size_t ancestor = new_parent; ancestor != NONE;
       ancestor = fs->nodes[ancestor].parent)
    if (ancestor == node) {
      return INVAL;
    }
  size_t existing = find_child(fs, new_parent, name.data, name.len);
  if (existing == node) {
    return 0;
  }
  if (existing != NONE) {
    bool directory = !node_directory(&fs->nodes[node]);
    fs_load(fs, existing, NODE_STAT);
    Node *replaced = &fs->nodes[existing];
    uint32_t e = 0;
    if (!node_directory(replaced))
      e = !directory ? ISDIR : fs_size(fs, existing) ? NOTEMPTY : 0;
    else if (directory)
      e = NOTDIR;
    if (e) {
      return e;
    }
    replaced->stat.nlink = 0;
    replaced->stat.ctim = time;
    if (fs->change_name)
      fs->change_name(fs, existing, NONE, NULL);
    remove_child(fs, new_parent, existing);
  }
  if (fs->change_name)
    fs->change_name(fs, node, new_parent, &name);
  remove_child(fs, old_parent, node);
  free(fs->nodes[node].name.data);
  fs->nodes[node].name = bytes_copy(name.data, name.len);
  fs->nodes[node].parent = new_parent;
  add_child_node(fs, new_parent, node);
  fs->nodes[node].stat.ctim = time;
  fs_changed(fs, node, NODE_NAME | NODE_STAT);
  node_modified(fs, old_parent, time);
  node_modified(fs, new_parent, time);
  return 0;
}
