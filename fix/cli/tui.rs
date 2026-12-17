mod filesystem;

use crate::{Client, Global, Options, Result, flatware};
use crossterm::{
    ExecutableCommand,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
use filesystem::{Descriptor, Edit};
use fixhandle::{
    Blob, EncodeView, Handle, HandleView, ObjectView, Thunk, ThunkView, Tree, TreeRef,
};
use fixrepository::{Repository, RepositoryError};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal},
    thread::{self, JoinHandle},
    time::Duration,
};

const PREVIEW_BYTES: usize = 256;
type ResolvedContents = BTreeMap<[u8; 32], Handle>;

fn resolved_contents(resolved: &ResolvedContents, contents: Handle) -> Handle {
    resolved
        .get(contents.as_bytes())
        .copied()
        .unwrap_or(contents)
}

fn stored_handle(bytes: &[u8; 32]) -> Result<Handle> {
    let view = Handle::parse_ref(bytes).map_err(RepositoryError::from)?;
    if !view.is_canonical() {
        return Err(RepositoryError::NonCanonical.into());
    }
    Ok(unsafe { view.to_owned() })
}

fn save_handle(client: &mut Client, value: &crate::Value) -> Result<Handle> {
    let name = client.save(value)?;
    let mut bytes = [0; 32];
    hex::decode_to_slice(name, &mut bytes).map_err(|error| error.to_string())?;
    stored_handle(&bytes)
}

fn local_data(handle: Handle) -> Result<Handle> {
    match handle.view() {
        HandleView::Object(_) | HandleView::Ref(_) => Ok(handle.object_descriptor().into()),
        _ => Err("the selected value is deferred".into()),
    }
}

fn coupon_preview(repository: &Repository, input: Handle) -> Option<Handle> {
    coupon_result(repository, input, |object| {
        repository.has_backing(object.object_descriptor()).ok() == Some(true)
    })
}

fn coupon_result(
    repository: &Repository,
    input: Handle,
    mut available: impl FnMut(Handle) -> bool,
) -> Option<Handle> {
    let mut current = input;
    let mut seen = Vec::new();
    for _ in 0..16 {
        seen.push(current);
        let requests = match current.view() {
            HandleView::Thunk(thunk) => [
                Some((1, thunk.shallow().into())),
                Some((3, current)),
                Some((4, current)),
            ],
            HandleView::Encode(_) => [Some((1, current)), None, None],
            _ => return None,
        };
        let mut next = None;
        for (code, subject) in requests.into_iter().flatten() {
            for result in
                fixcli::kernel_coupon_results(repository, code, subject).unwrap_or_default()
            {
                if local_data(result).is_ok() {
                    if available(result) {
                        return Some(result);
                    }
                } else if !seen.iter().any(|value| result.same_encoding(value)) {
                    next.get_or_insert(result);
                }
            }
        }
        current = next?;
    }
    None
}

fn read_tree(repository: &Repository, handle: Handle) -> Result<Box<[Handle]>> {
    let tree = Tree::try_from(local_data(handle)?).map_err(RepositoryError::from)?;
    Ok(repository.read_tree(tree)?)
}

fn blob_prefix(repository: &Repository, handle: Handle, limit: usize) -> Result<Vec<u8>> {
    let blob = Blob::try_from(local_data(handle)?).map_err(RepositoryError::from)?;
    let count = blob.byte_len().min(limit as u64) as usize;
    if let Some(bytes) = blob.literal_bytes() {
        Ok(bytes[..count].to_vec())
    } else if blob.byte_len() <= limit as u64 {
        Ok(repository.read_blob(blob)?.into_vec())
    } else {
        Ok(repository.read_backing_range(blob.into(), 0, count)?)
    }
}

fn display_text(text: &str) -> String {
    let mut display = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            display.extend(ch.escape_default());
        } else {
            display.push(ch);
        }
    }
    display
}

fn datum(handle: Handle) -> &'static str {
    match handle.object_descriptor().view() {
        ObjectView::Blob(_) => "Blob",
        ObjectView::Tree(tree) if tree.is_tag() => "Tag",
        ObjectView::Tree(_) => "Tree",
    }
}

fn representation(handle: Handle) -> &'static str {
    match handle.view() {
        HandleView::Object(_) => datum(handle),
        HandleView::Ref(_) if handle.is_tree_data() => "Tree Ref",
        HandleView::Ref(_) => "Blob Ref",
        HandleView::Thunk(thunk) => match thunk.view() {
            ThunkView::Application(_) => "Application Thunk",
            ThunkView::Identification(_) => "Identification Thunk",
            ThunkView::Selection(_) => "Selection Thunk",
        },
        HandleView::Encode(encode) => match encode.view() {
            EncodeView::Strict(_) => "Strict Encode",
            EncodeView::Shallow(_) => "Shallow Encode",
        },
    }
}

fn underlying_thunk(handle: Handle) -> Option<Thunk> {
    match handle.view() {
        HandleView::Thunk(thunk) => Some(*thunk),
        HandleView::Encode(encode) => Some(match encode.view() {
            EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
        }),
        _ => None,
    }
}

fn definition(handle: Handle) -> Option<Handle> {
    Some(match underlying_thunk(handle)?.view() {
        ThunkView::Application(reference) | ThunkView::Selection(reference) => reference.into(),
        ThunkView::Identification(reference) => reference.into(),
    })
}

fn label(value: impl Into<String>) -> Span<'static> {
    Span::styled(
        value.into(),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
}

enum InspectorLine {
    Text(Line<'static>),
    Field {
        name: Span<'static>,
        value: Span<'static>,
    },
}

impl From<Line<'static>> for InspectorLine {
    fn from(line: Line<'static>) -> Self {
        Self::Text(line)
    }
}

impl From<Span<'static>> for InspectorLine {
    fn from(span: Span<'static>) -> Self {
        Self::Text(span.into())
    }
}

fn detail(name: &str, value: impl Into<String>) -> InspectorLine {
    InspectorLine::Field {
        name: label(name),
        value: Span::raw(value.into()),
    }
}

fn inspector_lines(lines: &[InspectorLine], width: u16) -> Vec<Line<'static>> {
    lines
        .chunk_by(|left, right| {
            matches!(left, InspectorLine::Field { .. })
                && matches!(right, InspectorLine::Field { .. })
        })
        .flat_map(|group| {
            let label_width = group
                .iter()
                .filter_map(|line| match line {
                    InspectorLine::Field { name, .. } => Some(name.width()),
                    InspectorLine::Text(_) => None,
                })
                .max()
                .unwrap_or(0)
                .min(usize::from(width).saturating_sub(12));
            group.iter().map(move |line| match line {
                InspectorLine::Text(line) => line.clone(),
                InspectorLine::Field { name, value } => Line::from(vec![
                    name.clone(),
                    Span::raw(" ".repeat(2 + label_width.saturating_sub(name.width()))),
                    value.clone(),
                ]),
            })
        })
        .collect()
}

fn preview_blob(repository: &Repository, handle: Handle) -> Vec<InspectorLine> {
    let bytes = match blob_prefix(repository, handle, PREVIEW_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            return vec![
                label("Blob preview unavailable").into(),
                Line::raw(error.to_string()).into(),
            ];
        }
    };
    let mut lines = Vec::new();
    let complete = bytes.len() as u64 == handle.byte_len();
    if complete
        && let Ok(text) = std::str::from_utf8(&bytes)
        && !text.is_empty()
    {
        lines.push(label("UTF-8").into());
        lines.extend(
            text.split('\n')
                .map(|line| Line::raw(display_text(line)).into()),
        );
        lines.push(Line::default().into());
    }
    if complete && matches!(bytes.len(), 1 | 2 | 4 | 8) {
        let mut buffer = [0; 8];
        buffer[..bytes.len()].copy_from_slice(&bytes);
        let number = u64::from_le_bytes(buffer);
        let bits = bytes.len() * 8;
        let signed = ((number << (64 - bits)) as i64) >> (64 - bits);
        lines.push(label("Little-endian").into());
        lines.push(detail(&format!("u{bits}"), number.to_string()));
        lines.push(detail(&format!("i{bits}"), signed.to_string()));
        lines.push(Line::default().into());
    }
    if bytes.is_empty() {
        lines.push(label("Empty Blob").into());
    } else {
        let caption = if complete {
            "Hex".to_owned()
        } else {
            format!("Hex · first {} bytes", bytes.len())
        };
        lines.push(label(caption).into());
        lines.extend(bytes.chunks(16).map(|line| {
            Line::raw(
                line.iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
            .into()
        }));
    }
    lines
}

#[derive(Clone)]
struct Row {
    name: String,
    value: std::result::Result<Handle, String>,
    dim: bool,
    contents: Option<Handle>,
    description: Option<&'static str>,
}

