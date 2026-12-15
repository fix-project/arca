#include <algorithm>
#include <iterator>

#include "programs/flatware/runtime.h"

namespace {

using namespace flatware;

bool IsError(const Value& value) {
  if (!value || !fix_is_object(value.get()) ||
      fix_get_data_type(value.get()) != FIX_TREE || value.size() != 2)
    return false;
  auto marker = Get(value, 0);
  auto detail = Get(value, 1);
  return marker && detail && fix_is_blob_obj(marker.get()) &&
         fix_is_blob_obj(detail.get());
}

Value Find(const Value& directory, std::string_view name) {
  for (auto& entry : Fields(directory))
    if (String(Get(entry, 0)) == name) return std::move(entry);
  return {};
}

Value Output(Value result) {
  if (IsError(result)) return result;
  const auto status = Get(result, 1);
  uint32_t code;
  if (!status || !fix_is_blob_obj(status.get()) ||
      fix_access_blob(status.get(), 0, &code, sizeof(code)) != sizeof(code) ||
      status.size() != sizeof(code))
    Fail("invalid Flatware exit status");
  auto descriptors = Get(result, 0);
  if (code)
    Fail("shell exited with status " + std::to_string(code) + "\n" +
         String(Get(Get(descriptors, 2), 2)));
  auto out = Find(descriptors, "/out");
  if (!out) Fail("shell result is missing /out");
  return Get(out, 2);
}

Value Extract(Value output, const std::string& path, bool directory,
              bool reference) {
  if (IsError(output)) return output;
  Value entry;
  size_t start = 0;
  while (true) {
    const auto end = path.find('/', start);
    entry = Find(output, std::string_view(path).substr(start, end - start));
    if (!entry) Fail("missing shell output: " + path);
    output = Get(entry, 2);
    if (end == std::string::npos) break;
    if (!Directory(entry))
      Fail("expected a directory in shell output: " + path);
    start = end + 1;
  }
  if (String(Get(Get(entry, 1), 1)) != (directory ? "\x03" : "\x04"))
    Fail("unexpected file type in shell output: " + path);
  if (reference && fix_is_object(output.get()))
    return Value(fix_create_ref(output.get()));
  if (!reference && fix_get_type(output.get()) == FIX_REF)
    return Strict(Value(fix_create_identification_thunk(output.get())));
  return output;
}

struct Entry {
  std::string name;
  std::vector<Entry> children;
  Value contents;
  uint64_t mode = 0755;
  bool directory = true;
};

Value FileStat(bool directory, size_t size, uint64_t mode) {
  return Tree({U64(0), Blob(directory ? "\x03" : "\x04"), U64(1), U64(size),
               U64(0), U64(0), U64(0), U64(mode)});
}

Value DirectoryEntries(std::vector<Entry> entries) {
  Values result;
  result.reserve(entries.size());
  for (auto& entry : entries) {
    const size_t size = entry.children.size();
    auto contents = entry.contents
                        ? std::move(entry.contents)
                        : DirectoryEntries(std::move(entry.children));
    result.push_back(
        Tree({Blob(entry.name), FileStat(entry.directory, size, entry.mode),
              std::move(contents)}));
  }
  return Tree(result);
}

Value Publish(const Value& build, const Value& outputs) {
  std::vector<Entry> root;
  for (const auto& declaration : Fields(outputs)) {
    const auto fields = Fields(declaration);
    if (fields.size() != 2 && fields.size() != 3)
      Fail("expected output path, storage, and optional permissions");
    auto path = String(fields[0]);
    const auto storage = String(fields[1]);
    if (storage != "object" && storage != "ref")
      Fail("invalid shell output storage at " + path);
    const bool directory = !path.empty() && path.back() == '/';
    if (directory) path.pop_back();
    uint64_t mode = directory ? 0755 : 0644;
    if (fields.size() == 3 && (!fix_is_blob_obj(fields[2].get()) ||
                               fields[2].size() != sizeof(mode) ||
                               fix_access_blob(fields[2].get(), 0, &mode,
                                               sizeof(mode)) != sizeof(mode) ||
                               mode > 07777))
      Fail("invalid shell output permissions at " + path);

    auto* entries = &root;
    size_t start = 0;
    while (true) {
      const auto end = path.find('/', start);
      const auto name = path.substr(start, end - start);
      if (name.empty() || name == "." || name == ".." ||
          name.find('\0') != std::string::npos)
        Fail("invalid shell output path: " + path);
      auto item =
          std::find_if(entries->begin(), entries->end(),
                       [&](const Entry& entry) { return entry.name == name; });
      if (item == entries->end()) {
        entries->push_back(Entry{name});
        item = std::prev(entries->end());
      }
      if (item->contents) Fail("overlapping shell output path: " + path);
      if (end == std::string::npos) {
        if (!item->children.empty())
          Fail("overlapping shell output path: " + path);
        const auto call =
            Tree({Get(invocation, 0), Get(invocation, 1), Blob("path"), build,
                  Blob(path), Blob(directory ? "/" : ""), fields[1]});
        item->contents = Value(fix_create_application_thunk(call.get()));
        item->directory = directory;
        item->mode = mode;
        break;
      }
      entries = &item->children;
      start = end + 1;
    }
  }
  return DirectoryEntries(std::move(root));
}

struct ReferenceRule {
  std::string path;
  bool directory;
};

Value ReferenceEntries(Value directory,
                       const std::vector<ReferenceRule>& rules) {
  auto entries = Fields(directory);
  for (auto& entry : entries) {
    const auto type = String(Get(Get(entry, 1), 1));
    const bool is_directory = type == "\x03";
    if (!is_directory && type != "\x04") continue;
    const auto name = String(Get(entry, 0));
    std::vector<ReferenceRule> descendants;
    bool reference = false;
    for (const auto& rule : rules) {
      if (rule.path == "**") {
        reference |= rule.directory == is_directory;
        if (is_directory) descendants.push_back(rule);
        continue;
      }
      const auto separator = rule.path.find('/');
      const auto component = std::string_view(rule.path).substr(0, separator);
      if (component != "*" && component != name) continue;
      if (separator == std::string::npos)
        reference |= rule.directory == is_directory;
      else if (is_directory)
        descendants.push_back(
            {rule.path.substr(separator + 1), rule.directory});
    }
    if (!reference && descendants.empty()) continue;
    auto fields = Fields(entry);
    if (!descendants.empty())
      fields[2] = ReferenceEntries(std::move(fields[2]), descendants);
    if (reference && fix_is_object(fields[2].get()))
      fields[2] = Value(fix_create_ref(fields[2].get()));
    entry = Tree(fields);
  }
  return Tree(entries);
}

Value StoreReferences(Value directory, const Value& declarations) {
  std::vector<ReferenceRule> rules;
  for (const auto& declaration : Fields(declarations)) {
    const auto fields = Fields(declaration);
    if (fields.size() != 2) Fail("expected a reference path and type");
    const auto type = String(fields[1]);
    if (type != "directory" && type != "file")
      Fail("invalid reference type: " + type);
    rules.push_back({String(fields[0]), type == "directory"});
  }
  return ReferenceEntries(std::move(directory), rules);
}

}  // namespace

extern "C" __attribute__((export_name("_fix_apply"))) fix_handle
Apply(fix_handle input) {
  Initialize(input);
  const auto mode = String(Get(invocation, 2));
  auto value = Get(invocation, 3);
  if (mode == "out") return Output(std::move(value)).release();
  if (mode == "publish") return Publish(value, Get(invocation, 4)).release();
  if (mode == "refs")
    return StoreReferences(std::move(value), Get(invocation, 4)).release();
  if (mode == "path") {
    const auto shared = Tree({Strict(value)});
    Advise(shared, "fix::canonicalize");
    return Extract(Get(Eval(shared), 0), String(Get(invocation, 4)),
                   String(Get(invocation, 5)) == "/",
                   String(Get(invocation, 6)) == "ref")
        .release();
  }
  Fail("invalid Flatware package operation");
}
