#![cfg_attr(not(feature = "std"), no_std)]
#![allow(stable_features, unused_features)]
#![feature(allocator_api)]
#![feature(clone_to_uninit)]
#![feature(allocator_ext)]
#![feature(new_range_api)]
#![feature(fn_traits)]
#![feature(slice_ptr_get)]
#![feature(sync_unsafe_cell)]
#![cfg_attr(feature = "std", feature(layout_for_ptr))]
#![feature(negative_impls)]
#![feature(ptr_metadata)]
#![cfg_attr(test, feature(test))]
#![feature(unboxed_closures)]
#![cfg_attr(feature = "thread_local_cache", feature(thread_local))]

// Allow procedural macros to use the same path inside and outside this crate.
extern crate self as common;

pub mod buddy;
pub mod buffer;
pub mod refcnt;
pub use buddy::BuddyAllocator;
pub mod arrayvec;
pub mod controlreg;
pub mod elfloader;
pub mod ipaddr;
pub mod pipe;
pub mod protocol;
pub mod sendable;
pub mod util;

#[cfg(feature = "std")]
pub mod progress;

#[cfg(feature = "std")]
pub mod mmap;

#[repr(C)]
#[derive(Debug)]
pub struct LogRecord {
    pub level: u8,
    pub target: (usize, usize),
    pub file: Option<(usize, usize)>,
    pub line: Option<u32>,
    pub module_path: Option<(usize, usize)>,
    pub message: (usize, usize),
}

#[repr(C)]
#[derive(Debug, Default)]
pub struct SymtabRecord {
    pub addr: usize,
    pub offset: usize,
    pub found: bool,
    pub file_buffer: (usize, usize),
    pub file_len: usize,
}

pub mod hypercall {
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

    pub const EXIT: u64 = 0;
    pub const LOG: u64 = 1;
    pub const SYMNAME: u64 = 2;
    pub const MEMSET: u64 = 3;
    pub const MEMCLR: u64 = 4;
    pub const TRACE: u64 = 5;
    pub const TRACE_ENABLED: u64 = 6;

    #[derive(Debug, Default)]
    pub struct TcpInfo {
        pub ip: u32,
        pub port: u16,
        pub id: AtomicU64,
        pub buf: usize,
        pub len: AtomicUsize,
        pub done: AtomicBool,
    }
}