impl Row {
    fn new(name: impl Into<String>, handle: Handle) -> Self {
        Self {
            name: name.into(),
            value: Ok(handle),
            dim: false,
            contents: None,
            description: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColumnKind {
    Labels,
    Variables,
    Fields,
    Directory,
    Dirents,
    Inspector,
    Why,
}

struct Column {
    kind: ColumnKind,
    rows: Vec<Row>,
    selected: usize,
    dim_preview: bool,
}

impl Column {
    fn new(kind: ColumnKind, rows: Vec<Row>) -> Self {
        Self {
            kind,
            rows,
            selected: 0,
            dim_preview: false,
        }
    }

    fn row(&self) -> Option<&Row> {
        self.rows.get(self.selected)
    }

    fn title(&self) -> &'static str {
        match self.kind {
            ColumnKind::Labels => "Labels",
            ColumnKind::Variables => "Variables",
            ColumnKind::Fields => "Fields",
            ColumnKind::Directory => "Directory",
            ColumnKind::Dirents => "Dirents",
            ColumnKind::Inspector => "Inspector link",
            ColumnKind::Why => "Why?",
        }
    }
}

#[derive(Default)]
struct Inspection {
    lines: Vec<InspectorLine>,
    links: Vec<(usize, Handle)>,
    parts: Vec<Handle>,
    child: Option<Column>,
    format: Option<&'static str>,
    next_format: Option<FormatMode>,
    is_directory: bool,
    contents: Option<Handle>,
    contents_pending: bool,
}

#[derive(Clone, Copy, Default)]
enum FormatMode {
    #[default]
    Preferred,
    Callable,
    Descriptor,
    RawDirectory,
    Raw,
}

struct CallableTag {
    name: &'static str,
    payload_name: &'static str,
    fields: [Handle; 3],
}

enum TreeFormat {
    Flatware(Descriptor),
    FlatwareDescriptor(Descriptor),
    FlatwareOutput {
        descriptors: Handle,
        status: u32,
        rows: Vec<Row>,
    },
    Combination {
        fields: Box<[Handle]>,
        bound: usize,
    },
    CallableTree {
        fields: Box<[Handle]>,
        bound: usize,
    },
    Runnable(CallableTag),
    CallableTag(CallableTag),
    Claim(fixcli::ClaimFormat),
    Coupon {
        author: Handle,
        claim: Handle,
        assertion: fixcli::ClaimFormat,
    },
}

impl TreeFormat {
    fn read(repository: &Repository, handle: Handle, mode: FormatMode) -> Option<Self> {
        if matches!(mode, FormatMode::Descriptor) {
            return Descriptor::read(repository, handle)
                .ok()
                .map(Self::FlatwareDescriptor);
        }
        if matches!(mode, FormatMode::Raw) {
            return None;
        }
        let tree = Tree::try_from(local_data(handle).ok()?).ok()?;
        if tree.entry_count() < 2 {
            return None;
        }
        if tree.is_tag() {
            let fields = repository.read_tree(tree).ok()?;
            if let Some(tag) = callable_tag(repository, &fields) {
                return if tag.name == "Runnable" && matches!(mode, FormatMode::Preferred) {
                    Some(Self::Runnable(tag))
                } else {
                    Some(Self::CallableTag(tag))
                };
            }
            return Some(Self::Coupon {
                author: fields[0],
                claim: fields[1],
                assertion: fixcli::coupon_claim_format(repository, &fields)?,
            });
        }
        if let Ok(descriptor) = Descriptor::read(repository, handle) {
            return Some(Self::Flatware(descriptor));
        }
        let fields = repository.read_tree(tree).ok()?;
        if let Some(claim) = fixcli::recorded_claim_format(repository, handle, &fields) {
            return Some(Self::Claim(claim));
        }
        if let Some(output) = flatware_output(repository, &fields) {
            return Some(output);
        }
        let bound = bound_arguments(repository, fields[1])?;
        if matches!(mode, FormatMode::Preferred) && is_memory_limit(fields[0]) {
            Some(Self::Combination { fields, bound })
        } else {
            Some(Self::CallableTree { fields, bound })
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Flatware(descriptor) => descriptor.kind(),
            Self::FlatwareDescriptor(_) => "Dirent",
            Self::FlatwareOutput { .. } => "Flatware Output",
            Self::Combination { .. } => "Combination",
            Self::Runnable(_) => "Runnable",
            Self::CallableTree { .. } | Self::CallableTag(_) => "Callable",
            Self::Claim(_) => "Claim",
            Self::Coupon { .. } => "Coupon",
        }
    }

    fn next_mode(&self) -> FormatMode {
        match self {
            Self::Combination { .. } | Self::Runnable(_) => FormatMode::Callable,
            _ => FormatMode::Raw,
        }
    }

    fn field_name(&self, index: usize) -> Option<String> {
        match self {
            Self::Flatware(descriptor) | Self::FlatwareDescriptor(descriptor) => descriptor
                .field_names()
                .get(index)
                .map(|name| (*name).into()),
            Self::Combination { fields, bound } | Self::CallableTree { fields, bound } => {
                Some(match index {
                    0 if is_memory_limit(fields[0]) => "limit".into(),
                    0 => return None,
                    1 => "callable".into(),
                    _ => format!("argv[{}]", bound + (index - 2)),
                })
            }
            Self::Runnable(tag) | Self::CallableTag(tag) => ["Author", tag.payload_name, "Kind"]
                .get(index)
                .map(|name| match *name {
                    "Executable" => "exec".into(),
                    name => name.to_ascii_lowercase(),
                }),
            Self::Coupon { .. } => ["author", "claim"].get(index).map(|name| (*name).into()),
            Self::Claim(_) | Self::FlatwareOutput { .. } => None,
        }
    }
}

fn flatware_output(repository: &Repository, fields: &[Handle]) -> Option<TreeFormat> {
    let [descriptors, status] = *fields else {
        return None;
    };
    if Blob::try_from(status).ok()?.byte_len() != 4 {
        return None;
    }
    let entries = read_tree(repository, descriptors).ok()?;
    let [stdin, stdout, stderr, mounts @ ..] = entries.as_ref() else {
        return None;
    };
    let mut rows = vec![Row::new("status", status)];
    for (stream, &entry) in [("stdin", stdin), ("stdout", stdout), ("stderr", stderr)] {
        let fields = read_tree(repository, entry).ok()?;
        let [name, _, contents] = fields.as_ref() else {
            return None;
        };
        if name.byte_len() != stream.len() as u64
            || blob_prefix(repository, *name, stream.len()).ok()? != stream.as_bytes()
            || contents.is_tree_data()
        {
            return None;
        }
        rows.push(Row::new(stream, *contents));
    }
    for &mount in mounts {
        let mut row = Row::new(display_handle(mount), mount);
        if let Ok(descriptor) = Descriptor::read(repository, mount) {
            row.name = String::from_utf8_lossy(&descriptor.name).into_owned();
            row.contents = Some(descriptor.contents);
        } else if let Ok((_, name)) = filesystem::entry_name(repository, mount) {
            row.name = String::from_utf8_lossy(&name).into_owned();
        }
        rows.push(row);
    }
    let status = u32::from_le_bytes(blob_prefix(repository, status, 4).ok()?.try_into().ok()?);
    Some(TreeFormat::FlatwareOutput {
        descriptors,
        status,
        rows,
    })
}

fn is_memory_limit(handle: Handle) -> bool {
    local_data(handle)
        .ok()
        .and_then(|value| Blob::try_from(value).ok())
        .is_some_and(|blob| blob.byte_len() == 8)
}

fn callable_tag(repository: &Repository, fields: &[Handle]) -> Option<CallableTag> {
    let [author, payload, marker] = fields.try_into().ok()?;
    let kind = Blob::try_from(marker).ok()?;
    if kind.byte_len() > 12 {
        return None;
    }
    let (name, payload_name) = match blob_prefix(repository, marker, 12).ok()?.as_slice() {
        b"Runnable" if Blob::try_from(payload).is_ok() => ("Runnable", "Executable"),
        b"Continuation"
            if author.same_encoding(Tree::empty().as_handle())
                && TreeRef::try_from(payload).is_ok() =>
        {
            ("Continuation", "State")
        }
        b"Error" => ("Error", "Error"),
        _ => return None,
    };
    Some(CallableTag {
        name,
        payload_name,
        fields: [author, payload, marker],
    })
}

fn bound_arguments(repository: &Repository, mut handle: Handle) -> Option<usize> {
    let mut seen = BTreeSet::new();
    let mut count = 0usize;
    loop {
        handle = coupon_preview(repository, handle).unwrap_or(handle);
        if !seen.insert(*handle.as_bytes()) {
            return None;
        }
        let tree = Tree::try_from(local_data(handle).ok()?).ok()?;
        let fields = repository.read_tree(tree).ok()?;
        if tree.is_tag() {
            return callable_tag(repository, &fields).map(|_| count);
        }
        handle = *fields.get(1)?;
        count = count.checked_add(fields.len() - 2)?;
    }
}

fn raw_format(tree: Tree) -> &'static str {
    if tree.is_tag() { "Raw Tag" } else { "Raw Tree" }
}

fn fields(repository: &Repository, handle: Handle, format: Option<&TreeFormat>) -> Result<Column> {
    if let Some(TreeFormat::FlatwareOutput { rows, .. }) = format {
        return Ok(Column::new(ColumnKind::Fields, rows.clone()));
    }
    let backing;
    let fields = if let Some(
        TreeFormat::Combination { fields, .. } | TreeFormat::CallableTree { fields, .. },
    ) = format
    {
        fields
    } else {
        backing = read_tree(repository, handle)?;
        &backing
    };
    let rows = fields
        .iter()
        .enumerate()
        .map(|(index, &handle)| {
            let name = format.and_then(|format| format.field_name(index));
            Row::new(name.unwrap_or_else(|| format!("[{index}]")), handle)
        })
        .collect();
    Ok(Column::new(ColumnKind::Fields, rows))
}

fn display_handle(handle: Handle) -> String {
    let full = handle.to_string();
    if common::progress::abbreviating() {
        abbreviated_name(&full)
    } else {
        full
    }
}

fn abbreviated_name(full: &str) -> String {
    format!("{}.{}", &full[..8], &full[62..])
}

fn display_index(repository: &Repository, handle: Handle) -> String {
    if handle.byte_len() == 8
        && let Ok(bytes) = blob_prefix(repository, handle, 8)
        && let Ok(bytes) = <[u8; 8]>::try_from(bytes)
    {
        return u64::from_le_bytes(bytes).to_string();
    }
    display_handle(handle)
}

fn link(
    lines: &mut Vec<InspectorLine>,
    links: &mut Vec<(usize, Handle)>,
    name: &str,
    value: Handle,
) {
    links.push((lines.len(), value));
    lines.push(detail(name, display_handle(value)));
}

fn named_handle(handle: Handle, labels: &[Row]) -> String {
    let key = fixcli::tag_subject(handle);
    labels
        .iter()
        .find(|row| {
            row.value
                .as_ref()
                .is_ok_and(|&value| fixcli::tag_subject(value) == key)
        })
        .map_or_else(|| display_handle(handle), |row| display_text(&row.name))
}

fn coupon_notation(operation: &str, result: Handle, labels: &[Row]) -> String {
    let result = named_handle(result, labels);
    if operation == "Eq" {
        format!("≡ {result}")
    } else {
        format!("{operation} ⇒ {result}")
    }
}

fn tag_summary(
    repository: &Repository,
    tag: Tree,
    subject: Handle,
    labels: &[Row],
) -> Option<Line<'static>> {
    let fields = repository.read_tree(tag).ok()?;
    let (&author, arguments) = fields.split_first()?;
    let author = if author.same_encoding(Tree::empty().as_handle()) {
        "kernel".into()
    } else {
        named_handle(author, labels)
    };
    let display_field = |field: Handle| {
        if !field.is_tree_data()
            && field.byte_len() <= 64
            && let Ok(bytes) = blob_prefix(repository, field, 64)
            && let Ok(text) = std::str::from_utf8(&bytes)
            && !text.chars().any(char::is_control)
        {
            return format!("{text:?}");
        }
        named_handle(field, labels)
    };
    let value = if let Some((operation, input, result)) = fixcli::coupon_format(repository, &fields)
    {
        let other =
            if operation == "Eq" && fixcli::tag_subject(result) == fixcli::tag_subject(subject) {
                input
            } else {
                result
            };
        coupon_notation(operation, other, labels)
    } else {
        let subject = fixcli::tag_subject(subject);
        let subject_index = arguments
            .iter()
            .position(|&field| fixcli::tag_subject(field) == subject);
        let payload = arguments
            .iter()
            .enumerate()
            .filter(|&(index, _)| Some(index) != subject_index)
            .map(|(_, &field)| display_field(field))
            .collect::<Vec<_>>();
        match payload.as_slice() {
            [field] => field.clone(),
            fields => format!("({})", fields.join(", ")),
        }
    };
    Some(Line::from(vec![
        Span::raw("  "),
        label(author),
        Span::raw(" → "),
        Span::raw(value),
    ]))
}

