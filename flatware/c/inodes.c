#include "flatware.h"

enum { ASSIGN, REMOVE, MOVE };

static void close_if(fix_handle value) {
  if (value)
    fix_close(value);
}

static fix_handle clone_if(fix_handle value) {
  return value ? fix_clone(value) : 0;
}

static fix_handle owned_tree(fix_handle *fields, size_t count) {
  require(count <= UINT32_MAX);
  fix_handle result = fix_create_tree(fields, count);
  for (size_t i = 0; i < count; ++i)
    fix_close(fields[i]);
  return result;
}

static uint64_t number(fix_handle tree, uint32_t index, uint32_t size) {
  fix_handle value = fix_get_tree_element(tree, index);
  uint8_t bytes[8];
  require(fix_len(value) == size &&
          fix_access_blob(value, 0, bytes, size) == size);
  fix_close(value);
  return load_le(bytes, size);
}

static Bytes read_name(fix_handle value) {
  require(fix_len(value) <= SIZE_MAX);
  Bytes name = bytes_allocate(fix_len(value));
  require(fix_access_blob(value, 0, name.data, name.len) == name.len);
  fix_close(value);
  return name;
}

static bool name_equal(fix_handle value, const Bytes *name) {
  bool equal = fix_len(value) == name->len;
  for (size_t i = 0; equal && i < name->len;) {
    uint8_t bytes[64];
    size_t size = name->len - i;
    if (size > sizeof(bytes))
      size = sizeof(bytes);
    require(fix_access_blob(value, i, bytes, size) == size);
    for (size_t j = 0; j < size && equal; ++j)
      equal = bytes[j] == name->data[i + j];
    i += size;
  }
  fix_close(value);
  return equal;
}

// A name has a presence bit before each byte and terminates with a zero bit.
static uint32_t key_bit(const Bytes *key, uint32_t bit) {
  size_t byte = bit / 9;
  uint32_t offset = bit % 9;
  if (byte >= key->len)
    return 0;
  return offset ? (key->data[byte] >> (8 - offset)) & 1 : 1;
}

static uint32_t first_difference(const Bytes *left, const Bytes *right) {
  size_t i = 0;
  while (i < left->len && i < right->len && left->data[i] == right->data[i])
    ++i;
  require(i <= UINT32_MAX / 9 - 1);
  if (i == left->len || i == right->len)
    return i * 9;
  uint32_t differences = left->data[i] ^ right->data[i];
  return i * 9 + 1 + (__builtin_clz(differences) - 24);
}

static fix_handle index_leaf(fix_handle index, const Bytes *key) {
  if (!index || !fix_len(index))
    return 0;
  fix_handle leaf = fix_clone(index);
  while (fix_len(leaf) == 3) {
    uint32_t bit = number(leaf, 0, 4);
    fix_handle child = fix_get_tree_element(leaf, 1 + key_bit(key, bit));
    fix_close(leaf);
    leaf = child;
  }
  require(fix_len(leaf) == 2);
  return leaf;
}

static fix_handle index_find(fix_handle index, const Bytes *key) {
  fix_handle leaf = index_leaf(index, key);
  if (!leaf)
    return 0;
  fix_handle result = name_equal(fix_get_tree_element(leaf, 0), key)
                          ? fix_get_tree_element(leaf, 1)
                          : 0;
  fix_close(leaf);
  return result;
}

static fix_handle index_branch(uint32_t bit, fix_handle children[2]) {
  if (!children[0])
    return children[1];
  if (!children[1])
    return children[0];
  fix_handle fields[] = {fix_create_blob_i32(bit), children[0], children[1]};
  return owned_tree(fields, 3);
}

typedef struct {
  fix_handle branch;
  uint32_t bit, side;
} BranchStep;

typedef fix_handle (*IndexEdit)(fix_handle, const void *);

