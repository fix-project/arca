use crate::kthread::KCondvar;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
#[cfg(not(feature = "no_memory_accounting"))]
use common::buddy::DeallocationObserver;
use common::{
    buddy::BuddyAllocator,
    util::{
        initcell::OnceLock,
        spinlock::{SpinLock, SpinLockGuard},
    },
};
use core::sync::atomic::{AtomicU64, Ordering};
use hashbrown::HashMap;
use serde::{Deserialize, Serialize};

pub mod accounting;

pub const ACCOUNTING_ENABLED: bool = !cfg!(feature = "no_memory_accounting");

struct Manager {
    accounting: Option<accounting::Accounting>,
    reservations: usize,
    smallest_waiter: Option<usize>,
}

impl Manager {
    fn accounting(&mut self) -> &mut accounting::Accounting {
        if self.accounting.is_none() {
            #[cfg(not(feature = "no_memory_accounting"))]
            {
                RETAINED_PAGES.get_or_init(|| {
                    let pages = BuddyAllocator
                        .len()
                        .div_ceil(BuddyAllocator::MIN_ALLOCATION);
                    let map = unsafe {
                        Box::<[AtomicU64]>::new_zeroed_slice(pages.div_ceil(u64::BITS as usize))
                            .assume_init()
                    };
                    BuddyAllocator::observe_deallocations(DeallocationObserver {
                        before: forget_page,
                        after: release_page,
                    });
                    map
                });
            }
            let total = BuddyAllocator.total_size();
            #[cfg(not(feature = "no_memory_accounting"))]
            let used = BuddyAllocator.used_size();
            #[cfg(feature = "no_memory_accounting")]
            let used = total - BuddyAllocator.available_size();
            self.accounting = Some(accounting::Accounting::new(total, used));
            self.publish_counters();
        }
        self.accounting.as_mut().unwrap()
    }

    fn capacity(&self) -> (usize, usize) {
        self.accounting.as_ref().map_or_else(
            || (0, BuddyAllocator.used_size()),
            |accounting| (accounting.reserved(), accounting.unreserved.used),
        )
    }

    fn publish_counters(&self) {
        if let Some(counters) = crate::host::os::evaluation_counters() {
            let (reserved, unreserved_used) = self.capacity();
            counters.set_capacity(reserved as u64, unreserved_used as u64);
        }
    }
}

static MANAGER: SpinLock<Manager> = SpinLock::new(Manager {
    accounting: None,
    reservations: 0,
    smallest_waiter: None,
});
static CHANGED: KCondvar = KCondvar::new();
static RETAINED_PAGES: OnceLock<Box<[AtomicU64]>> = OnceLock::new();

fn page_bit(address: usize) -> Option<(&'static AtomicU64, u64)> {
    let page = address.checked_sub(BuddyAllocator.base() as usize)?;
    if !page.is_multiple_of(BuddyAllocator::MIN_ALLOCATION) {
        return None;
    }
    let page = page / BuddyAllocator::MIN_ALLOCATION;
    let width = u64::BITS as usize;
    let word = RETAINED_PAGES.get()?.get(page / width)?;
    Some((word, 1 << (page % width)))
}

#[cfg(not(feature = "no_memory_accounting"))]
fn forget_page(address: *mut u8) -> bool {
    page_bit(address as usize).is_some_and(|(word, bit)| {
        word.load(Ordering::Relaxed) & bit != 0 && word.fetch_and(!bit, Ordering::AcqRel) & bit != 0
    })
}

#[cfg(not(feature = "no_memory_accounting"))]
fn release_page(bytes: usize) {
    let mut manager = MANAGER.lock();
    manager.accounting().release_unreserved(bytes);
    wake_admissions(manager);
}