fn directory(
    repository: &Repository,
    contents: Handle,
    parts: &mut Vec<Handle>,
    raw: bool,
) -> Result<Column> {
    let rows = read_tree(repository, contents)?
        .iter()
        .enumerate()
        .map(|(index, &handle)| {
            let peek = coupon_preview(repository, handle);
            let entry = peek.unwrap_or(handle);
            let (name, name_handle, type_handle, contents) =
                match Descriptor::read(repository, entry) {
                    Ok(descriptor) => {
                        let mut name = String::from_utf8_lossy(&descriptor.name).into_owned();
                        if descriptor.is_directory() {
                            name.push('/');
                        }
                        (
                            Some(name),
                            Some(descriptor.name_handle()),
                            Some(descriptor.file_type_handle()),
                            Some(descriptor.contents),
                        )
                    }
                    Err(_) => match filesystem::entry_name(repository, entry) {
                        Ok((field, bytes)) => (
                            Some(String::from_utf8_lossy(&bytes).into_owned()),
                            Some(field),
                            None,
                            None,
                        ),
                        Err(_) => (None, None, None, None),
                    },
                };
            let dim = peek.is_some() || name.is_none();
            let name = name.unwrap_or_else(|| format!("<{}>", display_handle(handle)));
            parts.push(handle);
            parts.extend(peek);
            parts.extend(name_handle);
            parts.extend(type_handle);
            if raw {
                return Row::new(format!("[{index}]"), handle);
            }
            Row {
                dim,
                contents,
                ..Row::new(name, if type_handle.is_some() { entry } else { handle })
            }
        })
        .collect();
    let kind = if raw {
        ColumnKind::Dirents
    } else {
        ColumnKind::Directory
    };
    Ok(Column::new(kind, rows))
}

fn show_todo(
    repository: &Repository,
    handle: Handle,
    lines: &mut Vec<InspectorLine>,
    links: &mut Vec<(usize, Handle)>,
) {
    match repository.get_todo(handle.object_descriptor().into_ref()) {
        Ok(Some(metadata)) => {
            link(lines, links, "TODO", metadata);
            if let Ok(sources) = read_tree(repository, metadata) {
                for &source in sources.iter() {
                    let text = blob_prefix(repository, source, PREVIEW_BYTES)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .map_or_else(
                            || display_handle(source),
                            |text| {
                                let suffix = if source.byte_len() > PREVIEW_BYTES as u64 {
                                    "…"
                                } else {
                                    ""
                                };
                                format!("{}{suffix}", display_text(&text))
                            },
                        );
                    links.push((lines.len(), source));
                    lines.push(Line::raw(format!("  {text}")).into());
                }
            }
        }
        Ok(None) => (),
        Err(error) if matches!(handle.view(), HandleView::Ref(_)) => {
            lines.push(detail("TODO", error.to_string()));
        }
        Err(_) => (),
    }
}

