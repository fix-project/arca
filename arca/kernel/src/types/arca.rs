use alloc::{
    collections::{BinaryHeap, vec_deque::VecDeque},
    vec::Vec,
};
use arcane::SyscallError;
use core::cmp::Reverse;

use crate::{cpu::ExitReason, prelude::*};

use super::Value;

use crate::types::internal;

#[derive(Debug)]
pub struct Arca {
    page_table: Table,
    register_file: Box<CompleteRegisterFile>,
    descriptors: Descriptors,
    residency: Option<(usize, u64)>,
    mappings_changed: bool,
}

impl PartialEq for Arca {
    fn eq(&self, other: &Self) -> bool {
        self.page_table == other.page_table
            && self.register_file == other.register_file
            && self.descriptors == other.descriptors
    }
}

impl Eq for Arca {}

impl Arca {
    pub fn new() -> Arca {
        let page_table = Table::from_inner(internal::Table::default());
        let register_file = Box::default();
        let descriptors = Descriptors::new();

        Arca {
            page_table,
            register_file,
            descriptors,
            residency: None,
            mappings_changed: false,
        }
    }

    pub fn new_with(
        register_file: impl Into<Box<CompleteRegisterFile>>,
        page_table: Table,
        descriptors: Tuple,
    ) -> Arca {
        let descriptors = Vec::from(descriptors.into_inner().into_inner()).into();

        Arca {
            page_table,
            register_file: register_file.into(),
            descriptors,
            residency: None,
            mappings_changed: false,
        }
    }

    pub fn load(self, cpu: &mut Cpu) -> LoadedArca<'_> {
        let resident = self.residency == Some(cpu.frame_stamp());
        cpu.activate_address_space(
            self.page_table.into_inner(),
            resident && !self.mappings_changed,
        );
        self.register_file.restore(resident);
        LoadedArca {
            register_file: self.register_file,
            descriptors: self.descriptors,
            cpu,
        }
    }

    pub fn registers(&self) -> &RegisterFile {
        &self.register_file.registers
    }

    pub fn registers_mut(&mut self) -> &mut RegisterFile {
        &mut self.register_file.registers
    }

    pub fn mappings(&self) -> &Table {
        &self.page_table
    }

    pub fn mappings_mut(&mut self) -> &mut Table {
        self.mappings_changed = true;
        &mut self.page_table
    }

    /// Writes into memory this Arca owns alone without changing its mappings. Returns the
    /// number of bytes written from the start of `bytes`.
    pub fn write_unique(&mut self, address: usize, bytes: &[u8]) -> usize {
        self.page_table.inner_mut().write_unique(address, bytes)
    }

    pub fn share_page_tables(&mut self) {
        self.mappings_mut().inner_mut().share_subtables();
    }

    pub fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    pub fn descriptors_mut(&mut self) -> &mut Descriptors {
        &mut self.descriptors
    }

    pub fn read(self) -> (CompleteRegisterFile, Table, Tuple) {
        (
            *self.register_file,
            self.page_table,
            Tuple::from_inner(internal::Tuple::new(Vec::from(self.descriptors))),
        )
    }
}

impl Clone for Arca {
    fn clone(&self) -> Self {
        Self {
            page_table: self.page_table.clone(),
            register_file: self.register_file.clone(),
            descriptors: self.descriptors.clone(),
            residency: None,
            mappings_changed: false,
        }
    }
}

impl Default for Arca {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct LoadedArca<'a> {
    register_file: Box<CompleteRegisterFile>,
    descriptors: Descriptors,
    cpu: &'a mut Cpu,
}

impl<'a> LoadedArca<'a> {
    pub fn run(&mut self) -> ExitReason {
        unsafe { self.cpu.run(&mut self.register_file.registers) }
    }

    pub fn single_step(&mut self) -> ExitReason {
        self.register_file.registers[Register::RFLAGS] |= 0x100;
        let result = self.run();
        self.register_file.registers[Register::RFLAGS] &= !0x100;
        result
    }

    pub fn single_step_with(&mut self, mut f: impl FnMut(&mut Self)) -> ExitReason {
        loop {
            let step = self.single_step();
            if step == ExitReason::Debug {
                f(self);
            } else {
                return step;
            }
        }
    }

    pub fn trace(&mut self) -> ExitReason {
        self.single_step_with(|this| {
            log::info!(
                "@{:#x} -> {:#x?}",
                this.register_file.registers[Register::RIP],
                this.register_file.registers
            );
        })
    }

    pub fn registers(&self) -> &RegisterFile {
        &self.register_file.registers
    }

    pub fn registers_mut(&mut self) -> &mut RegisterFile {
        &mut self.register_file.registers
    }

    pub fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    pub(crate) fn descriptors_and_cpu(&mut self) -> (&mut Descriptors, &mut Cpu) {
        (&mut self.descriptors, self.cpu)
    }

    pub(crate) fn cpu_mut(&mut self) -> &mut Cpu {
        self.cpu
    }

    pub fn descriptors_mut(&'_ mut self) -> DescriptorsProxy<'_, 'a> {
        DescriptorsProxy { arca: self }
    }

