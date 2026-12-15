use crate::paging::{HardwarePage, Impossible};
use crate::prelude::*;

use crate::types::page::Page;

use crate::page::CowPage;

type TableImpossible = AugmentedPageTable<Impossible>;
type Table2MB = AugmentedPageTable<PageTable2MB>;
type Table1GB = AugmentedPageTable<PageTable1GB>;
type Table512GB = AugmentedPageTable<PageTable512GB>;
// type Table256TB = AugmentedPageTable<PageTable256TB>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Table {
    Table2MB(CowPage<Table2MB>),
    Table1GB(CowPage<Table1GB>),
    Table512GB(CowPage<Table512GB>),
}

pub type Entry = arca::Entry<Runtime>;

impl Table {
    pub(crate) fn share_subtables(&mut self) {
        match self {
            Self::Table2MB(_) => {}
            Self::Table1GB(CowPage::Unique(table)) => table.share_subtables(),
            Self::Table512GB(CowPage::Unique(table)) => table.share_subtables(),
            Self::Table1GB(CowPage::Shared(_)) | Self::Table512GB(CowPage::Shared(_)) => {}
        }
    }

    pub fn inspect(
        &self,
        base: usize,
        include: &mut impl FnMut(usize, usize) -> bool,
        page: &mut impl FnMut(usize, usize),
        node: &mut impl FnMut(usize),
    ) {
        match self {
            Self::Table2MB(table) => table.visit(base, include, page, node),
            Self::Table1GB(table) => table.visit(base, include, page, node),
            Self::Table512GB(table) => table.visit(base, include, page, node),
        }
    }

    pub(crate) fn visit_allocations(&self, visit: &mut dyn FnMut(usize, usize) -> bool) {
        match self {
            Self::Table2MB(table) => table.visit_allocations(visit),
            Self::Table1GB(table) => table.visit_allocations(visit),
            Self::Table512GB(table) => table.visit_allocations(visit),
        }
    }

    pub fn shared(self) -> Self {
        match self {
            Self::Table2MB(table) => Self::Table2MB(table.shared().into()),
            Self::Table1GB(table) => Self::Table1GB(table.shared().into()),
            Self::Table512GB(table) => Self::Table512GB(table.shared().into()),
        }
    }

    pub fn new(size: usize) -> Table {
        if size <= Table2MB::SIZE {
            Table::Table2MB(Default::default())
        } else if size <= Table1GB::SIZE {
            Table::Table1GB(Default::default())
        } else if size <= Table512GB::SIZE {
            Table::Table512GB(Default::default())
        } else {
            panic!("attempted to create table with size {size}");
        }
    }
}

impl Default for Table {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Table {
    pub fn page(&self, offset: usize) -> Option<(Page, usize)> {
        match self {
            Self::Table2MB(table) => table.page(offset),
            Self::Table1GB(table) => table.page(offset),
            Self::Table512GB(table) => table.page(offset),
        }
    }

    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> usize {
        match self {
            Table::Table2MB(table) => table.read(offset, bytes),
            Table::Table1GB(table) => table.read(offset, bytes),
            Table::Table512GB(table) => table.read(offset, bytes),
        }
    }

    /// Writes into memory this table owns alone, stopping where it would change a mapping.
    pub fn write_unique(&mut self, offset: usize, bytes: &[u8]) -> usize {
        match self {
            Table::Table2MB(CowPage::Unique(table)) => table.write_unique(offset, bytes),
            Table::Table1GB(CowPage::Unique(table)) => table.write_unique(offset, bytes),
            Table::Table512GB(CowPage::Unique(table)) => table.write_unique(offset, bytes),
            _ => 0,
        }
    }

    pub fn set(&mut self, index: usize, entry: Entry) -> Result<Entry, Entry> {
        Ok(match self {
            Table::Table2MB(table) => table.entry_mut(index).replace(entry.try_into()?).into(),
            Table::Table1GB(table) => table.entry_mut(index).replace(entry.try_into()?).into(),
            Table::Table512GB(table) => table.entry_mut(index).replace(entry.try_into()?).into(),
        })
    }