fn inspect(
    repository: &Repository,
    handle: Handle,
    resolved: &ResolvedContents,
    tags: Option<&std::result::Result<fixcli::TagIndex, RepositoryError>>,
    labels: &[Row],
    mode: FormatMode,
) -> Inspection {
    let object = handle.object_descriptor();
    let format = TreeFormat::read(repository, handle, mode);
    let mut view = Inspection {
        format: format.as_ref().map(TreeFormat::name),
        next_format: match mode {
            FormatMode::Preferred => format.as_ref().map(TreeFormat::next_mode),
            FormatMode::Callable | FormatMode::Descriptor => Some(FormatMode::Raw),
            FormatMode::Raw | FormatMode::RawDirectory => Some(FormatMode::Preferred),
        },
        ..Inspection::default()
    };
    if let Some(TreeFormat::Flatware(descriptor)) = &format {
        let raw = matches!(mode, FormatMode::RawDirectory);
        view.next_format = descriptor.is_directory().then_some(if raw {
            FormatMode::Preferred
        } else {
            FormatMode::RawDirectory
        });
        inspect_flatware(repository, descriptor, resolved, raw, &mut view);
        return view;
    }
    let lines = &mut view.lines;
    let links = &mut view.links;
    let parts = &mut view.parts;
    lines.push(detail("Type", representation(handle)));
    let name = handle.to_string();
    let short = abbreviated_name(&name);
    lines.push(detail("Name", name));
    lines.push(detail("Short", short));
    match object.view() {
        ObjectView::Tree(tree) => {
            lines.push(detail("Fields", tree.entry_count().to_string()));
            if definition(handle).is_none() {
                lines.push(detail(
                    "Format",
                    view.format.unwrap_or_else(|| raw_format(*tree)),
                ));
            }
        }
        ObjectView::Blob(blob) => lines.push(detail("Bytes", blob.byte_len().to_string())),
    }
    if let Some(TreeFormat::Combination { fields, .. } | TreeFormat::CallableTree { fields, .. }) =
        &format
    {
        parts.extend(fields.iter().copied());
        if is_memory_limit(fields[0]) {
            if let Ok(bytes) = blob_prefix(repository, fields[0], 8)
                && let Ok(bytes) = <[u8; 8]>::try_from(bytes.as_slice())
            {
                links.push((lines.len(), fields[0]));
                lines.push(detail(
                    "Memory limit",
                    format!("{} B", u64::from_le_bytes(bytes)),
                ));
            } else {
                link(lines, links, "Memory limit", fields[0]);
            }
        }
        links.push((lines.len(), fields[1]));
        lines.push(detail("Callable", named_handle(fields[1], labels)));
    }
    lines.push(detail("Cmp", handle.is_comparable().to_string()));
    lines.push(detail("Value", handle.is_value().to_string()));
    let backing_status = match repository.has_backing(object) {
        Ok(true) => "available locally".into(),
        Ok(false) => "missing locally · L to load".into(),
        Err(error) => error.to_string(),
    };
    lines.push(detail("Backing", backing_status));
    show_todo(repository, handle, lines, links);
    if let Some(TreeFormat::FlatwareOutput {
        descriptors,
        status,
        rows,
    }) = &format
    {
        lines.push(detail("Status", status.to_string()));
        parts.push(*descriptors);
        parts.extend(
            rows.iter()
                .filter_map(|row| row.value.as_ref().ok().copied()),
        );
    }
    let assertion = match &format {
        Some(TreeFormat::Claim(assertion)) => Some((assertion, None)),
        Some(TreeFormat::Coupon {
            author,
            claim,
            assertion,
        }) => Some((assertion, Some((*author, *claim)))),
        _ => None,
    };
    if let Some((assertion, coupon)) = assertion {
        let [input, result] = assertion.operands;
        let mut fields = Vec::new();
        if coupon.is_none() {
            fields.push(("Operation", assertion.opcode));
            links.push((lines.len(), assertion.opcode));
        }
        lines.push(detail("Operation", assertion.operation));
        if let Some((author, _)) = coupon {
            let role = if fixcli::coupon_theory(author).is_some() {
                "Theory"
            } else {
                "Author"
            };
            fields.push((role, author));
            links.push((lines.len(), author));
            lines.push(detail(role, named_handle(author, labels)));
        }
        parts.push(input.1);
        if assertion.operation == "Select"
            && let Ok(request) = read_tree(repository, input.1)
            && let [target, bounds @ ..] = request.as_ref()
            && matches!(bounds.len(), 1 | 2)
        {
            fields.push(("Target", *target));
            link(lines, links, "Target", *target);
            match bounds {
                [index] => {
                    fields.push(("Index", *index));
                    links.push((lines.len(), *index));
                    lines.push(detail("Index", display_index(repository, *index)));
                }
                [start, end] => {
                    fields.extend([("Start", *start), ("End", *end)]);
                    lines.push(detail(
                        "Range",
                        format!(
                            "[{}, {})",
                            display_index(repository, *start),
                            display_index(repository, *end)
                        ),
                    ));
                }
                _ => unreachable!(),
            }
        } else {
            fields.push(input);
            link(lines, links, input.0, input.1);
        }
        fields.push(result);
        link(lines, links, result.0, result.1);
        if let Some((_, claim)) = coupon {
            fields.push(("Claim", claim));
            link(lines, links, "Claim", claim);
        }
        parts.extend(fields.iter().map(|(_, value)| *value));
        view.child = Some(Column::new(
            ColumnKind::Fields,
            fields
                .into_iter()
                .map(|(name, value)| Row::new(name.to_ascii_lowercase(), value))
                .collect(),
        ));
    } else if let Some(TreeFormat::Runnable(tag) | TreeFormat::CallableTag(tag)) = &format {
        let [author, payload, marker] = tag.fields;
        for (name, value) in [
            ("Author", author),
            (tag.payload_name, payload),
            ("Kind", marker),
        ] {
            parts.push(value);
            links.push((lines.len(), value));
            lines.push(detail(
                name,
                if name == "Kind" {
                    tag.name.into()
                } else {
                    named_handle(value, labels)
                },
            ));
        }
    } else if let ObjectView::Tree(tree) = object.view()
        && tree.is_tag()
        && let Ok(fields) = read_tree(repository, handle)
        && let Some((author, arguments)) = fields.split_first()
    {
        link(lines, links, "Author", *author);
        for (index, &field) in arguments.iter().enumerate() {
            link(lines, links, &format!("Field {}", index + 1), field);
        }
    }
    let coupons = fixcli::coupons_for_input(repository, handle);
    lines.push(Line::default().into());
    match &coupons {
        Ok(coupons) => {
            lines.push(detail("Coupons", coupons.len().to_string()));
            for coupon in coupons {
                links.push((lines.len(), coupon.tag.into()));
                let notation = coupon_notation(coupon.operation, coupon.result, labels);
                let scope = fixcli::coupon_theory(coupon.author)
                    .map_or_else(String::new, |theory| {
                        format!(" · modulo {}", named_handle(theory, labels))
                    });
                lines.push(Line::raw(format!("  {notation}{scope}")).into());
            }
        }
        Err(error) => lines.push(detail("Coupons", error.to_string())),
    }

    let shown_coupons = coupons.as_deref().unwrap_or_default();
    let tags_heading = if shown_coupons.is_empty() {
        "Tags"
    } else {
        "Other tags"
    };
    lines.push(Line::default().into());
    match tags {
        Some(Ok(index)) => {
            let related = index
                .get(&fixcli::tag_subject(handle))
                .map_or(&[][..], Vec::as_slice);
            let remaining = related.iter().copied().filter(|tag| {
                shown_coupons
                    .binary_search_by_key(tag.as_handle().as_bytes(), |coupon| {
                        *coupon.tag.as_handle().as_bytes()
                    })
                    .is_err()
            });
            lines.push(detail(tags_heading, remaining.clone().count().to_string()));
            for tag in remaining {
                links.push((lines.len(), tag.into()));
                lines.push(
                    tag_summary(repository, tag, handle, labels)
                        .unwrap_or_else(|| Line::raw(format!("  {}", display_handle(tag.into()))))
                        .into(),
                );
            }
        }
        Some(Err(error)) => lines.push(detail(tags_heading, error.to_string())),
        None => lines.push(detail(tags_heading, "…")),
    }

    if let Some(target) = definition(handle) {
        if matches!(handle.view(), HandleView::Encode(_))
            && let Some(thunk) = underlying_thunk(handle)
        {
            parts.push(thunk.into());
            link(lines, links, "Thunk", thunk.into());
        }
        parts.push(target);
        link(lines, links, "Definition", target);
        let cached = coupon_preview(repository, handle);
        if let Some(result) = cached {
            parts.push(result);
            links.push((lines.len(), result));
            lines.push(detail(
                "Result",
                format!("{} · coupon", display_handle(result)),
            ));
        }
        let identifies_target = matches!(
            handle.view(),
            HandleView::Thunk(thunk) if matches!(thunk.view(), ThunkView::Identification(_))
        );
        if let Some(tree) = cached.or(identifies_target.then_some(target))
            && tree.is_tree_data()
        {
            let format = TreeFormat::read(repository, tree, FormatMode::Preferred);
            if let Ok(mut column) = fields(repository, tree, format.as_ref()) {
                column.dim_preview = cached.is_some();
                view.child = Some(column);
            }
        }
        lines.push(Line::default().into());
        lines.push(
            Line::raw(if matches!(handle.view(), HandleView::Thunk(_)) {
                "d Definition · : Expression · f Force"
            } else {
                "d Definition · e Evaluate"
            })
            .into(),
        );
        return view;
    }
    match object.view() {
        ObjectView::Tree(_) if view.child.is_none() => {
            match fields(repository, handle, format.as_ref()) {
                Ok(column) => view.child = Some(column),
                Err(error) => lines.push(detail("Fields unavailable", error.to_string())),
            }
        }
        ObjectView::Tree(_) => (),
        ObjectView::Blob(_) => {
            lines.push(Line::default().into());
            lines.extend(preview_blob(repository, handle));
        }
    }
    view
}

