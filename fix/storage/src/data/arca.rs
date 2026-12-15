use alloc::sync::Arc;
use bytes::Buf;
use kernel::prelude::{Box, Entry, Null, Page, Table, Tuple, Value, Vec, vec};

#[derive(Default)]
pub struct RetainedMemory(kernel::kthread::KMutex<Vec<kernel::memory::FreeMemory>>);

impl core::fmt::Debug for RetainedMemory {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RetainedMemory")
            .field("allocations", &self.0.lock().len())
            .finish()
    }
}

impl RetainedMemory {
    #[inline]
    pub fn keep(&self, memory: kernel::memory::FreeMemory) {
        if kernel::memory::ACCOUNTING_ENABLED {
            self.0.lock().push(memory);
        }
    }
}

const CHUNK_SIZE: usize = 1 << 30;
const SMALL_LIMIT: usize = 512;

fn is_zero(bytes: &[u8]) -> bool {
    let (words, remainder) = bytes.as_chunks::<8>();
    words.iter().all(|word| u64::from_ne_bytes(*word) == 0)
        && remainder.iter().all(|byte| *byte == 0)
}

#[derive(Clone, Debug)]
pub struct ImmutableBytes {
    len: usize,
    backing: Backing,
    memory: Option<Arc<RetainedMemory>>,
}

#[derive(Clone, Debug)]
enum Backing {
    Empty,
    Small(Arc<Small>),
    Page(Page),
    Tables(Vec<Table>),
}

#[derive(Debug)]
struct Small {
    bytes: Box<[u8]>,
    page: kernel::kthread::KMutex<Option<Page>>,
}

impl Small {
    fn page(&self) -> Page {
        self.page
            .lock()
            .get_or_insert_with(|| page_for_bytes(&self.bytes))
            .clone()
    }
}

fn page_for_bytes(bytes: &[u8]) -> Page {
    let mut page = Page::new(4096);
    assert_eq!(page.write(0, bytes), bytes.len());
    Page::from_inner(page.into_inner().shared())
}

#[derive(Clone)]
struct Cursor {
    data: ImmutableBytes,
    position: usize,
    page: Option<(Page, usize)>,
}

impl Buf for Cursor {
    fn remaining(&self) -> usize {
        self.data.len - self.position
    }

    fn chunk(&self) -> &[u8] {
        if let Backing::Small(small) = &self.data.backing {
            return &small.bytes[self.position..];
        }
        let Some((page, offset)) = &self.page else {
            return &[];
        };
        let length = self.remaining().min(page.len() - offset);
        &page.inner()[*offset..*offset + length]
    }

    fn advance(&mut self, count: usize) {
        assert!(count <= self.remaining());
        if matches!(self.data.backing, Backing::Small(_)) {
            self.position += count;
            return;
        }
        let in_page = count < self.chunk().len();
        self.position += count;
        if in_page {
            self.page.as_mut().unwrap().1 += count;
        } else if self.position < self.data.len {
            self.page = Some(self.data.page(self.position));
        } else {
            self.page = None;
        }
    }
}

impl ImmutableBytes {
    #[inline]
    pub fn retain(mut self, memory: kernel::memory::FreeMemory) -> Self {
        if kernel::memory::ACCOUNTING_ENABLED {
            self.memory.get_or_insert_with(Arc::default).keep(memory);
        }
        self
    }

    pub(crate) fn with_memory(mut self, memory: Arc<RetainedMemory>) -> Self {
        if kernel::memory::ACCOUNTING_ENABLED && self.memory.is_none() {
            self.memory = Some(memory);
        }
        self
    }
    pub fn into_buf(self) -> impl Buf + Clone {
        let page =
            (!matches!(self.backing, Backing::Empty | Backing::Small(_))).then(|| self.page(0));
        Cursor {
            data: self,
            position: 0,
            page,
        }
    }