    pub fn get(&self, index: usize) -> Entry {
        match self {
            Table::Table2MB(table) => table
                .entry(index)
                .map(|x| x.clone().unmap().into())
                .unwrap_or_else(|| arca::Entry::Null(1 << 12)),
            Table::Table1GB(table) => table
                .entry(index)
                .map(|x| x.clone().unmap().into())
                .unwrap_or_else(|| arca::Entry::Null(1 << 21)),
            Table::Table512GB(table) => table
                .entry(index)
                .map(|x| x.clone().unmap().into())
                .unwrap_or_else(|| arca::Entry::Null(1 << 30)),
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Table::Table2MB(_) => 1 << 21,
            Table::Table1GB(_) => 1 << 30,
            Table::Table512GB(_) => 1 << 39,
        }
    }
}

fn children<P: HardwarePage, T: HardwarePageTable>(
    table: &AugmentedPageTable<[crate::paging::Entry<P, T>; 512]>,
    base: usize,
    include: &mut dyn FnMut(usize, usize) -> bool,
    page: &mut dyn FnMut(usize, usize),
    node: &mut dyn FnMut(usize),
) where
    [crate::paging::Entry<P, T>; 512]: HardwarePageTable<Entry = crate::paging::Entry<P, T>>,
    crate::paging::Entry<P, T>: HardwarePageTableEntry<Page = P, Table = T>,
    AugmentedPageTable<T>: Mappings,
{
    let mut entries = 0;
    for index in table.offset()..table.offset() + table.len() {
        let entry = table.entry(index).unwrap();
        let address = base + index * P::SIZE;
        if !entry.present() || !include(address, P::SIZE) {
            continue;
        }
        entries += 1;
        match entry.table() {
            Some(child) => child.visit(address, include, page, node),
            None => page(address, P::SIZE),
        }
    }
    node(entries);
}
trait Mappings {
    fn visit_allocations(&self, visit: &mut dyn FnMut(usize, usize) -> bool);
    fn visit(
        &self,
        base: usize,
        include: &mut dyn FnMut(usize, usize) -> bool,
        page: &mut dyn FnMut(usize, usize),
        node: &mut dyn FnMut(usize),
    );
}
impl Mappings for AugmentedPageTable<Impossible> {
    fn visit_allocations(&self, _: &mut dyn FnMut(usize, usize) -> bool) {}