fn inspect_flatware(
    repository: &Repository,
    descriptor: &Descriptor,
    resolved: &ResolvedContents,
    raw: bool,
    view: &mut Inspection,
) {
    let lines = &mut view.lines;
    let links = &mut view.links;
    let parts = &mut view.parts;
    parts.extend(
        descriptor
            .fields()
            .chain(descriptor.metadata())
            .map(|(_, value)| value),
    );
    view.contents = Some(descriptor.contents);
    view.is_directory = descriptor.is_directory();
    lines.push(detail(
        "Name",
        display_text(&String::from_utf8_lossy(&descriptor.name)),
    ));
    let kind = descriptor.kind().trim_start_matches("Flatware ");
    if !matches!(kind, "File" | "Directory") {
        lines.push(detail("Type", kind));
    }
    if let Some(mode) = descriptor.mode() {
        lines.push(detail("Mode", format!("{mode:04o}")));
    }
    if descriptor.read_only() {
        lines.push(detail("Mount", "Read-only"));
    }
    if raw {
        lines.push(detail("Format", "Raw Tree"));
    }
    let original = resolved_contents(resolved, descriptor.contents);
    let mut recorded = None;
    let peek = coupon_result(repository, original, |result| {
        if result.is_tree_data() != view.is_directory {
            return false;
        }
        recorded.get_or_insert(result);
        repository.has_backing(result.object_descriptor()).ok() == Some(true)
    });
    let via_coupon = recorded.is_some();
    let recorded = peek.or(recorded).unwrap_or(original);
    let action = if definition(original).is_some() {
        "Resolve"
    } else {
        "Load"
    };
    if !recorded.same_encoding(&descriptor.contents) {
        parts.push(recorded);
    }
    lines.push(Line::default().into());
    if view.is_directory {
        if definition(recorded).is_some() {
            view.contents_pending = true;
            lines.push(detail("Entries", "Deferred · o Resolve"));
        } else {
            match directory(repository, recorded, parts, raw) {
                Ok(mut column) => {
                    lines.push(detail("Entries", column.rows.len().to_string()));
                    column.dim_preview |= peek.is_some();
                    view.child = Some(column);
                }
                Err(_) => {
                    view.contents_pending = true;
                    lines.push(detail("Entries", format!("Missing · o {action}")));
                }
            }
        }
        if matches!(recorded.view(), HandleView::Ref(_)) {
            show_todo(repository, recorded, lines, links);
        }
        return;
    }
    if definition(recorded).is_some() {
        view.contents_pending = true;
        lines.push(detail("Contents", "Deferred · o Resolve"));
        link(lines, links, "Expression", descriptor.contents);
        return;
    }
    links.push((lines.len(), recorded));
    let name = display_handle(recorded);
    lines.push(detail(
        "Contents",
        if via_coupon {
            format!("{name} · coupon")
        } else {
            name
        },
    ));
    if matches!(recorded.view(), HandleView::Ref(_)) {
        show_todo(repository, recorded, lines, links);
    }
    match repository.has_backing(recorded.object_descriptor()) {
        Ok(true) => {
            lines.push(Line::default().into());
            lines.extend(preview_blob(repository, recorded));
        }
        Ok(false) => {
            view.contents_pending = true;
            lines.push(detail("Backing", format!("Missing · o {action}")));
        }
        Err(error) => lines.push(detail("Backing", error.to_string())),
    }
}

fn labels(repository: &Repository) -> Result<Vec<Row>> {
    Ok(repository
        .labels()?
        .into_iter()
        .map(|name| {
            let value = repository
                .label_name(&name)
                .map_err(Into::into)
                .and_then(|bytes| stored_handle(&bytes))
                .map_err(|error| error.to_string());
            Row {
                name,
                value,
                dim: false,
                contents: None,
                description: None,
            }
        })
        .collect())
}

struct Filesystem {
    directories: Vec<Handle>,
    indices: Vec<usize>,
    selected: usize,
}

enum Work {
    Expression,
    Eval,
    Apply,
    Load,
    Force,
    Contents,
    Run(Vec<String>),
}

#[derive(Clone, Copy)]
enum Prompt {
    Expression,
    Save,
    Run,
    Edit(Edit),
}

impl Prompt {
    fn title(self) -> &'static str {
        match self {
            Self::Expression => "Fix expression ($it = selection)",
            Self::Save => "New label",
            Self::Run => "Program and arguments",
            Self::Edit(Edit::Mkdir) => "Directory name",
            Self::Edit(Edit::Import) => "Host path",
            Self::Edit(Edit::Rename) => "New filename",
            Self::Edit(Edit::Remove) => "Remove entry? Type y to confirm",
        }
    }
}

fn program_args(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut arg = None;
    let mut quote = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                arg.get_or_insert_with(String::new);
            }
            ch if quote == Some(ch) => quote = None,
            '\\' if quote.is_none()
                || (quote == Some('"') && matches!(chars.peek(), Some('"' | '\\' | '$' | '`'))) =>
            {
                let next = chars.next().ok_or("Incomplete escape")?;
                arg.get_or_insert_with(String::new).push(next);
            }
            ch if quote.is_none() && ch.is_whitespace() => args.extend(arg.take()),
            _ => arg.get_or_insert_with(String::new).push(ch),
        }
    }
    if quote.is_some() {
        return Err("Unclosed quote".into());
    }
    args.extend(arg);
    if args.first().is_none_or(String::is_empty) {
        return Err("Enter a program name".into());
    }
    Ok(args)
}

struct Browser {
    repository: Repository,
    columns: Vec<Column>,
    other_root: Column,
    next_variable: usize,
    resolved: ResolvedContents,
    formats: BTreeMap<([u8; 32], bool), FormatMode>,
    row_styles: BTreeMap<[u8; 32], Style>,
    inspection: Inspection,
    inspector_link: Option<usize>,
    tags: Option<std::result::Result<fixcli::TagIndex, RepositoryError>>,
    tag_scan: Option<JoinHandle<std::result::Result<fixcli::TagIndex, RepositoryError>>>,
    scroll: u16,
    status: String,
    help: bool,
    prompt: Option<(Prompt, String)>,
}

impl Browser {
    fn open(repository: Repository) -> Result<Self> {
        let rows = labels(&repository)?;
        let mut browser = Self {
            repository,
            columns: vec![Column::new(ColumnKind::Labels, rows)],
            other_root: Column::new(ColumnKind::Variables, Vec::new()),
            next_variable: 1,
            resolved: BTreeMap::new(),
            formats: BTreeMap::new(),
            row_styles: BTreeMap::new(),
            inspection: Inspection::default(),
            inspector_link: None,
            tags: None,
            tag_scan: None,
            scroll: 0,
            status: String::new(),
            help: false,
            prompt: None,
        };
        browser.scan_tags();
        browser.inspect();
        Ok(browser)
    }

    fn current(&self) -> &Column {
        self.columns.last().unwrap()
    }

    fn root(&self, kind: ColumnKind) -> &Column {
        if self.columns[0].kind == kind {
            &self.columns[0]
        } else {
            &self.other_root
        }
    }

    fn select_root(&mut self, kind: ColumnKind) {
        self.columns.truncate(1);
        if self.columns[0].kind != kind {
            std::mem::swap(&mut self.columns[0], &mut self.other_root);
        }
    }

    fn selected(&self) -> Result<Handle> {
        self.current()
            .row()
            .ok_or("select a value")?
            .value
            .as_ref()
            .copied()
            .map_err(|error| error.clone().into())
    }

    fn format_mode(&self, value: Handle, column: ColumnKind) -> FormatMode {
        self.formats
            .get(&(fixcli::tag_subject(value), column == ColumnKind::Dirents))
            .copied()
            .unwrap_or(if column == ColumnKind::Dirents {
                FormatMode::Descriptor
            } else {
                FormatMode::Preferred
            })
    }

    fn inspect_value(&self, value: Handle, column: ColumnKind) -> Inspection {
        inspect(
            &self.repository,
            value,
            &self.resolved,
            self.tags.as_ref(),
            &self.root(ColumnKind::Labels).rows,
            self.format_mode(value, column),
        )
    }

    fn inspect(&mut self) {
        self.scroll = 0;
        self.inspection = match self.selected() {
            Ok(value) => self.inspect_value(value, self.current().kind),
            Err(error) => Inspection {
                lines: vec![Line::raw(error.to_string()).into()],
                ..Inspection::default()
            },
        };
    }

    fn scan_tags(&mut self) {
        if self.tag_scan.is_none() {
            let repository = self.repository.policy().and_then(|policy| {
                Ok(Repository::open(self.repository.path())?.with_policy(policy))
            });
            self.tag_scan = Some(thread::spawn(move || fixcli::related_tags(&repository?)));
        }
    }

    fn update_tags(&mut self) {
        if self.tag_scan.as_ref().is_some_and(JoinHandle::is_finished) {
            self.row_styles.clear();
            let selected_link = self
                .inspector_link
                .and_then(|index| self.inspection.links.get(index).map(|&(_, value)| value));
            self.tags = Some(
                self.tag_scan
                    .take()
                    .unwrap()
                    .join()
                    .unwrap_or(Err(RepositoryError::InvalidRepository)),
            );
            if self.current().kind == ColumnKind::Why
                && let Some(subject) = self.columns[self.columns.len() - 2]
                    .row()
                    .and_then(|row| row.value.as_ref().ok())
                    .copied()
            {
                let source = &self.columns[self.columns.len() - 2];
                let parts = self.inspect_value(subject, source.kind).parts;
                let (mut column, status) = self.producers(subject, &parts);
                column.selected = self
                    .current()
                    .selected
                    .min(column.rows.len().saturating_sub(1));
                *self.columns.last_mut().unwrap() = column;
                self.status = status;
            }
            let scroll = self.scroll;
            self.inspect();
            self.scroll = scroll;
            if let Some(value) = selected_link {
                self.inspector_link = Some(
                    self.inspection
                        .links
                        .iter()
                        .position(|&(_, candidate)| candidate.same_encoding(&value))
                        .unwrap_or(0),
                );
            }
        }
    }

