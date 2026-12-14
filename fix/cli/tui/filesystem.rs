use super::{blob_prefix, local_data, read_tree};
use crate::Result;
use fixhandle::{Blob, Handle, HandleView, Tree};
use fixrepository::Repository;
use std::{os::unix::ffi::OsStrExt, path::Path};

pub(super) struct Descriptor {
    pub name: Vec<u8>,
    file_type: u8,
    pub contents: Handle,
    stat: Box<[Handle]>,
    fields: Box<[Handle]>,
}

impl Descriptor {
    pub fn read(repository: &Repository, handle: Handle) -> Result<Self> {
        if !tree(handle).is_some_and(|tree| matches!(tree.entry_count(), 3 | 4)) {
            return Err("invalid Flatware descriptor".into());
        }
        let fields = read_tree(repository, handle)?;
        let [name, stat, contents, flag @ ..] = fields.as_ref() else {
            return Err("invalid Flatware descriptor".into());
        };
        let malformed = || "invalid Flatware descriptor";
        if !tree(*stat).is_some_and(|tree| tree.entry_count() == 8) {
            return Err(malformed().into());
        }
        let stat = read_tree(repository, *stat)?;
        let [_, kind, _, _, _, _, _, _] = stat.as_ref() else {
            return Err(malformed().into());
        };
        for (field, width) in stat.iter().zip([8, 1, 8, 8, 8, 8, 8, 8]) {
            if !local_data(*field)
                .ok()
                .and_then(|handle| Blob::try_from(handle).ok())
                .is_some_and(|blob| blob.byte_len() == width)
            {
                return Err(malformed().into());
            }
        }
        let kind_bytes = blob_prefix(repository, *kind, 1)?;
        let [file_type] = kind_bytes.as_slice() else {
            return Err(malformed().into());
        };
        let file_type = *file_type;
        let contents = *contents;
        let deferred = matches!(
            contents.view(),
            HandleView::Thunk(_) | HandleView::Encode(_)
        );
        if !matches!(file_type, 1..=7)
            || (!deferred
                && if file_type == 3 {
                    tree(contents).is_none()
                } else {
                    contents.is_tree_data()
                })
            || flag.len() > 1
            || flag.first().is_some_and(|flag| {
                file_type != 3
                    || Blob::try_from(*flag)
                        .ok()
                        .and_then(|blob| blob.literal_bytes().map(|bytes| bytes == [1]))
                        != Some(true)
            })
        {
            return Err(malformed().into());
        }
        let name = read_name(repository, *name)?;
        Ok(Self {
            name,
            file_type,
            contents,
            stat,
            fields,
        })
    }

    pub fn is_directory(&self) -> bool {
        self.file_type == 3
    }

    pub fn kind(&self) -> &'static str {
        match self.file_type {
            1 => "Flatware Block Device",
            2 => "Flatware Character Device",
            3 => "Flatware Directory",
            4 => "Flatware File",
            5 | 6 => "Flatware Socket",
            7 => "Flatware Symlink",
            _ => unreachable!(),
        }
    }

    pub fn read_only(&self) -> bool {
        self.fields.len() == 4
    }

    pub fn mode(&self) -> Option<u64> {
        let mode = Blob::try_from(self.stat[7]).ok()?;
        Some(u64::from_le_bytes(mode.literal_bytes()?.try_into().ok()?))
    }

    pub fn field_names(&self) -> &'static [&'static str] {
        &["Name", "Metadata", "Contents", "Read-only"][..self.fields.len()]
    }

    pub fn fields(&self) -> impl Iterator<Item = (&'static str, Handle)> {
        self.field_names()
            .iter()
            .copied()
            .zip(self.fields.iter().copied())
    }

    pub fn metadata(&self) -> impl Iterator<Item = (&'static str, Handle)> {
        [
            "Device",
            "File type",
            "Links",
            "Size",
            "Access time",
            "Modification time",
            "Change time",
            "Mode",
        ]
        .into_iter()
        .zip(self.stat.iter().copied())
    }

    pub fn name_handle(&self) -> Handle {
        self.fields[0]
    }

    pub fn file_type_handle(&self) -> Handle {
        self.stat[1]
    }

    fn entries(
        &self,
        repository: &Repository,
        resolved: &super::ResolvedContents,
    ) -> Result<Vec<Handle>> {
        if !self.is_directory() {
            return Err("select a Flatware directory".into());
        }
        if self.read_only() {
            return Err("the Flatware directory is read-only".into());
        }
        Ok(read_tree(
            repository,
            super::resolved_contents(resolved, self.contents),
        )?
        .into_vec())
    }

    fn with_entries(mut self, repository: &Repository, entries: &[Handle]) -> Result<Handle> {
        self.stat[3] = repository
            .create_blob(&(entries.len() as u64).to_le_bytes())?
            .into();
        self.fields[1] = repository.create_tree(&self.stat)?.into();
        self.fields[2] = repository.create_tree(entries)?.into();
        Ok(repository.create_tree(&self.fields)?.into())
    }
}