    pub fn unload(self) -> Arca {
        self.unload_with_cpu().0
    }

    pub fn unload_with_cpu(self) -> (Arca, &'a mut Cpu) {
        let mut register_file = self.register_file;
        register_file.save();
        let page_table = Table::from_inner(self.cpu.deactivate_address_space());

        (
            Arca {
                register_file,
                descriptors: self.descriptors,
                page_table,
                residency: Some(self.cpu.frame_stamp()),
                mappings_changed: false,
            },
            self.cpu,
        )
    }

    pub fn cpu(&'_ mut self) -> CpuProxy<'_, 'a> {
        CpuProxy { arca: self }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DescriptorError {
    AttemptToMutateNull,
    OutOfBounds,
}

#[derive(Clone, Debug)]
pub struct Descriptors {
    descriptors: Vec<Value>,
    /// Holds every empty slot after slot 0, assuming `get_mut` callers never empty a slot.
    empty: BinaryHeap<Reverse<usize>>,
}

impl PartialEq for Descriptors {
    fn eq(&self, other: &Self) -> bool {
        self.descriptors == other.descriptors
    }
}

impl Eq for Descriptors {}

pub type Result<T> = core::result::Result<T, DescriptorError>;

impl Descriptors {
    pub fn new() -> Descriptors {
        Descriptors::from(Vec::new())
    }

    pub fn get(&self, index: usize) -> Result<&Value> {
        self.descriptors
            .get(index)
            .ok_or(DescriptorError::OutOfBounds)
    }

    pub fn get_mut(&mut self, index: usize) -> Result<&mut Value> {
        if index == 0 {
            return Err(DescriptorError::AttemptToMutateNull);
        }
        self.descriptors
            .get_mut(index)
            .ok_or(DescriptorError::OutOfBounds)
    }

    pub fn take(&mut self, index: usize) -> Result<Value> {
        if index == 0 {
            return Ok(Value::default());
        }
        let value = core::mem::take(
            self.descriptors
                .get_mut(index)
                .ok_or(DescriptorError::OutOfBounds)?,
        );
        if value.datatype() != DataType::Null {
            self.empty.push(Reverse(index));
        }
        Ok(value)
    }

    pub fn insert(&mut self, value: Value) -> usize {
        if value.datatype() == DataType::Null {
            return 0;
        }
        match self.empty.pop() {
            Some(Reverse(i)) => {
                self.descriptors[i] = value;
                i
            }
            None => {
                self.descriptors.push(value);
                self.descriptors.len() - 1
            }
        }
    }

    pub fn iter(&'_ self) -> Iter<'_> {
        Iter { i: 0, d: self }
    }
}

pub struct Iter<'a> {
    i: usize,
    d: &'a Descriptors,
}

impl<'a> Iterator for Iter<'a> {
    type Item = &'a Value;

    fn next(&mut self) -> Option<Self::Item> {
        if self.i >= self.d.descriptors.len() {
            return None;
        }
        self.i += 1;
        Some(self.d.get(self.i - 1).unwrap())
    }
}

impl Default for Descriptors {
    fn default() -> Self {
        Self::new()
    }
}

impl From<Vec<Value>> for Descriptors {
    fn from(mut value: Vec<Value>) -> Self {
        if value.is_empty() {
            value.push(Default::default());
        } else {
            value[0] = Default::default();
        }
        let empty = (1..value.len())
            .filter(|&i| value[i].datatype() == DataType::Null)
            .map(Reverse)
            .collect();
        Descriptors {
            descriptors: value,
            empty,
        }
    }
}

impl From<Descriptors> for Vec<Value> {
    fn from(value: Descriptors) -> Self {
        value.descriptors
    }
}

impl From<Arca> for super::Function {
    fn from(value: Arca) -> super::Function {
        super::Function::from_inner(super::internal::Function::arcane_with_args(
            value,
            VecDeque::default(),
        ))
    }
}

pub struct DescriptorsProxy<'a, 'cpu> {
    arca: &'a mut LoadedArca<'cpu>,
}

impl<'a> DescriptorsProxy<'a, '_> {
    pub fn insert(self, value: Value) -> core::result::Result<usize, SyscallError> {
        Ok(self.arca.descriptors.insert(value))
    }

    pub fn take(self, index: usize) -> core::result::Result<Value, SyscallError> {
        let value = self.arca.descriptors.take(index)?;
        Ok(value)
    }

    pub fn get(self, index: usize) -> core::result::Result<&'a Value, DescriptorError> {
        self.arca.descriptors.get(index)
    }

    pub fn get_mut(self, index: usize) -> core::result::Result<&'a mut Value, DescriptorError> {
        self.arca.descriptors.get_mut(index)
    }
}

pub struct CpuProxy<'a, 'cpu> {
    arca: &'a mut LoadedArca<'cpu>,
}

impl<'a> CpuProxy<'a, '_> {
    pub fn map(
        &mut self,
        address: usize,
        entry: Entry,
    ) -> core::result::Result<Entry, SyscallError> {
        let old = self.arca.cpu.map(address, entry)?;
        Ok(old)
    }
}