    fn producers(&self, value: Handle, parts: &[Handle]) -> (Column, String) {
        let subject = fixcli::tag_subject(value);
        let labels = &self.root(ColumnKind::Labels).rows;
        let (rows, status) = match &self.tags {
            Some(Ok(index)) => {
                let mut seen = BTreeSet::new();
                let mut rows = Vec::new();
                for handle in std::iter::once(value).chain(parts.iter().copied()) {
                    let key = fixcli::tag_subject(handle);
                    if !seen.insert(key) {
                        continue;
                    }
                    for &tag in index.get(&key).into_iter().flatten() {
                        if fixcli::tag_subject(tag.into()) == subject {
                            continue;
                        }
                        let Ok(fields) = self.repository.read_tree(tag) else {
                            continue;
                        };
                        let Some((operation, input, output)) =
                            fixcli::kernel_coupon_claim(&self.repository, &fields)
                        else {
                            continue;
                        };
                        if operation != "Eq"
                            && fixcli::tag_subject(output) == key
                            && fixcli::tag_subject(input) != key
                        {
                            rows.push(Row::new(
                                format!("{operation} {}", named_handle(input, labels)),
                                tag.into(),
                            ));
                        }
                    }
                    if definition(handle).is_none()
                        && let Ok(Some(todo)) = self
                            .repository
                            .get_todo(handle.object_descriptor().into_ref())
                    {
                        rows.push(Row::new(
                            format!("Load {}", named_handle(todo, labels)),
                            todo,
                        ));
                    }
                }
                let status = if rows.is_empty() {
                    if self.tag_scan.is_some() {
                        "Listing local tags…".into()
                    } else {
                        "No recorded producers".into()
                    }
                } else {
                    String::new()
                };
                (rows, status)
            }
            Some(Err(error)) => (Vec::new(), error.to_string()),
            None => (Vec::new(), "Listing local tags…".into()),
        };
        (Column::new(ColumnKind::Why, rows), status)
    }

    fn move_selection(&mut self, offset: isize) {
        let column = self.columns.last_mut().unwrap();
        let index = column
            .selected
            .saturating_add_signed(offset)
            .min(column.rows.len().saturating_sub(1));
        if index != column.selected {
            column.selected = index;
            self.inspect();
        }
    }

    fn enter(&mut self, column: Column) {
        self.columns.push(column);
        self.inspect();
    }

    fn refresh(&mut self) -> Result<()> {
        self.row_styles.clear();
        self.scan_tags();
        let name = self
            .root(ColumnKind::Labels)
            .row()
            .map(|row| row.name.clone());
        let rows = labels(&self.repository)?;
        let mut column = Column::new(ColumnKind::Labels, rows);
        if let Some(name) = name {
            column.selected = column
                .rows
                .iter()
                .position(|row| row.name == name)
                .unwrap_or(0);
        }
        self.select_root(ColumnKind::Labels);
        self.columns[0] = column;
        self.inspect();
        Ok(())
    }