static fix_handle index_edit(fix_handle index, const Bytes *key,
                             IndexEdit edit, const void *context) {
  BranchStep inline_steps[16];
  BranchStep *steps = inline_steps;
  size_t count = 0, capacity = sizeof(inline_steps) / sizeof(inline_steps[0]);
  fix_handle leaf = index && fix_len(index) ? fix_clone(index) : 0;
  while (leaf && fix_len(leaf) == 3) {
    uint32_t bit = number(leaf, 0, 4), side = key_bit(key, bit);
    if (count == capacity) {
      if (steps == inline_steps) {
        capacity = 0;
        steps = reserve(NULL, &capacity, count + 1, sizeof(*steps));
        memcpy(steps, inline_steps, sizeof(inline_steps));
      } else {
        steps = reserve(steps, &capacity, count + 1, sizeof(*steps));
      }
    }
    steps[count++] = (BranchStep){leaf, bit, side};
    leaf = fix_get_tree_element(leaf, 1 + side);
  }
  require(!leaf || fix_len(leaf) == 2);
  fix_handle name = leaf ? fix_get_tree_element(leaf, 0) : 0;
  bool same = name && name_equal(fix_clone(name), key);
  fix_handle old = same ? fix_get_tree_element(leaf, 1) : 0;
  fix_handle value = edit(old, context);
  close_if(old);

  fix_handle updated;
  size_t rebuild = count;
  if (!value && !same) {
    updated = index && fix_len(index) ? fix_clone(index) : 0;
    rebuild = 0;
  } else {
    updated = 0;
    if (value) {
      fix_handle key_handle = same ? fix_clone(name)
                                   : fix_create_blob_from_range(0, key->data, key->len);
      fix_handle fields[] = {key_handle, value};
      updated = owned_tree(fields, 2);
    }
    if (!same && leaf) {
      Bytes prior = read_name(fix_clone(name));
      uint32_t split = first_difference(key, &prior);
      free(prior.data);
      while (rebuild && steps[rebuild - 1].bit > split)
        --rebuild;
      uint32_t side = key_bit(key, split);
      fix_handle children[2];
      children[side] = updated;
      children[1 - side] = fix_clone(rebuild == count ? leaf : steps[rebuild].branch);
      updated = index_branch(split, children);
    }
  }
  while (rebuild) {
    BranchStep step = steps[--rebuild];
    fix_handle children[2];
    children[step.side] = updated;
    children[1 - step.side] = fix_get_tree_element(step.branch, 2 - step.side);
    updated = index_branch(step.bit, children);
  }
  while (count)
    fix_close(steps[--count].branch);
  if (steps != inline_steps)
    free(steps);
  close_if(name);
  close_if(leaf);
  return updated;
}

static Bytes component(Bytes *path) {
  size_t length = 0;
  while (length < path->len && path->data[length] != '/')
    ++length;
  Bytes name = {.data = path->data, .len = length};
  size_t consumed = length + (length < path->len);
  path->data += consumed;
  path->len -= consumed;
  return name;
}

static fix_handle path_find(fix_handle snapshot, uint32_t root, Bytes path) {
  uint8_t id[4];
  put_le(id, root, sizeof(id));
  Bytes key = {.data = id, .len = sizeof(id)};
  fix_handle node = index_find(snapshot, &key);
  while (node && path.len) {
    key = component(&path);
    fix_handle index = fix_get_tree_element(node, 1);
    fix_close(node);
    node = index_find(index, &key);
    fix_close(index);
  }
  return node;
}

static fix_handle make_node(uint64_t ino, fix_handle index) {
  if (!ino && (!index || !fix_len(index))) {
    close_if(index);
    return 0;
  }
  fix_handle fields[] = {fix_create_blob_i64(ino),
                         index ? index : fix_create_tree(NULL, 0)};
  return owned_tree(fields, 2);
}

typedef struct {
  Bytes path;
  fix_handle replacement;
  uint64_t inode;
  bool assign;
} PathEdit;

static fix_handle edit_node(fix_handle node, const void *context) {
  PathEdit edit = *(const PathEdit *)context;
  if (!edit.path.len) {
    if (!edit.assign)
      return clone_if(edit.replacement);
    fix_handle children = node ? fix_get_tree_element(node, 1) : 0;
    return make_node(edit.inode, children);
  }
  if (!node && !edit.assign && !edit.replacement)
    return 0;
  Bytes key = component(&edit.path);
  fix_handle previous = node ? fix_get_tree_element(node, 1) : 0;
  fix_handle children = index_edit(previous, &key, edit_node, &edit);
  close_if(previous);
  return make_node(node ? number(node, 0, 8) : 0, children);
}

static fix_handle edit_path(fix_handle snapshot, uint32_t root, const PathEdit *edit) {
  uint8_t id[4];
  put_le(id, root, sizeof(id));
  Bytes key = {.data = id, .len = sizeof(id)};
  fix_handle updated = index_edit(snapshot, &key, edit_node, edit);
  return updated ? updated : fix_create_tree(NULL, 0);
}

static fix_handle path_set(fix_handle snapshot, uint32_t root,
                           const Bytes *path, fix_handle value) {
  return edit_path(snapshot, root, &(PathEdit){.path = *path, .replacement = value});
}

static uint64_t lookup(fix_handle snapshot, uint32_t root, const Bytes *path) {
  fix_handle node = path_find(snapshot, root, *path);
  uint64_t ino = node ? number(node, 0, 8) : 0;
  close_if(node);
  return ino;
}

static fix_handle observe(fix_handle snapshot, uint32_t root, const Bytes *path,
                          uint64_t ino) {
  return edit_path(snapshot, root,
                   &(PathEdit){.path = *path, .inode = ino, .assign = true});
}

static fix_handle move(fix_handle snapshot, uint32_t old_root,
                       const Bytes *old_path, uint32_t new_root,
                       const Bytes *new_path) {
  if (old_root == new_root &&
      bytes_equal(old_path, new_path->data, new_path->len))
    return clone_if(snapshot);
  fix_handle subtree = path_find(snapshot, old_root, *old_path);
  fix_handle removed = path_set(snapshot, old_root, old_path, 0);
  fix_handle updated = path_set(removed, new_root, new_path, subtree);
  fix_close(removed);
  close_if(subtree);
  return updated;
}