    pub fn from_tables(tables: Vec<Table>, len: usize) -> Self {
        assert!(len <= 4 * CHUNK_SIZE);
        assert_eq!(tables.len(), len.div_ceil(CHUNK_SIZE).max(1));
        if len == 0 {
            return Self::new(&[]);
        }
        if len <= 4096 {
            let mut table = tables.into_iter().next().unwrap();
            loop {
                match table.take(0).expect("byte mapping") {
                    Entry::ROTable(child) | Entry::RWTable(child) => table = child,
                    Entry::ROPage(page) | Entry::RWPage(page) => {
                        return Self::from_page_len(page, len);
                    }
                    Entry::Null(_) => panic!("missing byte mapping"),
                }
            }
        }
        let tables = tables
            .into_iter()
            .enumerate()
            .map(|(index, table)| {
                let used = (len - index * CHUNK_SIZE).min(CHUNK_SIZE);
                assert!(table.len() >= used && table.len() <= CHUNK_SIZE);
                if len > CHUNK_SIZE {
                    assert_eq!(table.len(), CHUNK_SIZE);
                }
                let table = if len <= CHUNK_SIZE {
                    let mut table = table;
                    while table.len() > 1 << 21 && used <= table.len() / 512 {
                        table = match table.take(0).expect("byte mapping") {
                            Entry::ROTable(child) | Entry::RWTable(child) => child,
                            _ => panic!("missing byte mapping"),
                        };
                    }
                    table
                } else {
                    table
                };
                Self::freeze(table, used)
            })
            .collect();
        Self {
            len,
            backing: Backing::Tables(tables),
            memory: None,
        }
    }

    fn freeze(mut table: Table, len: usize) -> Table {
        let span = table.len() / 512;
        let mut frozen = Table::new(table.len());
        for index in 0..len.div_ceil(span) {
            let entry = table.take(index).expect("byte mapping");
            let offset = index * span;
            let used = (len - offset).min(span);
            let entry = match entry {
                Entry::ROTable(child) | Entry::RWTable(child) => {
                    Entry::ROTable(Self::freeze(child, used))
                }
                Entry::ROPage(mut page) | Entry::RWPage(mut page) => {
                    assert_eq!(page.len(), 4096);
                    if used < page.len() && !page.with_ref(|bytes| is_zero(&bytes[used..])) {
                        page.with_mut(|bytes| bytes[used..].fill(0));
                    }
                    Entry::ROPage(page)
                }
                Entry::Null(_) => panic!("missing byte mapping"),
            };
            frozen.set(index, entry).expect("byte mapping");
        }
        Table::from_inner(frozen.into_inner().shared())
    }