    fn visit(
        &self,
        _: usize,
        _: &mut dyn FnMut(usize, usize) -> bool,
        _: &mut dyn FnMut(usize, usize),
        _: &mut dyn FnMut(usize),
    ) {
    }
}
macro_rules! mappings {
    ($table:ty) => {
        impl Mappings for AugmentedPageTable<$table> {
            fn visit_allocations(&self, visit: &mut dyn FnMut(usize, usize) -> bool) {
                if !visit(self as *const Self as usize, core::mem::size_of_val(self)) {
                    return;
                }
                for index in self.offset()..self.offset() + self.len() {
                    let entry = self.entry(index).unwrap();
                    if let Some(child) = entry.table() {
                        child.visit_allocations(visit);
                    } else if let Some(address) = entry.owned_page() {
                        visit(address, <<<$table as HardwarePageTable>::Entry as HardwarePageTableEntry>::Page as HardwarePage>::SIZE);
                    }
                }
            }

            fn visit(
                &self,
                base: usize,
                include: &mut dyn FnMut(usize, usize) -> bool,
                page: &mut dyn FnMut(usize, usize),
                node: &mut dyn FnMut(usize),
            ) {
                children(self, base, include, page, node)
            }
        }
    };
}
mappings!(PageTable2MB);
mappings!(PageTable1GB);
mappings!(PageTable512GB);

trait PageAt {
    fn page(&self, offset: usize) -> Option<(Page, usize)>;
}

impl PageAt for AugmentedPageTable<Impossible> {
    fn page(&self, _: usize) -> Option<(Page, usize)> {
        None
    }
}

impl<P: HardwarePage, T: HardwarePageTable> PageAt
    for AugmentedPageTable<[crate::paging::Entry<P, T>; 512]>
where
    [crate::paging::Entry<P, T>; 512]: HardwarePageTable<Entry = crate::paging::Entry<P, T>>,
    crate::paging::Entry<P, T>: HardwarePageTableEntry<Page = P, Table = T>,
    Page: From<CowPage<P>>,
    AugmentedPageTable<T>: PageAt,
{
    fn page(&self, offset: usize) -> Option<(Page, usize)> {
        let span = <[crate::paging::Entry<P, T>; 512] as HardwarePageTable>::SIZE / 512;
        let entry = self.entry(offset / span)?;
        let offset = offset % span;
        if let Some(table) = entry.table() {
            return table.page(offset);
        }
        let page = match entry.clone().unmap() {
            AugmentedUnmappedPage::UniquePage(page) => CowPage::Unique(page),
            AugmentedUnmappedPage::SharedPage(page) | AugmentedUnmappedPage::CopyOnWrite(page) => {
                CowPage::Shared(page)
            }
            _ => return None,
        };
        Some((page.into(), offset))
    }
}

impl<P: HardwarePage, T: HardwarePageTable> From<AugmentedUnmappedPage<P, T>> for Entry
where
    Page: From<CowPage<P>>,
    Table: From<CowPage<AugmentedPageTable<T>>>,
{
    fn from(value: AugmentedUnmappedPage<P, T>) -> Self {
        match value {
            AugmentedUnmappedPage::None => arca::Entry::Null(core::cmp::max(P::SIZE, T::SIZE)),
            AugmentedUnmappedPage::UniquePage(page) => {
                arca::Entry::RWPage(arca::Page::from_inner(CowPage::Unique(page).into()))
            }
            AugmentedUnmappedPage::CopyOnWrite(page) => {
                arca::Entry::RWPage(arca::Page::from_inner(CowPage::Shared(page).into()))
            }
            AugmentedUnmappedPage::SharedPage(page) => {
                arca::Entry::ROPage(arca::Page::from_inner(CowPage::Shared(page).into()))
            }
            AugmentedUnmappedPage::Global(_) => todo!(),
            AugmentedUnmappedPage::UniqueTable(page) => {
                arca::Entry::RWTable(arca::Table::from_inner(CowPage::Unique(page).into()))
            }
            AugmentedUnmappedPage::CopyOnWriteTable(page) => {
                arca::Entry::RWTable(arca::Table::from_inner(CowPage::Shared(page).into()))
            }
            AugmentedUnmappedPage::SharedTable(page) => {
                arca::Entry::ROTable(arca::Table::from_inner(CowPage::Shared(page).into()))
            }
        }
    }
}

impl<P: HardwarePage, T: HardwarePageTable> TryFrom<Entry> for AugmentedUnmappedPage<P, T>
where
    CowPage<P>: TryFrom<Page, Error = Page>,
    CowPage<AugmentedPageTable<T>>: TryFrom<Table, Error = Table>,
{
    type Error = Entry;

    fn try_from(value: Entry) -> Result<Self, Self::Error> {
        Ok(match value {
            arca::Entry::Null(_) => AugmentedUnmappedPage::None,
            arca::Entry::ROPage(page) => AugmentedUnmappedPage::SharedPage({
                let page: CowPage<P> = page
                    .into_inner()
                    .try_into()
                    .map_err(|x| arca::Entry::ROPage(arca::Page::from_inner(x)))?;
                page.shared()
            }),
            arca::Entry::RWPage(page) => {
                let page: CowPage<P> = page
                    .into_inner()
                    .try_into()
                    .map_err(|x| arca::Entry::RWPage(arca::Page::from_inner(x)))?;
                match page {
                    CowPage::Unique(page) => AugmentedUnmappedPage::UniquePage(page),
                    CowPage::Shared(page) => AugmentedUnmappedPage::CopyOnWrite(page),
                }
            }
            arca::Entry::ROTable(table) => AugmentedUnmappedPage::SharedTable({
                let table: CowPage<AugmentedPageTable<T>> = table
                    .into_inner()
                    .try_into()
                    .map_err(|x| arca::Entry::ROTable(arca::Table::from_inner(x)))?;
                table.shared()
            }),
            arca::Entry::RWTable(table) => {
                let table: CowPage<AugmentedPageTable<T>> = table
                    .into_inner()
                    .try_into()
                    .map_err(|x| arca::Entry::RWTable(arca::Table::from_inner(x)))?;
                match table {
                    CowPage::Unique(table) => AugmentedUnmappedPage::UniqueTable(table),
                    CowPage::Shared(table) => AugmentedUnmappedPage::CopyOnWriteTable(table),
                }
            }
        })
    }
}

impl From<CowPage<TableImpossible>> for Table {
    fn from(_: CowPage<TableImpossible>) -> Self {
        unreachable!()
    }
}

impl From<CowPage<Table2MB>> for Table {
    fn from(value: CowPage<Table2MB>) -> Self {
        Table::Table2MB(value)
    }
}

impl From<CowPage<Table1GB>> for Table {
    fn from(value: CowPage<Table1GB>) -> Self {
        Table::Table1GB(value)
    }
}

impl From<CowPage<Table512GB>> for Table {
    fn from(value: CowPage<Table512GB>) -> Self {
        Table::Table512GB(value)
    }
}

impl TryFrom<Table> for CowPage<TableImpossible> {
    type Error = Table;