    fn add_results(&mut self, results: &[(&'static str, Handle)]) {
        self.row_styles.clear();
        self.select_root(ColumnKind::Variables);
        let column = &mut self.columns[0];
        column.selected = column.rows.len();
        for &(description, handle) in results {
            column.rows.push(Row {
                description: Some(description),
                ..Row::new(format!("v{}", self.next_variable), handle)
            });
            self.next_variable += 1;
        }
        self.inspect();
    }

    fn filesystem(&self, entry: bool) -> Result<Filesystem> {
        let mut end = self.columns.len() - 1;
        let selected = self.current().selected;
        if entry || !self.inspection.is_directory {
            if self.current().kind != ColumnKind::Directory {
                return Err("select a Flatware directory or one of its entries".into());
            }
            end -= 1;
        }
        let mut start = end;
        while self.columns[start].kind == ColumnKind::Directory {
            start -= 1;
        }
        let path = &self.columns[start..=end];
        let directories = path
            .iter()
            .map(|column| {
                column
                    .row()
                    .and_then(|row| row.value.as_ref().ok())
                    .copied()
                    .ok_or("selected directory is missing")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let indices = path[1..].iter().map(|column| column.selected).collect();
        Ok(Filesystem {
            directories,
            indices,
            selected,
        })
    }

    fn finish_prompt(&mut self, prompt: Prompt, input: &str) -> Result<()> {
        match prompt {
            Prompt::Save => {
                let value = self.selected()?;
                self.repository
                    .compare_and_write_label(input, None, value)?;
                self.refresh()?;
                self.columns[0].selected = self.columns[0]
                    .rows
                    .iter()
                    .position(|row| row.name == input)
                    .unwrap_or(0);
                self.inspect();
                self.status = format!("Saved {input}");
            }
            Prompt::Edit(edit) => {
                let entry = matches!(edit, Edit::Remove | Edit::Rename);
                if matches!(edit, Edit::Remove) && input != "y" {
                    return Err("removal canceled".into());
                }
                let fs = self.filesystem(entry)?;
                let result = filesystem::edit(
                    &self.repository,
                    &self.resolved,
                    &fs.directories,
                    &fs.indices,
                    fs.selected,
                    edit,
                    input,
                )?;
                self.add_results(&[("Edited filesystem", result)]);
                for index in fs.indices {
                    let Some(mut column) = self.inspection.child.take() else {
                        break;
                    };
                    column.selected = index;
                    self.enter(column);
                }
                self.status = "New filesystem snapshot · s to label the root".into();
            }
            Prompt::Expression | Prompt::Run => unreachable!(),
        }
        Ok(())
    }

    fn work(
        &mut self,
        work: Work,
        input: &str,
        client: &mut Client,
        bindings: &[(String, String)],
    ) -> Result<()> {
        if let Work::Expression = work {
            let mut bindings: BTreeMap<_, _> = bindings.iter().cloned().collect();
            for row in &self.root(ColumnKind::Variables).rows {
                if let Ok(value) = row.value {
                    bindings.insert(row.name.clone(), format!("@handle(\"{value}\")"));
                }
            }
            if let Ok(value) = self.selected() {
                bindings.insert("it".into(), format!("@handle(\"{value}\")"));
            }
            let value =
                fixcli::expressions::Expressions::new(client, bindings.into_iter().collect())
                    .parse(input, &std::env::current_dir()?)?;
            self.add_results(&[("Expression", save_handle(client, &value)?)]);
            self.status = "Expression saved to a variable · s to label".into();
            return Ok(());
        }
        if let Work::Contents = work {
            let contents = self.inspection.contents.ok_or("select a Flatware entry")?;
            let value = client.lookup(&contents.to_string())?;
            let resolved = match contents.view() {
                HandleView::Thunk(_) => {
                    let thunk =
                        fixcli::shell::Thunk::try_from(value).map_err(fixcli::Error::from)?;
                    thunk.shallow().eval()?
                }
                HandleView::Encode(_) => value.eval()?,
                HandleView::Object(_) | HandleView::Ref(_) => value,
            };
            let backing = save_handle(client, &resolved)?;
            let object = local_data(backing)?;
            if !self.repository.has_backing(object.object_descriptor())? {
                let reference = Handle::from(object.object_descriptor().into_ref());
                let reference = client.lookup(&reference.to_string())?;
                client.load(&reference)?;
            }
            if self.inspection.is_directory != object.is_tree_data() {
                return Err("resolved contents have the wrong type for this Flatware entry".into());
            }
            self.resolved.insert(*contents.as_bytes(), object);
            self.inspect();
            if self.inspection.contents_pending {
                return Err("resolved contents are unavailable locally".into());
            }
            self.open_preview();
            self.status = "Contents resolved".into();
            return Ok(());
        }
        if let Work::Run(args) = work {
            let fs = self.filesystem(false)?;
            let mut pwd = vec![b'/'];
            for &dir in &fs.directories[1..] {
                if pwd.len() > 1 {
                    pwd.push(b'/');
                }
                pwd.extend(Descriptor::read(&self.repository, dir)?.name);
            }
            let root = client.lookup(&fs.directories[0].to_string())?;
            let args = args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>();
            let (status, filesystem, result) =
                flatware::run_in_filesystem(client, root, &pwd, &args)?;
            let result = save_handle(client, &result)?;
            let filesystem = save_handle(client, &filesystem)?;
            self.add_results(&[("WALI filesystem", filesystem), ("WALI output", result)]);
            self.status = format!("Guest exited {status} · WALI output contains stdout and stderr");
            return Ok(());
        }

        let handle = self.selected()?;
        let value = match work {
            Work::Load => Handle::from(handle.object_descriptor().into_ref()),
            Work::Apply => match handle.view() {
                HandleView::Object(_) | HandleView::Ref(_) if handle.is_tree_data() => {
                    handle.object_descriptor().into()
                }
                HandleView::Thunk(thunk) => match thunk.view() {
                    ThunkView::Application(reference) => reference.object_descriptor().into(),
                    _ => return Err("apply requires a combination Tree".into()),
                },
                _ => return Err("apply requires a combination Tree".into()),
            },
            _ => handle,
        };
        let value = client.lookup(&value.to_string())?;
        let (name, result) = match work {
            Work::Load => {
                client.load(&value)?;
                self.inspect();
                self.status = "Load complete".into();
                return Ok(());
            }
            Work::Eval => ("Eval result", value.eval()?),
            Work::Apply => ("Apply result", client.call(&value)?),
            Work::Force => (
                "Force result",
                fixcli::shell::Thunk::try_from(value)
                    .map_err(fixcli::Error::from)?
                    .strict()
                    .eval()?,
            ),
            Work::Expression | Work::Contents | Work::Run(_) => unreachable!(),
        };
        self.add_results(&[(name, save_handle(client, &result)?)]);
        self.status = format!("{name} · s to label");
        Ok(())
    }

    /// Open an available preview without starting a runtime.
    fn open_preview(&mut self) -> bool {
        if let Some(column) = self.inspection.child.take() {
            let current = self.columns.last_mut().unwrap();
            if let Some(row) = current.rows.get_mut(current.selected) {
                row.dim = false;
            }
            self.enter(column);
            true
        } else {
            false
        }
    }

    fn open_definition(&mut self, target: Handle) {
        let child = self.inspect_value(target, ColumnKind::Fields).child;
        let column = match child {
            Some(column) if column.kind == ColumnKind::Directory => {
                fields(&self.repository, target, None).ok()
            }
            child => child,
        };
        self.enter(column.unwrap_or_else(|| {
            Column::new(
                ColumnKind::Inspector,
                vec![Row::new(display_handle(target), target)],
            )
        }));
    }

    fn browse_inspector(&mut self, code: KeyCode) {
        let current = self.inspector_link.unwrap_or(0);
        let last = self.inspection.links.len().saturating_sub(1);
        self.inspector_link = match code {
            KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Esc
            | KeyCode::Left
            | KeyCode::Char('h' | 'q') => None,
            KeyCode::Up | KeyCode::Char('k') => Some(current.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Some(current.saturating_add(1).min(last)),
            KeyCode::PageUp => Some(current.saturating_sub(10)),
            KeyCode::PageDown => Some(current.saturating_add(10).min(last)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            KeyCode::End | KeyCode::Char('G') => Some(last),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(&(_, value)) = self.inspection.links.get(current) {
                    if self
                        .selected()
                        .ok()
                        .and_then(definition)
                        .is_some_and(|target| target.same_encoding(&value))
                    {
                        self.open_definition(value);
                    } else {
                        self.enter(Column::new(
                            ColumnKind::Inspector,
                            vec![Row::new(display_handle(value), value)],
                        ));
                    }
                    None
                } else {
                    Some(current)
                }
            }
            KeyCode::Char('?') => {
                self.help = true;
                Some(current)
            }
            _ => Some(current),
        };
    }

    fn browse(&mut self, code: KeyCode, kind: KeyEventKind) -> Result<()> {
        match code {
            KeyCode::Tab | KeyCode::BackTab => self.inspector_link = Some(0),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(isize::MAX),
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => {
                if self.columns.len() > 1 {
                    self.columns.pop();
                    self.inspect();
                }
            }
            KeyCode::Right | KeyCode::Enter | KeyCode::Char('l') => {
                if !self.open_preview() && self.inspection.contents_pending {
                    self.status = "o to resolve contents".into();
                }
            }
            KeyCode::Char('d') => {
                let target = definition(self.selected()?)
                    .or_else(|| self.inspection.contents.and_then(definition))
                    .ok_or("select a thunk, encode, or entry with deferred contents")?;
                self.open_definition(target);
            }
            KeyCode::Char('v') => {
                let value = self.selected()?;
                let key = (
                    fixcli::tag_subject(value),
                    self.current().kind == ColumnKind::Dirents,
                );
                let mode = self
                    .inspection
                    .next_format
                    .ok_or("No alternate format for this value")?;
                if matches!(mode, FormatMode::Preferred) {
                    self.formats.remove(&key);
                } else {
                    self.formats.insert(key, mode);
                }
                self.inspect();
                self.status.clear();
            }
            KeyCode::Char('J') => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Char('K') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char('R') => self.refresh()?,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char(':') => {
                self.prompt = Some((Prompt::Expression, String::new()));
            }
            KeyCode::Char('w') => {
                let kind = if self.columns[0].kind == ColumnKind::Labels {
                    ColumnKind::Variables
                } else {
                    ColumnKind::Labels
                };
                self.select_root(kind);
                self.inspect();
            }
            KeyCode::Char('y') => {
                let value = self.selected()?;
                self.scan_tags();
                let (column, status) = self.producers(value, &self.inspection.parts);
                self.enter(column);
                self.status = status;
            }
            KeyCode::Char('s') => {
                self.selected()?;
                self.prompt = Some((Prompt::Save, String::new()));
            }
            KeyCode::Delete | KeyCode::Char('x')
                if self.current().kind == ColumnKind::Variables =>
            {
                if kind == KeyEventKind::Press {
                    let column = self.columns.last_mut().unwrap();
                    if column.row().is_none() {
                        return Err("Select a variable to delete".into());
                    }
                    let removed = column.rows.remove(column.selected);
                    column.selected = column.selected.min(column.rows.len().saturating_sub(1));
                    self.inspect();
                    self.status = format!("Removed ${}", removed.name);
                }
            }
            KeyCode::Char('!') => {
                self.filesystem(false)?;
                self.prompt = Some((Prompt::Run, String::new()));
            }
            KeyCode::Char(key @ ('m' | 'i' | 'r' | 'x')) => {
                self.filesystem(matches!(key, 'r' | 'x'))?;
                let edit = match key {
                    'm' => Edit::Mkdir,
                    'i' => Edit::Import,
                    'r' => Edit::Rename,
                    _ => Edit::Remove,
                };
                self.prompt = Some((Prompt::Edit(edit), String::new()));
            }
            _ => {}
        }
        Ok(())
    }
}

const HELP: &str = "↑ ↓ or j/k     Move selection
← → or h/l    Back / open
Enter          Open highlighted object
Tab            Focus or leave the inspector
v              Switch format
Home / End     First / last entry
PgUp / PgDn    Move ten entries
J / K          Scroll inspector
d              Inspect thunk or encode definition
o              Resolve or browse Flatware contents
w              Switch between labels and variables
:              Enter a Fix expression ($it is the selection)
y              Why? Show producers and load sources
e              Evaluate highlighted value
f              Force highlighted thunk
a              Apply highlighted combination
L              Load highlighted backing
!              Run a Flatware program
m / i          Make directory / import host path
r / x          Rename / remove directory entry
Delete / x     Remove selected session variable
s              Save highlighted value to a new label
R              Refresh
q / Esc        Close help or quit

Blue Tree/Tag · White Blob · Green Thunk · Yellow Shallow · Red Strict
Bold result present · Italic Ref · Underline missing backing";

fn navigation_style(repository: &Repository, handle: Handle) -> Style {
    let backing = repository.has_backing(handle.object_descriptor()).ok();
    let data_color = if handle.is_tree_data() {
        Color::LightBlue
    } else {
        Color::White
    };
    let (color, bold) = match handle.view() {
        HandleView::Object(_) | HandleView::Ref(_) => (data_color, backing == Some(true)),
        HandleView::Thunk(thunk) => (
            Color::Green,
            match thunk.view() {
                ThunkView::Identification(_) => backing == Some(true),
                _ => coupon_preview(repository, handle).is_some(),
            },
        ),
        HandleView::Encode(encode) => (
            match encode.view() {
                EncodeView::Strict(_) => Color::Red,
                EncodeView::Shallow(_) => Color::Yellow,
            },
            coupon_preview(repository, handle).is_some(),
        ),
    };
    let mut style = Style::default().fg(color);
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if matches!(handle.view(), HandleView::Ref(_)) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if backing == Some(false) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

fn draw_column(
    frame: &mut Frame<'_>,
    area: Rect,
    column: &Column,
    focused: bool,
    preview: bool,
    mut style_for: impl FnMut(Handle) -> Style,
) {
    let height = area.height.saturating_sub(2) as usize;
    let offset = column.selected.saturating_add(1).saturating_sub(height);
    let items = column.rows.iter().skip(offset).take(height).map(|row| {
        let name = display_text(&row.name);
        let text = if let Some(description) = row.description {
            format!("${name}  {description}")
        } else {
            name
        };
        let dim = row.dim || (preview && column.dim_preview);
        let mut style =
            if let Some(handle) = row.contents.or_else(|| row.value.as_ref().ok().copied()) {
                style_for(handle)
            } else if dim {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
            };
        if dim {
            style = style.add_modifier(Modifier::DIM);
        }
        ListItem::new(text).style(style)
    });
    let border = if focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let title = if preview {
        format!("{} →", column.title())
    } else {
        column.title().into()
    };
    let highlight = Style::default().add_modifier(Modifier::REVERSED);
    let list = List::new(items)
        .block(
            Block::bordered()
                .title(title)
                .border_style(Style::default().fg(border)),
        )
        .highlight_style(highlight);
    let selected =
        (!preview && column.row().is_some()).then_some(column.selected.saturating_sub(offset));
    frame.render_stateful_widget(
        list,
        area,
        &mut ListState::default().with_selected(selected),
    );
}

fn draw(frame: &mut Frame<'_>, browser: &mut Browser) {
    let [body, status, keys] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    if browser.help {
        frame.render_widget(
            Paragraph::new(HELP).block(Block::bordered().title("Keys")),
            body,
        );
        frame.render_widget(Paragraph::new("Esc to close"), keys);
        return;
    }

    let preview = browser.inspection.child.as_ref();
    let unresolved_directory = browser.inspection.is_directory && preview.is_none();
    let current = browser.columns.len() - 1;
    let max_columns = (body.width.saturating_sub(32) / 19).clamp(2, 3) as usize;
    let count = (max_columns - 1).min(browser.columns.len());
    let start = browser.columns.len() - count;
    let show_preview = preview.is_some() || unresolved_directory;
    let pane_count = count + usize::from(show_preview);
    let column_width = if body.width < 60 {
        Constraint::Percentage(30)
    } else {
        Constraint::Length(((body.width - 32) / max_columns as u16).clamp(19, 26))
    };
    let mut constraints = vec![column_width; pane_count];
    constraints.push(Constraint::Min(0));
    let areas = Layout::horizontal(constraints).split(body);
    let mut styles = BTreeMap::new();
    let mut style_for = |handle: Handle| {
        let name = *handle.as_bytes();
        *styles.entry(name).or_insert_with(|| {
            browser
                .row_styles
                .remove(&name)
                .unwrap_or_else(|| navigation_style(&browser.repository, handle))
        })
    };
    for (index, (column, &area)) in browser.columns[start..]
        .iter()
        .zip(areas.iter())
        .enumerate()
    {
        draw_column(
            frame,
            area,
            column,
            start + index == current && browser.inspector_link.is_none(),
            false,
            &mut style_for,
        );
    }
    if show_preview {
        if let Some(column) = preview {
            draw_column(frame, areas[count], column, false, true, &mut style_for);
        } else {
            frame.render_widget(
                Block::bordered()
                    .title("Directory →")
                    .border_style(Color::DarkGray),
                areas[count],
            );
        }
    }
    browser.row_styles = styles;

    let inspector_area = areas[pane_count];
    let inspector_width = inspector_area.width.saturating_sub(2);
    let mut lines = inspector_lines(&browser.inspection.lines, inspector_width);
    if let Some(index) = browser.inspector_link
        && let Some(&(line, _)) = browser.inspection.links.get(index)
    {
        let wrapped = |lines| {
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .line_count(inspector_width)
        };
        let top = wrapped(lines[..line].to_vec());
        let bottom = wrapped(lines[..=line].to_vec());
        let height = usize::from(inspector_area.height.saturating_sub(2));
        browser.scroll = usize::from(browser.scroll)
            .max(bottom.saturating_sub(height))
            .min(top)
            .min(usize::from(u16::MAX)) as u16;
        lines[line] = lines[line].clone().patch_style(Modifier::REVERSED);
    }
    let inspector = Paragraph::new(lines)
        .block(
            Block::bordered()
                .title(
                    match (
                        browser.inspection.contents.is_some(),
                        browser.inspection.is_directory,
                    ) {
                        (true, true) => "Dir",
                        (true, false) => "File",
                        _ => "Object",
                    },
                )
                .border_style(if browser.inspector_link.is_some() {
                    Color::Cyan
                } else {
                    Color::DarkGray
                }),
        )
        .wrap(Wrap { trim: false });
    let inspector_height = inspector_area.height.saturating_sub(2);
    let last_line = inspector
        .line_count(inspector_width)
        .saturating_sub(inspector_height as usize);
    browser.scroll = usize::from(browser.scroll).min(last_line) as u16;
    frame.render_widget(inspector.scroll((browser.scroll, 0)), inspector_area);
    frame.render_widget(Paragraph::new(display_text(&browser.status)), status);
    let key_text = match &browser.prompt {
        Some((prompt, input)) => {
            let mut line = format!("{} › {}", prompt.title(), display_text(input));
            let skip = line.chars().count().saturating_sub(keys.width as usize);
            if skip > 0 {
                line = line.chars().skip(skip).collect();
            }
            line
        }
        None if browser.inspector_link.is_some() => {
            "↑↓ Select link  Enter Follow  Tab Back  ? Keys".into()
        }
        None => {
            let other = browser.other_root.title();
            format!(
                "↑↓ Move  ←→ Browse  Tab Inspector  w {other}  : Expression  y Why?  s Label  ? Keys"
            )
        }
    };
    frame.render_widget(
        Paragraph::new(key_text).style(Style::default().fg(Color::Cyan)),
        keys,
    );
}

fn execute(
    browser: &mut Browser,
    terminal: &mut DefaultTerminal,
    global: &Global,
    options: &Options,
    work: Work,
    input: &str,
) -> Result<()> {
    if !matches!(work, Work::Expression) {
        browser.selected()?;
    }
    ratatui::try_restore()?;
    let result = (|| -> Result<()> {
        let mut client = global.open(options.clone())?;
        browser.work(work, input, &mut client, &global.bindings)?;
        client.close()?;
        browser.scan_tags();
        Ok(())
    })();
    browser.row_styles.clear();
    enable_raw_mode()?;
    terminal.backend_mut().execute(EnterAlternateScreen)?;
    terminal.clear()?;
    result
}

pub(crate) fn run(global: &Global, options: Options, expression: Option<&str>) -> Result<u8> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("fix tui requires an interactive terminal".into());
    }
    let path = std::env::current_dir()?;
    let repository = Repository::discover(path.to_str().ok_or("non-UTF-8 path")?)?
        .with_overrides(options.identities.clone(), options.unsigned);
    let initial = if let Some(expression) = expression {
        let mut client = global.open(options.clone())?;
        let mut expressions =
            fixcli::expressions::Expressions::new(&mut client, global.bindings.clone());
        let value = crate::one(&mut expressions, expression)?.eval()?;
        let result = save_handle(&mut client, &value)?;
        client.close()?;
        Some(result)
    } else {
        None
    };
    let mut browser = Browser::open(repository)?;
    if let Some(result) = initial {
        browser.add_results(&[("Eval result", result)]);
    }
    let mut terminal = ratatui::try_init()?;
    let result = (|| -> Result<()> {
        loop {
            browser.update_tags();
            terminal.draw(|frame| draw(frame, &mut browser))?;
            if browser.tag_scan.is_some() && !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let Event::Key(KeyEvent {
                code,
                modifiers,
                kind,
                ..
            }) = event::read()?
            else {
                continue;
            };
            if kind == KeyEventKind::Release {
                continue;
            }
            let control = modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
                break;
            }
            let outcome = if let Some((_, input)) = &mut browser.prompt {
                match code {
                    KeyCode::Esc => browser.prompt = None,
                    KeyCode::Backspace => {
                        input.pop();
                    }
                    KeyCode::Char(ch) if !control => input.push(ch),
                    KeyCode::Enter => {
                        let (prompt, input) = browser.prompt.take().unwrap();
                        let result = match prompt {
                            Prompt::Expression if input.trim().is_empty() => {
                                Err("Enter a Fix expression".into())
                            }
                            Prompt::Expression => execute(
                                &mut browser,
                                &mut terminal,
                                global,
                                &options,
                                Work::Expression,
                                &input,
                            ),
                            Prompt::Run => program_args(&input).and_then(|args| {
                                execute(
                                    &mut browser,
                                    &mut terminal,
                                    global,
                                    &options,
                                    Work::Run(args),
                                    "",
                                )
                            }),
                            _ => browser.finish_prompt(prompt, &input),
                        };
                        if let Err(error) = result {
                            browser.status = error.to_string();
                        }
                    }
                    _ => {}
                }
                Ok(())
            } else if browser.help {
                if matches!(code, KeyCode::Esc | KeyCode::Char('?' | 'q')) {
                    browser.help = false;
                }
                Ok(())
            } else if control {
                Ok(())
            } else if browser.inspector_link.is_some() {
                browser.browse_inspector(code);
                Ok(())
            } else {
                let work = match code {
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Char('e') => Some(Work::Eval),
                    KeyCode::Char('a') => Some(Work::Apply),
                    KeyCode::Char('L') => Some(Work::Load),
                    KeyCode::Char('f') => Some(Work::Force),
                    KeyCode::Char('o') if kind == KeyEventKind::Press => {
                        if !browser.open_preview() && browser.inspection.contents_pending {
                            Some(Work::Contents)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                match work {
                    Some(work) if kind == KeyEventKind::Press => {
                        execute(&mut browser, &mut terminal, global, &options, work, "")
                    }
                    Some(_) => Ok(()),
                    None => browser.browse(code, kind),
                }
            };
            if let Err(error) = outcome {
                browser.status = error.to_string();
            }
        }
        Ok(())
    })();
    let restore = ratatui::try_restore();
    result?;
    restore?;
    Ok(0)
}