fn read_name(repository: &Repository, handle: Handle) -> Result<Vec<u8>> {
    const MAX_NAME: usize = 4096;
    if handle.byte_len() > MAX_NAME as u64 {
        return Err("Flatware name is too long".into());
    }
    blob_prefix(repository, handle, MAX_NAME)
}

pub(super) fn entry_name(repository: &Repository, handle: Handle) -> Result<(Handle, Vec<u8>)> {
    if !tree(handle).is_some_and(|tree| matches!(tree.entry_count(), 3 | 4)) {
        return Err("invalid Flatware descriptor".into());
    }
    let fields = read_tree(repository, handle)?;
    let name = *fields.first().ok_or("missing Flatware name")?;
    Ok((name, read_name(repository, name)?))
}

fn validate_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || matches!(name, b"." | b"..") || name.contains(&b'/') || name.contains(&0)
    {
        return Err("enter a single Flatware filename".into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Edit {
    Mkdir,
    Import,
    Rename,
    Remove,
}

pub(super) fn edit(
    repository: &Repository,
    resolved: &super::ResolvedContents,
    directories: &[Handle],
    indices: &[usize],
    selected: usize,
    edit: Edit,
    input: &str,
) -> Result<Handle> {
    let mut parents = directories
        .iter()
        .map(|&directory| {
            let descriptor = Descriptor::read(repository, directory)?;
            let entries = descriptor.entries(repository, resolved)?;
            Ok((descriptor, entries))
        })
        .collect::<Result<Vec<_>>>()?;
    let (directory, mut entries) = parents.pop().ok_or("select a Flatware directory")?;

    match edit {
        Edit::Remove => {
            if selected >= entries.len() {
                return Err("select a Flatware entry".into());
            }
            entries.remove(selected);
        }
        _ => {
            let path = Path::new(input);
            let name = if matches!(edit, Edit::Import) {
                path.file_name()
                    .ok_or("enter a host path with a filename")?
                    .as_bytes()
            } else {
                input.as_bytes()
            };
            validate_name(name)?;
            let mut position = entries.len();
            for (index, &entry) in entries.iter().enumerate() {
                let (_, candidate) = entry_name(repository, entry)?;
                if candidate == name && !(matches!(edit, Edit::Rename) && index == selected) {
                    return Err("a Flatware entry already has that name".into());
                }
                if position == entries.len() && candidate.as_slice() > name {
                    position = index;
                }
            }
            let entry = match edit {
                Edit::Mkdir => flatware_tree::empty_directory(repository, name)?.into(),
                Edit::Import => flatware_tree::import(
                    repository,
                    path,
                    name,
                    flatware_tree::Symlinks::Preserve,
                    false,
                    None,
                )?
                .into(),
                Edit::Rename => {
                    let handle = entries.get(selected).ok_or("select a Flatware entry")?;
                    let mut descriptor = Descriptor::read(repository, *handle)?;
                    descriptor.fields[0] = repository.create_blob(name)?.into();
                    entries.remove(selected);
                    position -= usize::from(selected < position);
                    repository.create_tree(&descriptor.fields)?.into()
                }
                Edit::Remove => unreachable!(),
            };
            entries.insert(position, entry);
        }
    }

    let mut updated = directory.with_entries(repository, &entries)?;
    for ((parent, mut entries), &index) in parents.into_iter().zip(indices).rev() {
        entries[index] = updated;
        updated = parent.with_entries(repository, &entries)?;
    }
    Ok(updated)
}

fn tree(handle: Handle) -> Option<Tree> {
    Tree::try_from(local_data(handle).ok()?)
        .ok()
        .filter(|tree| !tree.is_tag())
}
