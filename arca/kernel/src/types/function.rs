pub mod syscall;

use core::ops::ControlFlow;

use alloc::collections::vec_deque::VecDeque;

use super::arca::Arca;
use crate::{
    cpu::ExitReason,
    prelude::*,
    types::{
        function::syscall::{Action, handle_syscall},
        internal,
    },
    xstate::XState,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Function {
    data: Box<FunctionData>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FunctionData {
    defn: Definition,
    args: VecDeque<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Definition {
    Symbolic(Value),
    Arcane(Arca),
}

#[derive(Debug)]
enum ForceError {
    Exhausted,
    AwaitMemory(Function, usize),
}

impl Function {
    pub fn definition(&self) -> &Definition {
        &self.data.defn
    }

    pub fn arguments(&self) -> impl Iterator<Item = &Value> {
        self.data.args.iter()
    }

    pub(crate) fn visit_page_allocations(
        extra: &[Value],
        visit: &mut dyn FnMut(usize, usize) -> bool,
    ) {
        let mut pending: Vec<_> = extra.iter().collect();
        while let Some(value) = pending.pop() {
            match value {
                Value::Page(page) => {
                    let address = page.inner().as_ptr();
                    if crate::vm::ka2pa(address) != SharedPage::zero_address() {
                        visit(address as usize, page.len());
                    }
                }
                Value::Table(table) => table.inner().visit_allocations(visit),
                Value::Tuple(tuple) => pending.extend(tuple.inner().iter()),
                Value::Function(function) => {
                    function.inner().visit_frame_pages(visit, &mut pending)
                }
                Value::Null(_) | Value::Word(_) | Value::Blob(_) => {}
            }
        }
    }

    fn visit_frame_pages<'a>(
        &'a self,
        visit: &mut dyn FnMut(usize, usize) -> bool,
        pending: &mut Vec<&'a Value>,
    ) {
        match self.definition() {
            Definition::Arcane(arca) => {
                arca.mappings().inner().visit_allocations(visit);
                pending.extend(arca.descriptors().iter());
            }
            Definition::Symbolic(value) => pending.push(value),
        }
        pending.extend(self.arguments());
    }

    pub fn force_with_memory(
        self,
        memory: &mut crate::memory::Budget,
    ) -> Result<Value, crate::memory::Exhausted> {
        if !crate::memory::ACCOUNTING_ENABLED {
            return Ok(self.force_on(&mut CPU.borrow_mut()));
        }
        let mut function = self;
        loop {
            let result = function.force_on_with_memory(&mut CPU.borrow_mut(), Some(memory));
            match result {
                Ok(value) => return Ok(value),
                Err(ForceError::Exhausted) => return Err(crate::memory::Exhausted),
                Err(ForceError::AwaitMemory(resume, bytes)) => {
                    memory.charge(bytes)?;
                    function = resume;
                }
            }
        }
    }

    pub fn new(value: Value) -> Option<Self> {
        let Value::Tuple(mut x) = value else {
            return None;
        };
        let Value::Blob(tag) = x.take(0) else {
            return None;
        };
        let arca = &*tag == b"Arcane";
        let symbolic = &*tag == b"Symbolic";
        let data = x.take(1);
        let args = if x.len() < 3 {
            Tuple::new(0)
        } else {
            let Value::Tuple(args) = x.take(2) else {
                return None;
            };
            args
        };
        let args = args.into_inner();
        let args = VecDeque::from(args.into_inner().into_vec());
        let value = if arca {
            let data: Tuple = data.try_into().ok()?;
            if data.len() < 3 {
                return None;
            }
            let registers: Tuple = data.get(0).try_into().ok()?;
            let memory: Table = data.get(1).try_into().ok()?;
            let descriptors: Tuple = data.get(2).try_into().ok()?;
            let fsbase = if data.len() > 3 {
                let fsbase: Word = data.get(3).try_into().ok()?;
                let fsbase = fsbase.read();
                if !matches!((fsbase as i64) >> 47, 0 | -1) {
                    return None;
                }
                fsbase
            } else {
                0
            };
            let gsbase = if data.len() > 5 {
                let gsbase: Word = data.get(5).try_into().ok()?;
                let gsbase = gsbase.read();
                if !matches!((gsbase as i64) >> 47, 0 | -1) {
                    return None;
                }
                gsbase
            } else {
                0
            };
            let xstate = if data.len() > 4 {
                match data.get(4) {
                    Value::Null(_) => XState::default(),
                    Value::Blob(blob) => XState::from_bytes(blob.inner())?,
                    _ => return None,
                }
            } else {
                XState::default()
            };

            let registers = registers.into_inner();
            let mut register_file = RegisterFile::new();
            for (i, x) in registers
                .iter()
                .take(18)
                .enumerate()
                .filter(|(_, x)| x.datatype() != DataType::Null)
            {
                let Value::Word(w) = *x else {
                    return None;
                };
                register_file[i] = w.read();
            }
            let registers = CompleteRegisterFile {
                registers: register_file,
                fsbase,
                gsbase,
                xstate,
            };
            let arca = Arca::new_with(registers, memory, descriptors);
            Function::arcane_with_args(arca, args)
        } else if symbolic {
            Function::symbolic_with_args(data, args)
        } else {
            return None;
        };
        Some(value)
    }

    pub fn into_symbolic(self) -> Option<(Value, VecDeque<Value>)> {
        match self.data.defn {
            Definition::Symbolic(symbol) => Some((symbol, self.data.args)),
            Definition::Arcane(_) => None,
        }
    }

    pub fn read(self) -> Value {
        let args = Vec::from_iter(self.data.args);
        let args = Tuple::from_inner(internal::Tuple::new(args));
        match self.data.defn {
            Definition::Symbolic(value) => {
                Value::Tuple(Tuple::from((Blob::from("Symbolic"), value, args)))
            }
            Definition::Arcane(arca) => Value::Tuple(Tuple::from((
                Blob::from("Arcane"),
                Tuple::from({
                    let (registers, t, d) = arca.read();
                    let mut rr = Tuple::new(18);
                    for i in 0..18 {
                        rr.set(i, Value::Word(Word::new(registers.registers[i])));
                    }
                    let mut state = Tuple::new(6);
                    state.set(0, rr);
                    state.set(1, t);
                    state.set(2, d);
                    state.set(3, Word::new(registers.fsbase));
                    state.set(4, Blob::new(registers.xstate.as_bytes()));
                    state.set(5, Word::new(registers.gsbase));
                    state
                }),
                args,
            ))),
        }
    }

    pub fn arcane_with_args(arca: Arca, args: VecDeque<Value>) -> Self {
        Self {
            data: Box::new(FunctionData {
                defn: Definition::Arcane(arca),
                args,
            }),
        }
    }

    pub fn symbolic_with_args(symbol: impl Into<Value>, args: VecDeque<Value>) -> Self {
        Self {
            data: Box::new(FunctionData {
                defn: Definition::Symbolic(symbol.into()),
                args,
            }),
        }
    }

    pub fn apply(&mut self, arg: impl Into<Value>) {
        self.data.args.push_back(arg.into());
    }

    pub fn force(self) -> Value {
        let mut cpu = CPU.borrow_mut();
        self.force_on(&mut cpu)
    }

    pub fn force_on(self, cpu: &mut Cpu) -> Value {
        self.force_on_with_memory(cpu, None).unwrap()
    }

    fn force_on_with_memory(
        mut self,
        cpu: &mut Cpu,
        mut memory: Option<&mut crate::memory::Budget>,
    ) -> Result<Value, ForceError> {
        Ok(match self.data.defn {
            Definition::Symbolic(_) => Value::Function(arca::Function::from_inner(self)),
            Definition::Arcane(arca) => {
                let mut arca = arca.load(cpu);

                loop {
                    let result = arca.run();
                    match result {
                        ExitReason::SystemCall => {}
                        ExitReason::Interrupted(x) => {
                            if x == 0x20 {
                                continue;
                            }
                            panic!("exited with interrupt: {x:?}");
                        }
                        x => {
                            log::error!(
                                "exited with exception: {x:x?} @ rip={:#x}",
                                arca.registers()[Register::RIP]
                            );
                            drop(arca.unload());
                            return Ok(Value::Function(arca::Function::from_inner(
                                Function::symbolic_with_args(
                                    "",
                                    vec![Value::Blob(Blob::from("exception")), Value::from(x)]
                                        .into(),
                                ),
                            )));
                        }
                    }
                    let number = arca.registers()[Register::RAX];
                    if number as u32 == arcane::__NR_memory_adjust {
                        let adjustment = arca.registers()[Register::RDI] as i64;
                        let Some(memory) = &mut memory else {
                            arca.registers_mut()[Register::RAX] = 0;
                            continue;
                        };
                        if adjustment >= 0 {
                            let bytes = adjustment as usize;
                            if memory.try_charge(bytes).is_err() {
                                if memory.waits_for_unreserved() {
                                    arca.registers_mut()[Register::RAX] = 0;
                                    let resume =
                                        Function::arcane_with_args(arca.unload(), self.data.args);
                                    return Err(ForceError::AwaitMemory(resume, bytes));
                                }
                                drop(arca.unload());
                                return Err(ForceError::Exhausted);
                            }
                        } else if adjustment.unsigned_abs() <= memory.used() as u64 {
                            memory.release(adjustment.unsigned_abs() as usize);
                        } else {
                            arca.registers_mut()[Register::RAX] =
                                -(arcane::__ERR_bad_argument as i64) as u64;
                            continue;
                        }
                        arca.registers_mut()[Register::RAX] = 0;
                        continue;
                    }
                    let action = handle_syscall(&mut arca, &mut self.data.args);
                    match action {
                        ControlFlow::Continue(()) => {}
                        ControlFlow::Break(Action::Return(value)) => {
                            drop(arca.unload());
                            return Ok(value);
                        }
                        ControlFlow::Break(Action::Suspend) => {
                            return Ok(Value::Function(arca::Function::from_inner(
                                Function::arcane_with_args(arca.unload(), self.data.args),
                            )));
                        }
                        ControlFlow::Break(Action::Call(function)) => {
                            let continuation = arca::Function::from_inner(
                                Function::arcane_with_args(arca.unload(), VecDeque::new()),
                            );
                            return Ok(function.apply(continuation).into());
                        }
                        ControlFlow::Break(Action::Capture) => {
                            let (mut original, cpu) = arca.unload_with_cpu();
                            original.share_page_tables();
                            let mut snapshot = original.clone();
                            snapshot.registers_mut()[Register::RAX] =
                                -(arcane::__ERR_interrupted as i64) as u64;
                            let continuation = arca::Function::from_inner(
                                Function::arcane_with_args(snapshot, VecDeque::new()),
                            );
                            let result = original.descriptors_mut().insert(continuation.into());
                            original.registers_mut()[Register::RAX] = result as u64;
                            arca = original.load(cpu);
                        }
                    }
                }
            }
        })
    }

    pub fn is_arcane(&self) -> bool {
        matches!(self.data.defn, Definition::Arcane(_))
    }

    pub fn arca_mut(&mut self) -> Option<&mut Arca> {
        match &mut self.data.defn {
            Definition::Symbolic(_) => None,
            Definition::Arcane(arca) => Some(arca),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies symbolic function parsing and read round-trip.
    #[test]
    fn test_symbolic_parse_and_read() {
        let args = Tuple::from((1u64, "two"));
        let value = Value::Tuple(Tuple::from((
            Blob::from("Symbolic"),
            Value::Word(Word::new(5)),
            Value::Tuple(args),
        )));
        let func = Function::new(value.clone()).expect("symbolic parse failed");
        assert!(!func.is_arcane());
        assert_eq!(func.read(), value);
    }

    /// Ensures unrecognized function tags are rejected.
    #[test]
    fn test_invalid_tag_rejected() {
        let value = Value::Tuple(Tuple::from((Blob::from("Other"), Value::Null(Null::new()))));
        assert!(Function::new(value).is_none());
    }

    /// Preserves process state and rejects definitions that would fault on restore.
    #[test]
    fn test_arcane_state_roundtrip_and_validation() {
        let definition = Function::arcane_with_args(Arca::new(), VecDeque::new()).read();
        let function = Function::new(definition.clone()).unwrap();
        let Value::Tuple(actual) = function.read() else {
            unreachable!()
        };
        let Value::Tuple(expected) = definition.clone() else {
            unreachable!()
        };
        let actual: Tuple = actual.get(1).try_into().unwrap();
        let expected: Tuple = expected.get(1).try_into().unwrap();
        assert_eq!(actual.get(3), expected.get(3));
        assert_eq!(actual.get(4), expected.get(4));
        assert_eq!(actual.get(5), expected.get(5));

        for (field, base) in [
            (3, 0x12345678),
            (3, 0x800000000000),
            (5, 0x76543210),
            (5, 0x800000000000),
        ] {
            let Value::Tuple(mut definition) = definition.clone() else {
                unreachable!()
            };
            let mut data: Tuple = definition.take(1).try_into().unwrap();
            data.set(field, Word::new(base));
            definition.set(1, data);
            let definition = Value::Tuple(definition);
            let function = Function::new(definition.clone());
            if base < 0x800000000000 {
                let Value::Tuple(definition) = function.unwrap().read() else {
                    unreachable!()
                };
                let data: Tuple = definition.get(1).try_into().unwrap();
                let saved: Word = data.get(field).try_into().unwrap();
                assert_eq!(saved.read(), base);
            } else {
                assert!(function.is_none());
            }
        }

        for (offset, value) in [(27, 1), (512, 8), (520, 1), (528, 1), (575, 1)] {
            let Value::Tuple(mut definition) = definition.clone() else {
                unreachable!()
            };
            let mut data: Tuple = definition.take(1).try_into().unwrap();
            let state: Blob = data.get(4).try_into().unwrap();
            let mut bytes = state.inner().to_vec();
            bytes[offset] = value;
            data.set(4, Blob::new(bytes));
            definition.set(1, data);
            assert!(Function::new(definition.into()).is_none());
        }
        for len in [0, 831, 833] {
            let Value::Tuple(mut definition) = definition.clone() else {
                unreachable!()
            };
            let mut data: Tuple = definition.take(1).try_into().unwrap();
            data.set(4, Blob::new(vec![0; len]));
            definition.set(1, data);
            assert!(Function::new(definition.into()).is_none());
        }
    }

    /// Verifies arcane function parsing accepts a valid register/memory layout.
    #[test]
    fn test_arcane_parse_valid_layout() {
        let mut registers = Tuple::new(18);
        for i in 0..18 {
            registers.set(i, Value::Null(Null::new()));
        }
        let mut data = Tuple::new(3);
        data.set(0, Value::Tuple(registers));
        data.set(1, Value::Table(Table::new(1)));
        data.set(2, Value::Tuple(Tuple::new(0)));

        let value = Value::Tuple(Tuple::from((
            Blob::from("Arcane"),
            Value::Tuple(data),
            Value::Tuple(Tuple::new(0)),
        )));
        let func = Function::new(value).expect("arcane parse failed");
        assert!(func.is_arcane());
    }
}
