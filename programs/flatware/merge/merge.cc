#include <map>
#include <unordered_set>

#include "programs/flatware/runtime.h"

namespace {

using namespace flatware;

bool Equal(const Value& left, const Value& right) {
  return left && right && fix_is_comparable(left.get()) &&
         fix_is_comparable(right.get()) && fix_equals(left.get(), right.get());
}

template <class Visit>
void VisitDirectory(const Value& directory, const std::string& path,
                    Visit visit) {
  auto contents = Object(directory);
  if (!contents || fix_get_data_type(contents.get()) != FIX_TREE ||
      fix_is_tag(contents.get()))
    Fail("expected directory contents at " + path);
  std::unordered_set<std::string> names;
  for (const auto& entry : Fields(contents)) {
    if (Fields(entry).size() != 3 || Fields(Get(entry, 1)).size() != 8)
      Fail("invalid directory entry at " + path);
    const auto name = String(Get(entry, 0));
    if (name.empty() || name == "." || name == ".." ||
        name.find('/') != std::string::npos ||
        name.find('\0') != std::string::npos)
      Fail("invalid directory entry name at " + path);
    if (!names.insert(name).second) Fail("duplicate entry at " + path + name);
    visit(name, entry);
  }
}

Value Merge(const Values& directories, const std::string& path) {
  std::map<std::string, Value> entries;
  for (const auto& directory : directories) {
    VisitDirectory(directory, path, [&](const auto& name, const auto& entry) {
      auto [position, inserted] = entries.try_emplace(name, entry);
      if (inserted) return;

      auto& previous = position->second;
      const auto child_path = path + name;
      if (Directory(previous) && Directory(entry)) {
        auto children =
            Merge({Get(previous, 2), Get(entry, 2)}, child_path + "/");
        auto stat = Fields(Get(previous, 1));
        stat[3] = U64(children.size());
        previous = Tree({Get(previous, 0), Tree(stat), std::move(children)});
      } else {
        if (!Equal(previous, entry) &&
            (!Equal(Object(Get(previous, 1)), Object(Get(entry, 1))) ||
             !Equal(Object(Get(previous, 2)), Object(Get(entry, 2)))))
          Fail("conflicting entries at " + child_path);
      }
    });
  }

  Values result;
  result.reserve(entries.size());
  for (auto& [_, entry] : entries) result.push_back(std::move(entry));
  return Tree(result);
}

Value Overlay(const Values& directories) {
  struct Entry {
    Value first;
    Values contents;
    bool opaque = false;
  };
  std::map<std::string, Entry> entries;
  for (const auto& directory : directories) {
    VisitDirectory(directory, "/", [&](const auto& name, const auto& layer) {
      auto& entry = entries[name];
      if (!entry.first) entry.first = layer;
      if (entry.opaque) return;
      if (Directory(layer))
        entry.contents.push_back(Get(layer, 2));
      else
        entry.opaque = true;
    });
  }

  Values result;
  result.reserve(entries.size());
  for (auto& [_, entry] : entries) {
    if (entry.contents.size() < 2) {
      result.push_back(std::move(entry.first));
      continue;
    }
    Values call{Get(invocation, 0), Get(invocation, 1), Get(invocation, 2)};
    for (auto& contents : entry.contents) call.push_back(std::move(contents));
    Value combination = Tree(call);
    Value thunk(fix_create_application_thunk(combination.get()));
    auto stat = Fields(Get(entry.first, 1));
    stat[3] = U64(0);
    result.push_back(Tree({Get(entry.first, 0), Tree(stat), std::move(thunk)}));
  }
  return Tree(result);
}

}  // namespace

extern "C" __attribute__((export_name("_fix_apply"))) fix_handle
Apply(fix_handle input) {
  Initialize(input);
  const auto mode = Get(invocation, 2);
  const bool overlay =
      mode && fix_is_blob_obj(mode.get()) && String(mode) == "overlay";
  Values arguments;
  for (size_t index = overlay ? 3 : 2; index < invocation.size(); ++index)
    arguments.push_back(Get(invocation, index));
  return (overlay ? Overlay(arguments) : Merge(arguments, "/")).release();
}