fn retain_backing(values: &[crate::prelude::Value], credit: &mut FreeMemory) -> bool {
    let mut pages = HashMap::new();
    crate::types::internal::Function::visit_page_allocations(values, &mut |address, size| {
        pages.insert(address, size).is_none()
    });
    if RETAINED_PAGES.get().is_none() {
        MANAGER.lock().accounting();
    }
    let mut pending: Vec<_> = pages
        .into_iter()
        .filter_map(|(address, size)| {
            let (word, bit) = page_bit(address).expect("retained allocation outside Buddy");
            (word.load(Ordering::Acquire) & bit == 0).then_some((word, bit, size))
        })
        .collect();
    if pending.is_empty() {
        return true;
    }

    let _manager = MANAGER.lock();
    let mut bytes = 0;
    // The borrowed objects keep candidate allocations live across both checks.
    pending.retain(|&(word, bit, size)| {
        if word.load(Ordering::Relaxed) & bit != 0 {
            return false;
        }
        bytes += size;
        true
    });
    let Some(unused) = credit.0.checked_sub(bytes) else {
        return false;
    };
    credit.0 = unused;
    for &(word, bit, _) in &pending {
        assert_eq!(word.fetch_or(bit, Ordering::Release) & bit, 0);
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionError {
    pub required: usize,
    pub available: usize,
}

pub struct Admission {
    reserved: bool,
    usage: SpinLock<accounting::Usage>,
}

impl core::fmt::Debug for Admission {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Admission")
            .field("reserved", &self.reserved)
            .finish_non_exhaustive()
    }
}

impl From<accounting::Unavailable> for AdmissionError {
    fn from(error: accounting::Unavailable) -> Self {
        Self {
            required: error.required,
            available: error.available,
        }
    }
}

pub fn available() -> usize {
    MANAGER.lock().accounting().unreserved.unused
}

pub fn publish_counters() {
    MANAGER.lock().publish_counters();
}

pub fn admission_usage() -> (u64, u64, u64) {
    let manager = MANAGER.lock();
    let (reserved, unreserved_used) = manager.capacity();
    let used = crate::host::os::evaluation_counters()
        .map_or(0, |counters| counters.reserved_used.load(Ordering::Relaxed));
    (reserved as u64, used, unreserved_used as u64)
}

pub fn wait_until_available(required: usize) -> Result<(), AdmissionError> {
    let mut manager = MANAGER.lock();
    loop {
        let available = manager.accounting().unreserved.unused;
        if required <= available {
            return Ok(());
        }
        if manager.reservations == 0 || required > BuddyAllocator.total_size() {
            return Err(AdmissionError {
                required,
                available,
            });
        }
        manager.smallest_waiter = Some(
            manager
                .smallest_waiter
                .map_or(required, |waiting| waiting.min(required)),
        );
        manager = CHANGED.wait_spin(&MANAGER, manager);
    }
}

fn wake_admissions(mut manager: SpinLockGuard<'_, Manager>) {
    manager.publish_counters();
    if let Some(required) = manager.smallest_waiter
        && (manager.reservations == 0 || manager.accounting().unreserved.unused >= required)
    {
        manager.smallest_waiter = None;
        drop(manager);
        CHANGED.notify_all();
    }
}

impl Admission {
    pub fn usage(&self) -> accounting::Usage {
        *self.usage.lock()
    }

    pub fn new(required: usize) -> Result<Self, AdmissionError> {
        Self::reserve(required, 0)
    }

    fn reserve(required: usize, retained: usize) -> Result<Self, AdmissionError> {
        let mut manager = MANAGER.lock();
        manager.accounting().reserve_retained(required, retained)?;
        manager.reservations += 1;
        let used = if ACCOUNTING_ENABLED {
            retained
        } else {
            required
        };
        if used != 0
            && let Some(counters) = crate::host::os::evaluation_counters()
        {
            counters
                .reserved_used
                .fetch_add(used as u64, Ordering::Relaxed);
        }
        manager.publish_counters();
        Ok(Self {
            reserved: true,
            usage: SpinLock::new(accounting::Usage {
                unused: required - used,
                used,
            }),
        })
    }

    pub fn unreserved() -> Self {
        Self {
            reserved: false,
            usage: SpinLock::new(accounting::Usage::default()),
        }
    }

    fn consume(&self, bytes: usize) -> Result<(), AdmissionError> {
        if bytes == 0 {
            return Ok(());
        }
        if self.reserved {
            let mut usage = self.usage.lock();
            usage.use_memory(bytes)?;
            if let Some(counters) = crate::host::os::evaluation_counters() {
                counters
                    .reserved_used
                    .fetch_add(bytes as u64, Ordering::Relaxed);
            }
            return Ok(());
        }
        let mut manager = MANAGER.lock();
        manager.accounting().use_unreserved(bytes)?;
        self.usage.lock().used += bytes;
        manager.publish_counters();
        Ok(())
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if self.reserved {
            let mut usage = self.usage.lock();
            usage.release(bytes);
            decrease_reserved_usage(bytes);
            return;
        }
        let mut manager = MANAGER.lock();
        self.usage.lock().used -= bytes;
        manager.accounting().release_unreserved(bytes);
        wake_admissions(manager);
    }

    fn retain(&self, bytes: usize) -> FreeMemory {
        if bytes == 0 {
            return FreeMemory(0);
        }
        if !self.reserved {
            let mut usage = self.usage.lock();
            usage.used = usage
                .used
                .checked_sub(bytes)
                .expect("unbalanced retained memory");
            return FreeMemory(bytes);
        }
        let mut manager = MANAGER.lock();
        let mut usage = self.usage.lock();
        manager.accounting().unreserve_used(&mut usage, bytes);
        decrease_reserved_usage(bytes);
        manager.publish_counters();
        FreeMemory(bytes)
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let usage = *self.usage.lock();
        if !self.reserved && usage.used == 0 {
            return;
        }
        let mut manager = MANAGER.lock();
        let changed = if self.reserved {
            decrease_reserved_usage(usage.used);
            let mut remaining = usage;
            remaining.release(usage.used);
            manager.accounting().unreserve(remaining);
            manager.reservations -= 1;
            manager.reservations == 0 || usage.unused != 0 || usage.used != 0
        } else {
            manager.accounting().release_unreserved(usage.used);
            true
        };
        if changed {
            wake_admissions(manager);
        }
    }
}

#[derive(Debug, Default)]
pub struct FreeMemory(usize);

impl FreeMemory {
    #[inline]
    pub fn new(bytes: usize) -> Result<Self, AdmissionError> {
        if !ACCOUNTING_ENABLED {
            return Ok(Self(0));
        }
        let mut manager = MANAGER.lock();
        manager
            .accounting()
            .use_unreserved(bytes)
            .map_err(AdmissionError::from)?;
        manager.publish_counters();
        Ok(Self(bytes))
    }

    #[inline]
    pub fn split(&mut self, bytes: usize) -> Self {
        if !ACCOUNTING_ENABLED {
            return Self(0);
        }
        self.0 = self.0.checked_sub(bytes).expect("memory credit exceeded");
        Self(bytes)
    }

    #[inline]
    pub fn transfer_backing(&mut self, value: &crate::prelude::Value) {
        if ACCOUNTING_ENABLED {
            assert!(
                self.try_transfer_backing(value),
                "insufficient backing credit"
            );
        }
    }

    pub fn try_transfer_backing(&mut self, value: &crate::prelude::Value) -> bool {
        !ACCOUNTING_ENABLED || retain_backing(core::slice::from_ref(value), self)
    }
}

fn decrease_reserved_usage(bytes: usize) {
    if bytes != 0
        && let Some(counters) = crate::host::os::evaluation_counters()
    {
        counters
            .reserved_used
            .fetch_sub(bytes as u64, Ordering::Relaxed);
    }
}

impl Drop for FreeMemory {
    #[inline]
    fn drop(&mut self) {
        if ACCOUNTING_ENABLED && self.0 > 0 {
            let mut manager = MANAGER.lock();
            manager.accounting().release_unreserved(self.0);
            wake_admissions(manager);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exhausted;

#[derive(Debug, Serialize, Deserialize)]
pub struct Budget {
    enforced: bool,
    limit: usize,
    used: usize,
    // Published objects remain part of this invocation’s usage, but outlive its frame.
    #[serde(skip)]
    retained: usize,
    #[serde(skip)]
    account: Option<Arc<Admission>>,
    #[serde(skip)]
    capacity_failure: Option<AdmissionError>,
}

impl Clone for Budget {
    fn clone(&self) -> Self {
        Self {
            enforced: self.enforced,
            limit: self.limit,
            used: self.used,
            retained: self.retained,
            account: None,
            capacity_failure: None,
        }
    }
}

impl Budget {
    pub fn new(limit: usize) -> Self {
        Self {
            enforced: true,
            limit,
            used: 0,
            retained: 0,
            account: None,
            capacity_failure: None,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }
    pub fn enforce(&mut self, enforced: bool) {
        self.enforced = enforced;
    }
    #[inline]
    pub fn attach(&mut self, account: &Arc<Admission>) -> Result<(), Exhausted> {
        if !ACCOUNTING_ENABLED {
            return Ok(());
        }
        assert!(self.account.is_none());
        while let Err(error) = account.consume(self.used) {
            if account.reserved {
                self.capacity_failure = Some(error);
                return Err(Exhausted);
            }
            if let Err(error) = wait_until_available(self.used) {
                self.capacity_failure = Some(error);
                return Err(Exhausted);
            }
        }
        self.account = Some(account.clone());
        Ok(())
    }

    #[inline]
    pub fn capacity_failure(&self) -> Option<AdmissionError> {
        if ACCOUNTING_ENABLED {
            self.capacity_failure
        } else {
            None
        }
    }

    #[inline]
    pub fn retain(&mut self, bytes: usize) -> Option<FreeMemory> {
        if !ACCOUNTING_ENABLED {
            return Some(FreeMemory(0));
        }
        let memory = self.account.as_ref()?.retain(bytes);
        self.retained += bytes;
        Some(memory)
    }

    pub fn resume_retained(
        &mut self,
        credit: &mut FreeMemory,
    ) -> Result<Arc<Admission>, AdmissionError> {
        if !ACCOUNTING_ENABLED {
            return Admission::new(self.limit).map(Arc::new);
        }
        assert!(self.account.is_none() && self.retained == 0);
        assert_eq!(self.used, credit.0);
        let account = Arc::new(Admission::reserve(self.limit, credit.0)?);
        credit.0 = 0;
        self.account = Some(account.clone());
        Ok(account)
    }

    #[inline]
    pub fn used(&self) -> usize {
        if ACCOUNTING_ENABLED { self.used } else { 0 }
    }

    #[inline]
    pub fn checkpoint(&self) -> Self {
        if !ACCOUNTING_ENABLED {
            return Self::new(self.limit);
        }
        let mut frame = self.clone();
        frame.used -= frame.retained;
        frame.retained = 0;
        frame
    }

    #[inline]
    pub fn charge(&mut self, bytes: usize) -> Result<(), Exhausted> {
        if !ACCOUNTING_ENABLED {
            return Ok(());
        }
        loop {
            match self.try_charge(bytes) {
                Err(Exhausted) if self.waits_for_unreserved() => {
                    if let Err(error) = wait_until_available(bytes) {
                        self.capacity_failure = Some(error);
                        return Err(Exhausted);
                    }
                }
                result => return result,
            }
        }
    }

    pub(crate) fn waits_for_unreserved(&self) -> bool {
        self.capacity_failure.is_some() && self.account.as_ref().is_some_and(|a| !a.reserved)
    }

    pub(crate) fn try_charge(&mut self, bytes: usize) -> Result<(), Exhausted> {
        self.capacity_failure = None;
        let used = self.used.checked_add(bytes).ok_or(Exhausted)?;
        if self.enforced && used > self.limit {
            log::trace!(
                "memory quota exceeded: used={} requested={bytes} limit={}",
                self.used,
                self.limit
            );
            return Err(Exhausted);
        }
        if let Some(account) = &self.account
            && let Err(error) = account.consume(bytes)
        {
            self.capacity_failure = Some(error);
            return Err(Exhausted);
        }
        self.used = used;
        Ok(())
    }

    #[inline]
    pub fn release(&mut self, bytes: usize) {
        if !ACCOUNTING_ENABLED {
            return;
        }
        self.used -= bytes;
        if let Some(account) = &self.account {
            account.release(bytes);
        }
    }

    pub fn set_limit(&mut self, limit: usize) -> Result<(), Exhausted> {
        if ACCOUNTING_ENABLED && self.enforced && self.used > limit {
            return Err(Exhausted);
        }
        self.limit = limit;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "no_memory_accounting"))]
    use core::sync::atomic::{AtomicBool, Ordering};

    #[cfg(feature = "no_memory_accounting")]
    #[test]
    fn no_memory_accounting_limits_reservations_and_ignores_usage() {
        let capacity = available();
        let permit = Arc::new(Admission::new(capacity).unwrap());
        assert_eq!(available(), 0);
        assert!(Admission::new(1).is_err());

        let mut memory = Budget::new(capacity);
        memory.attach(&permit).unwrap();
        memory.charge(usize::MAX).unwrap();
        assert_eq!(permit.usage().used, capacity);
        assert_eq!(available(), 0);
        drop(FreeMemory::new(usize::MAX).unwrap());

        drop(permit);
        let mut credit = memory.retain(capacity).unwrap();
        let mut frame = memory.checkpoint();
        let resumed = frame.resume_retained(&mut credit).unwrap();
        assert_eq!(available(), 0);
        drop(resumed);
        assert_eq!(available(), capacity);
    }

    #[cfg(not(feature = "no_memory_accounting"))]
    #[test]
    fn retained_frame_can_be_readmitted_without_a_second_charge() {
        let available = available();
        let limit = 16384;
        let mut running = Budget::new(limit);
        running
            .attach(&Arc::new(Admission::new(limit).unwrap()))
            .unwrap();
        running.charge(8192).unwrap();
        let mut frame = running.checkpoint();
        let mut credit = running.retain(frame.used()).unwrap();
        drop(running);

        assert_eq!(super::available(), available - 8192);
        let other = Admission::new(available - limit).unwrap();
        let resumed = frame.resume_retained(&mut credit).unwrap();
        assert_eq!(super::available(), 0);
        assert_eq!(resumed.usage().used, 8192);
        drop((credit, frame, resumed, other));
        assert_eq!(super::available(), available);
    }

    #[cfg(not(feature = "no_memory_accounting"))]
    #[test]
    fn admission_waits_for_a_release_that_makes_its_budget_available() {
        let budget = 8192;
        let reserved = Admission::new(available() - budget).unwrap();
        let last_page = Admission::new(4096).unwrap();
        let finished = Arc::new(AtomicBool::new(false));
        let waiter = finished.clone();
        crate::kthread::spawn(move || {
            let mut privileged = Budget::new(0);
            privileged.enforce(false);
            privileged
                .attach(&Arc::new(Admission::unreserved()))
                .unwrap();
            privileged.charge(budget).unwrap();
            waiter.store(true, Ordering::Release);
        });
        while MANAGER.lock().smallest_waiter != Some(budget) {
            crate::kthread::yield_now();
        }

        reserved.consume(4096).unwrap();
        reserved.release(4096);
        assert_eq!(MANAGER.lock().smallest_waiter, Some(budget));
        drop(FreeMemory::new(4096).unwrap());
        assert_eq!(MANAGER.lock().smallest_waiter, Some(budget));
        assert!(!finished.load(Ordering::Acquire));

        drop(last_page);
        while !finished.load(Ordering::Acquire) {
            crate::kthread::yield_now();
        }
    }
}