    pub fn new(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self {
                len: 0,
                backing: Backing::Empty,
                memory: None,
            };
        }
        if bytes.len() <= SMALL_LIMIT {
            return Self {
                len: bytes.len(),
                backing: Backing::Small(Arc::new(Small {
                    bytes: bytes.into(),
                    page: kernel::kthread::KMutex::new(None),
                })),
                memory: None,
            };
        }
        if bytes.len() <= 4096 {
            return Self {
                len: bytes.len(),
                backing: Backing::Page(page_for_bytes(bytes)),
                memory: None,
            };
        }
        let mut tables = Vec::new();
        for chunk in bytes.chunks(CHUNK_SIZE) {
            let span = if bytes.len() > CHUNK_SIZE {
                CHUNK_SIZE
            } else {
                chunk.len()
            };
            let mut mapping = Table::new(span);
            for (index, bytes) in chunk.chunks(4096).enumerate() {
                let mut page = Page::new(4096);
                assert_eq!(page.write(0, bytes), bytes.len());
                assert!(mapping.map(index * 4096, Entry::ROPage(page)).is_ok());
            }
            tables.push(Self::share_mapping(mapping));
        }
        Self {
            len: bytes.len(),
            backing: Backing::Tables(tables),
            memory: None,
        }
    }

    fn share_mapping(mut table: Table) -> Table {
        if table.len() > 1 << 21 {
            for index in 0..512 {
                let entry = table.take(index).expect("byte mapping");
                let entry = match entry {
                    Entry::RWTable(child) => Entry::ROTable(Self::share_mapping(child)),
                    entry => entry,
                };
                table.set(index, entry).expect("byte mapping");
            }
        }
        Table::from_inner(table.into_inner().shared())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn with_bytes(self, offset: usize, bytes: &[u8]) -> Self {
        let end = offset
            .checked_add(bytes.len())
            .expect("byte range overflow");
        assert!(offset <= self.len && end <= 4 * CHUNK_SIZE);
        if bytes.is_empty() {
            return self;
        }
        let len = self.len.max(end);
        let mut tables = match self.backing {
            Backing::Empty => return Self::new(bytes),
            Backing::Small(small) => {
                let mut contents = vec![0; len];
                contents[..self.len].copy_from_slice(&small.bytes);
                contents[offset..end].copy_from_slice(bytes);
                return Self::new(&contents);
            }
            Backing::Tables(tables) => tables,
            Backing::Page(mut page) if end <= page.len() => {
                assert_eq!(page.write(offset, bytes), bytes.len());
                return Self {
                    len,
                    backing: Backing::Page(Page::from_inner(page.into_inner().shared())),
                    memory: None,
                };
            }
            Backing::Page(page) => match Self::from_page(page).mapped_value() {
                Value::Table(table) => vec![table],
                Value::Tuple(tables) => tables
                    .into_iter()
                    .map(|table| table.try_into().unwrap())
                    .collect(),
                _ => unreachable!(),
            },
        };
        while tables.len() < len.div_ceil(CHUNK_SIZE) {
            tables.push(Table::new(CHUNK_SIZE));
        }
        let mut position = offset;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let table = &mut tables[position / CHUNK_SIZE];
            let base = (position % CHUNK_SIZE) & !4095;
            let mut page = if base < table.len() {
                match table.unmap(base).expect("byte mapping") {
                    Entry::ROPage(page) | Entry::RWPage(page) => page,
                    Entry::Null(_) => Page::new(4096),
                    _ => unreachable!(),
                }
            } else {
                Page::new(4096)
            };
            let size = remaining.len().min(4096 - position % 4096);
            assert_eq!(page.write(position % 4096, &remaining[..size]), size);
            assert!(table.map(base, Entry::ROPage(page)).is_ok());
            position += size;
            remaining = &remaining[size..];
        }
        Self {
            len,
            backing: Backing::Tables(tables.into_iter().map(Self::share_mapping).collect()),
            memory: None,
        }
    }

    pub fn from_page(page: Page) -> Self {
        let len = page.len();
        Self::from_page_len(page, len)
    }

    pub fn from_page_len(mut page: Page, len: usize) -> Self {
        assert!(len <= page.len());
        if len == 0 {
            return Self::new(&[]);
        }
        if len < page.len() && !page.with_ref(|bytes| is_zero(&bytes[len..])) {
            page.with_mut(|bytes| bytes[len..].fill(0));
        }
        Self {
            len,
            backing: Backing::Page(Page::from_inner(page.into_inner().shared())),
            memory: None,
        }
    }

    pub fn from_value(value: Value, len: usize) -> Self {
        match value {
            Value::Null(_) if len == 0 => Self::new(&[]),
            Value::Page(page) => Self::from_page_len(page, len),
            Value::Table(table) => Self::from_tables(vec![table], len),
            Value::Tuple(tables) => Self::from_tables(
                tables
                    .into_iter()
                    .map(|table| table.try_into().expect("expected byte mapping"))
                    .collect(),
                len,
            ),
            _ => panic!("expected immutable byte backing"),
        }
    }

    pub fn value(&self) -> Value {
        match &self.backing {
            Backing::Empty => Null::new().into(),
            Backing::Small(small) => small.page().into(),
            Backing::Page(page) => page.clone().into(),
            Backing::Tables(tables) => backing_value(tables),
        }
    }

    pub fn attachment(&self) -> Value {
        match &self.backing {
            Backing::Page(page) if page.len() != 4096 => self.mapped_value(),
            _ => self.value(),
        }
    }

    pub fn mapped_value(&self) -> Value {
        if self.is_empty() {
            return Null::new().into();
        }
        let mut tables = Vec::new();
        for base in (0..self.len.max(1)).step_by(CHUNK_SIZE) {
            let len = (self.len - base).min(CHUNK_SIZE);
            let mut table = Table::new(if self.len > CHUNK_SIZE {
                CHUNK_SIZE
            } else {
                len
            });
            for offset in (0..len).step_by(4096) {
                let (page, position) = self.page(base + offset);
                let page = if page.len() == 4096 {
                    page
                } else {
                    let mut bytes = [0; 4096];
                    let used = (len - offset).min(bytes.len());
                    assert_eq!(page.read(position, &mut bytes[..used]), used);
                    let mut copy = Page::new(4096);
                    assert_eq!(copy.write(0, &bytes), bytes.len());
                    copy
                };
                assert!(table.map(offset, Entry::ROPage(page)).is_ok());
            }
            tables.push(Self::share_mapping(table));
        }
        backing_value(&tables)
    }

    pub fn page(&self, offset: usize) -> (Page, usize) {
        assert!(offset < self.len);
        let table = match &self.backing {
            Backing::Empty => unreachable!(),
            Backing::Small(small) => return (small.page(), offset),
            Backing::Page(page) => return (page.clone(), offset),
            Backing::Tables(tables) => &tables[offset / CHUNK_SIZE],
        };
        let (page, offset) = table
            .inner()
            .page(offset % CHUNK_SIZE)
            .expect("byte mapping");
        (Page::from_inner(page), offset)
    }

    pub fn read(&self, mut offset: usize, mut output: &mut [u8]) {
        assert!(offset <= self.len && output.len() <= self.len - offset);
        if let Backing::Small(small) = &self.backing {
            output.copy_from_slice(&small.bytes[offset..offset + output.len()]);
            return;
        }
        while !output.is_empty() {
            let (page, position) = self.page(offset);
            let count = output.len().min(page.len() - position);
            assert_eq!(page.read(position, &mut output[..count]), count);
            offset += count;
            output = &mut output[count..];
        }
    }

    pub fn to_bytes(&self) -> Box<[u8]> {
        let mut bytes = vec![0; self.len];
        let mut position = 0;
        self.for_each_chunk(|chunk| {
            bytes[position..position + chunk.len()].copy_from_slice(chunk);
            position += chunk.len();
        });
        bytes.into_boxed_slice()
    }

    pub fn for_each_chunk(&self, mut f: impl FnMut(&[u8])) {
        match &self.backing {
            Backing::Empty => return f(&[]),
            Backing::Small(small) => return f(&small.bytes),
            Backing::Page(page) => {
                page.with_ref(|bytes| f(&bytes[..self.len]));
                return;
            }
            Backing::Tables(_) => {}
        }
        for position in (0..self.len).step_by(4096) {
            let (page, offset) = self.page(position);
            let size = (self.len - position).min(4096);
            page.with_ref(|bytes| f(&bytes[offset..offset + size]));
        }
    }
}

pub fn backing_value(tables: &[Table]) -> Value {
    assert!(!tables.is_empty() && tables.len() <= 4);
    if tables.len() == 1 {
        return tables[0].clone().into();
    }
    let mut chunks = Tuple::new(tables.len());
    for (index, table) in tables.iter().enumerate() {
        assert_eq!(table.len(), CHUNK_SIZE);
        chunks.set(index, table.clone());
    }
    chunks.into()
}
