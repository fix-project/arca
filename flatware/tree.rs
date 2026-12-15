//! Converts between host files and Flatware descriptor Trees in a Fix repository.

use fixhandle::{Blob, Handle, Ref, Tree};
use fixrepository::{Repository, RepositoryError};
use std::{
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
};

const DIRECTORY: u8 = 3;
const FILE: u8 = 4;
const SYMLINK: u8 = 7;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Repository(RepositoryError),
    Handle(fixhandle::Error),
    Unsupported(std::path::PathBuf),
    Malformed,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Repository(error) => write!(f, "repository error: {error:?}"),
            Self::Handle(error) => write!(f, "invalid handle: {error:?}"),
            Self::Unsupported(path) => write!(f, "unsupported file type: {}", path.display()),
            Self::Malformed => f.write_str("malformed Flatware descriptor"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<RepositoryError> for Error {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(error)
    }
}

impl From<fixhandle::Error> for Error {
    fn from(error: fixhandle::Error) -> Self {
        Self::Handle(error)
    }
}

fn stat(repository: &Repository, filetype: u8, size: usize, mode: u32) -> Result<Handle, Error> {
    let number = |value: u64| -> Result<Handle, Error> {
        Ok(repository.create_blob(&value.to_le_bytes())?.into())
    };
    let fields = [
        number(0)?,
        repository.create_blob(&[filetype])?.into(),
        number(1)?,
        number(size as u64)?,
        number(0)?,
        number(0)?,
        number(0)?,
        number(u64::from(mode))?,
    ];
    Ok(repository.create_tree(&fields)?.into())
}

fn descriptor(
    repository: &Repository,
    name: &[u8],
    filetype: u8,
    size: usize,
    mode: u32,
    contents: Handle,
) -> Result<Tree, Error> {
    let name = repository.create_blob(name)?.into();
    let stat = stat(repository, filetype, size, mode)?;
    Ok(repository.create_tree(&[name, stat, contents])?)
}

/// Creates an empty Flatware directory descriptor with mode 0755.
pub fn empty_directory(repository: &Repository, name: &[u8]) -> Result<Tree, Error> {
    descriptor(repository, name, DIRECTORY, 0, 0o755, Tree::empty().into())
}

/// How [`import`] treats host symlinks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Symlinks {
    /// Store each symlink's target.
    Preserve,
    /// Import what each symlink refers to, as `cpio --dereference` does.
    Follow,
}

/// Imports a Flatware descriptor. Directory entries are sorted and timestamps are normalized.
/// When a file mode is supplied, directories use 0755 and symlinks use 0777.
pub fn import(
    repository: &Repository,
    path: &Path,
    name: &[u8],
    symlinks: Symlinks,
    file_refs: bool,
    file_mode: Option<&dyn Fn(&Path) -> u32>,
) -> Result<Tree, Error> {
    let (filetype, size, mode, contents) =
        import_node(repository, path, symlinks, file_refs, file_mode)?;
    descriptor(repository, name, filetype, size, mode, contents)
}

/// Imports a file's bytes or a directory's child descriptors.
pub fn import_contents(
    repository: &Repository,
    path: &Path,
    symlinks: Symlinks,
) -> Result<Handle, Error> {
    Ok(import_node(repository, path, symlinks, false, None)?.3)
}

fn import_node(
    repository: &Repository,
    path: &Path,
    symlinks: Symlinks,
    file_refs: bool,
    file_mode: Option<&dyn Fn(&Path) -> u32>,
) -> Result<(u8, usize, u32, Handle), Error> {
    let metadata = match symlinks {
        Symlinks::Preserve => fs::symlink_metadata(path)?,
        Symlinks::Follow => fs::metadata(path)?,
    };
    let kind = metadata.file_type();
    let mode = match file_mode {
        None => metadata.permissions().mode() & 0o7777,
        Some(_) if kind.is_dir() => 0o755,
        Some(_) if kind.is_symlink() => 0o777,
        Some(mode) => mode(path),
    };
    if kind.is_symlink() {
        let target = fs::read_link(path)?.into_os_string().into_vec();
        let contents = repository.create_blob(&target)?;
        return Ok((SYMLINK, target.len(), mode, contents.into()));
    }
    if kind.is_file() {
        let bytes = fs::read(path)?;
        let contents = repository.create_blob(&bytes)?;
        let contents = if file_refs {
            contents.into_ref().into()
        } else {
            contents.into()
        };
        return Ok((FILE, bytes.len(), mode, contents));
    }
    if !kind.is_dir() {
        return Err(Error::Unsupported(path.into()));
    }
    let mut entries = fs::read_dir(path)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    entries.retain(|entry| entry.as_bytes() != b".fix");
    entries.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let children = entries
        .iter()
        .map(|entry| {
            Ok(import(
                repository,
                &path.join(entry),
                entry.as_bytes(),
                symlinks,
                file_refs,
                file_mode,
            )?
            .into())
        })
        .collect::<Result<Vec<Handle>, Error>>()?;
    let contents = repository.create_tree(&children)?;
    Ok((DIRECTORY, children.len(), mode, contents.into()))
}

/// Writes the Flatware descriptor `tree` to `path`, which must not exist.
pub fn export(repository: &Repository, tree: Tree, path: &Path) -> Result<(), Error> {
    let descriptor = repository.read_tree(tree)?;
    let [_, stat, contents] = descriptor[..] else {
        return Err(Error::Malformed);
    };
    let contents =
        Ref::try_from(contents).map_or(contents, |reference| reference.object_descriptor().into());
    let fields = repository.read_tree(Tree::try_from(stat)?)?;
    let [_, filetype, _, _, _, _, _, mode] = &fields[..] else {
        return Err(Error::Malformed);
    };
    let filetype = repository.read_blob(Blob::try_from(*filetype)?)?;
    let mode = repository.read_blob(Blob::try_from(*mode)?)?;
    let mode = u64::from_le_bytes(mode.as_ref().try_into().map_err(|_| Error::Malformed)?);
    if mode > 0o7777 {
        return Err(Error::Malformed);
    }
    let permissions = fs::Permissions::from_mode(mode as u32);
    match filetype.as_ref() {
        [DIRECTORY] => {
            fs::DirBuilder::new().mode(0o700).create(path)?;
            for child in repository.read_tree(Tree::try_from(contents)?)?.iter() {
                let child = Tree::try_from(*child)?;
                let name =
                    repository.read_blob(Blob::try_from(repository.read_tree(child)?[0])?)?;
                let name = std::ffi::OsStr::from_bytes(&name);
                if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/')
                {
                    return Err(Error::Malformed);
                }
                export(repository, child, &path.join(name))?;
            }
            fs::set_permissions(path, permissions)?;
        }
        [FILE] => {
            let bytes = repository.read_blob(Blob::try_from(contents)?)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .mode(mode as u32 & 0o600)
                .create_new(true)
                .open(path)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.set_permissions(permissions)?;
        }
        [SYMLINK] => {
            let target = repository.read_blob(Blob::try_from(contents)?)?;
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&target), path)?;
        }
        _ => return Err(Error::Malformed),
    }
    Ok(())
}