    fn try_from(_: Table) -> Result<Self, Self::Error> {
        unreachable!();
    }
}

impl TryFrom<Table> for CowPage<Table2MB> {
    type Error = Table;

    fn try_from(value: Table) -> Result<Self, Self::Error> {
        match value {
            Table::Table2MB(page) => Ok(page),
            _ => Err(value),
        }
    }
}

impl TryFrom<Table> for CowPage<Table1GB> {
    type Error = Table;

    fn try_from(value: Table) -> Result<Self, Self::Error> {
        match value {
            Table::Table1GB(page) => Ok(page),
            _ => Err(value),
        }
    }
}

impl TryFrom<Table> for CowPage<Table512GB> {
    type Error = Table;

    fn try_from(value: Table) -> Result<Self, Self::Error> {
        match value {
            Table::Table512GB(page) => Ok(page),
            _ => Err(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_nested_mappings() {
        let mut table = arca::Table::<Runtime>::new(1 << 39);
        for (address, value) in [(0x3ff000, 7), (0x400000, 9)] {
            let mut page = arca::Page::<Runtime>::new(4096);
            assert_eq!(page.write(0, &[value; 4096]), 4096);
            assert!(table.map(address, Entry::RWPage(page)).is_ok());
        }
        let mut bytes = [0; 64];
        assert_eq!(table.inner().read(0x3fffe0, &mut bytes), 64);
        assert_eq!(&bytes[..32], &[7; 32]);
        assert_eq!(&bytes[32..], &[9; 32]);
        assert_eq!(table.inner().read(0x400fe0, &mut bytes), 32);
        assert_eq!(table.inner().read(0x401000, &mut bytes), 0);
        assert_eq!(table.inner().read(1 << 39, &mut bytes), 0);
        table = arca::Table::from_inner(table.into_inner().shared());
        assert_eq!(table.inner().read(0x3fffe0, &mut bytes), 64);
        assert_eq!(&bytes[..32], &[7; 32]);
        assert_eq!(&bytes[32..], &[9; 32]);
    }

    /// Verifies table size selection at tier boundaries (2MB, 1GB).
    #[test]
    fn test_size_tiers() {
        let small = Table::new(1);
        assert_eq!(small.size(), 1 << 21);

        let large = Table::new((1 << 21) + 1);
        assert_eq!(large.size(), 1 << 30);
    }

    /// Ensures empty table slots return the correct default Null entry.
    #[test]
    fn test_get_returns_default_null() {
        let table = Table::new(1);
        let entry = table.get(10);
        assert_eq!(entry, arca::Entry::Null(1 << 12));
    }

    /// Verifies set replaces the default entry and get retrieves it back.
    #[test]
    fn test_set_and_get_roundtrip() {
        let mut table = Table::new(1);
        let entry = arca::Entry::RWPage(arca::Page::from_inner(Page::new(1)));
        let old = table.set(0, entry.clone()).unwrap();
        assert_eq!(old, arca::Entry::Null(1 << 12));
        assert_eq!(table.get(0), entry);
    }
}