void inode_reset(InodeEdits *edits, fix_handle snapshot) {
  close_if(edits->snapshot);
  for (size_t i = 0; i < edits->count; ++i)
    fix_close(edits->changes[i]);
  edits->snapshot = snapshot;
  edits->count = 0;
}

void inode_destroy(InodeEdits *edits) {
  inode_reset(edits, 0);
  free(edits->changes);
  *edits = (InodeEdits){0};
}

uint64_t inode_resolve(const InodeEdits *edits, uint32_t root, Bytes path) {
  uint8_t id[4];
  put_le(id, root, sizeof(id));
  Bytes key = {.data = id, .len = sizeof(id)};
  fix_handle node = index_find(edits->snapshot, &key);
  uint64_t ino = LOWER_INODE | (UINT64_C(14695981039346656037) ^ root);
  Bytes suffix = path;
  while (node) {
    uint64_t assigned = number(node, 0, 8);
    if (assigned) {
      ino = assigned;
      suffix = path;
    }
    if (!path.len) {
      fix_close(node);
      break;
    }
    key = component(&path);
    fix_handle index = fix_get_tree_element(node, 1);
    fix_close(node);
    node = index_find(index, &key);
    fix_close(index);
  }
  if (!suffix.len)
    return ino;
  // Each child continues the hash of its parent, including after rename.
  const uint64_t prime = UINT64_C(1099511628211);
  ino = (ino ^ '/') * prime;
  for (size_t i = 0; i < suffix.len; ++i)
    ino = (ino ^ suffix.data[i]) * prime;
  return ino | LOWER_INODE;
}

static void stage(InodeEdits *edits, fix_handle snapshot, fix_handle change) {
  close_if(edits->snapshot);
  edits->snapshot = snapshot;
  edits->changes = reserve(edits->changes, &edits->capacity, edits->count + 1,
                           sizeof(fix_handle));
  edits->changes[edits->count++] = change;
}

void inode_assign(InodeEdits *edits, uint32_t root, const Bytes *path,
                  uint64_t ino) {
  require(ino);
  if (lookup(edits->snapshot, root, path) == ino)
    return;
  fix_handle fields[] = {fix_create_blob_i32(ASSIGN),
                         fix_create_blob_i32(root),
                         fix_create_blob_from_range(0, path->data, path->len),
                         fix_create_blob_i64(ino)};
  stage(edits, observe(edits->snapshot, root, path, ino), owned_tree(fields, 4));
}

void inode_remove(InodeEdits *edits, uint32_t root, const Bytes *path) {
  fix_handle fields[] = {fix_create_blob_i32(REMOVE), fix_create_blob_i32(root),
                         fix_create_blob_from_range(0, path->data, path->len)};
  stage(edits, path_set(edits->snapshot, root, path, 0), owned_tree(fields, 3));
}

void inode_move(InodeEdits *edits, uint32_t old_root, const Bytes *old_path,
                uint32_t new_root, const Bytes *new_path) {
  fix_handle fields[] = {
      fix_create_blob_i32(MOVE), fix_create_blob_i32(old_root),
      fix_create_blob_from_range(0, old_path->data, old_path->len),
      fix_create_blob_i32(new_root),
      fix_create_blob_from_range(0, new_path->data, new_path->len)};
  stage(edits, move(edits->snapshot, old_root, old_path, new_root, new_path),
        owned_tree(fields, 5));
}

fix_handle inode_log(const InodeEdits *edits) {
  require(edits->count <= UINT32_MAX);
  return fix_create_tree(edits->changes, edits->count);
}

fix_handle inode_apply(fix_handle snapshot, fix_handle log) {
  fix_handle next = fix_clone(snapshot);
  uint64_t count = fix_len(log);
  require(count <= UINT32_MAX);
  for (uint32_t i = 0; i < count; ++i) {
    fix_handle edit = fix_get_tree_element(log, i);
    uint32_t operation = number(edit, 0, 4);
    uint32_t root = number(edit, 1, 4);
    Bytes path = read_name(fix_get_tree_element(edit, 2));
    fix_handle updated = 0;
    switch (operation) {
    case ASSIGN: {
      uint64_t ino = number(edit, 3, 8);
      require(ino);
      updated = observe(next, root, &path, ino);
      break;
    }
    case REMOVE:
      updated = path_set(next, root, &path, 0);
      break;
    case MOVE: {
      uint32_t new_root = number(edit, 3, 4);
      Bytes new_path = read_name(fix_get_tree_element(edit, 4));
      updated = move(next, root, &path, new_root, &new_path);
      free(new_path.data);
      break;
    }
    default:
      require(false);
    }
    free(path.data);
    fix_close(edit);
    fix_close(next);
    next = updated;
  }
  return next;
}
