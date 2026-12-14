use crate::handles::{self, Reference};
use arca::{Blob, Function, Value, Word};
use arcane::arca_build_step;
use core::mem::MaybeUninit;
use user::Runtime;

use crate::rt::SLOT_SIZE;

#[derive(Clone, Copy)]
pub enum Operation {
    Advise,
    CallCc,
    Capture,
    Coordinate,
    CreateTag,
    CreateTagUnchecked,
    Effect,
    Equals,
    Eval,
    GetBlob,
    GetCc,
    GetTree,
    GetTreeElement,
    GetTreeElements,
    IsPrivileged,
    IsTrustedTagger,
    Lift,
    ReadBlob,
    Return,
    ReturnCc,
    Trap,
    UnsoundHandleBytes,
}

impl Operation {
    const COUNT: usize = Self::UnsoundHandleBytes as usize + 1;

    fn name(self) -> &'static [u8] {
        match self {
            Self::Advise => b"advise",
            Self::CallCc => b"call_cc",
            Self::Capture => b"capture",
            Self::Coordinate => b"coordinate",
            Self::CreateTag => b"create_tag",
            Self::CreateTagUnchecked => b"create_tag_unchecked",
            Self::Effect => b"effect",
            Self::Equals => b"equals",
            Self::Eval => b"eval",
            Self::GetBlob => b"get_blob",
            Self::GetCc => b"get_cc",
            Self::GetTree => b"get_tree",
            Self::GetTreeElement => b"get_tree_element",
            Self::GetTreeElements => b"get_tree_elements",
            Self::IsPrivileged => b"is_privileged",
            Self::IsTrustedTagger => b"is_trusted_tagger",
            Self::Lift => b"lift",
            Self::ReadBlob => b"read_blob",
            Self::Return => b"return",
            Self::ReturnCc => b"return_cc",
            Self::Trap => b"trap",
            Self::UnsoundHandleBytes => b"unsound_handle_bytes",
        }
    }
}

static mut OPERATIONS: [Option<Function<Runtime>>; Operation::COUNT] =
    [const { None }; Operation::COUNT];

/// Bounds the largest request: a capture lists at most one attachment per memory.
const STEPS: usize = 512;
const REFERENCES: usize = crate::rt::NUM_MEMORIES + 8;

static mut STEP_BUFFER: [MaybeUninit<arca_build_step>; STEPS] =
    [const { MaybeUninit::uninit() }; STEPS];
static mut REFERENCE_BUFFER: [u64; REFERENCES] = [0; REFERENCES];
static mut BUILDING: bool = false;

fn step(op: u32, value: u64, size: u64) -> arca_build_step {
    arca_build_step {
        op: op as u64,
        value,
        size,
    }
}

/// A request being built in the shell's step buffer. Only one request exists at a time.
pub struct Request<'a> {
    steps: usize,
    references: usize,
    bytes: core::marker::PhantomData<&'a [u8]>,
}

/// The fields of a tuple argument being added to a request.
pub struct Fields<'r, 'a> {
    request: &'r mut Request<'a>,
    count: u64,
}

pub fn operation<'a>(operation: Operation) -> Request<'a> {
    let base = unsafe {
        (*(&raw mut OPERATIONS))[operation as usize]
            .get_or_insert_with(|| {
                let name = operation.name();
                let steps = [
                    step(arcane::ARCA_BUILD_BLOB, b"Symbolic".as_ptr() as u64, 8),
                    step(
                        arcane::ARCA_BUILD_BLOB,
                        name.as_ptr() as u64,
                        name.len() as u64,
                    ),
                    step(arcane::ARCA_BUILD_TUPLE, 0, 2),
                    step(arcane::ARCA_BUILD_FUNCTION, 0, 0),
                ];
                user::build(&steps).unwrap().try_into().unwrap()
            })
            .inner()
            .as_raw()
    };
    unsafe {
        assert!(!BUILDING, "nested shell request");
        BUILDING = true;
    }
    let mut request = Request {
        steps: 0,
        references: 0,
        bytes: core::marker::PhantomData,
    };
    request.push(step(arcane::ARCA_BUILD_CLONE, base as u64, 0));
    request
}

impl<'a> Request<'a> {
    fn push(&mut self, step: arca_build_step) {
        assert!(self.steps < STEPS, "shell request too large");
        unsafe { (*(&raw mut STEP_BUFFER))[self.steps].write(step) };
        self.steps += 1;
    }

    fn push_reference(&mut self, value: Reference) {
        assert!(
            self.references < REFERENCES,
            "too many references in a shell request"
        );
        let slot = unsafe { &raw mut REFERENCE_BUFFER[self.references] };
        unsafe { slot.write(handles::address(value) as u64) };
        self.references += 1;
        self.push(step(arcane::ARCA_BUILD_BLOB, slot as u64, 8));
    }

    fn push_value(&mut self, value: Value<Runtime>) {
        use arca::RawValue;
        let value = match value.into_inner() {
            RawValue::Null(x)
            | RawValue::Word(x)
            | RawValue::Blob(x)
            | RawValue::Tuple(x)
            | RawValue::Page(x)
            | RawValue::Table(x)
            | RawValue::Function(x) => x,
        };
        self.push(step(arcane::ARCA_BUILD_TAKE, value.into_raw() as u64, 0));
    }

    fn apply_last(mut self) -> Self {
        self.push(step(arcane::ARCA_BUILD_APPLY, 0, 0));
        self
    }

    pub fn word(mut self, value: u64) -> Self {
        self.push(step(arcane::ARCA_BUILD_WORD, value, 0));
        self.apply_last()
    }

    pub fn blob(self, bytes: &'a [u8]) -> Self {
        self.blob_at(bytes.as_ptr() as usize, bytes.len())
    }

    /// Applies a Blob copied from `length` bytes at `address`, which may be guest memory.
    pub fn blob_at(mut self, address: usize, length: usize) -> Self {
        self.push(step(arcane::ARCA_BUILD_BLOB, address as u64, length as u64));
        self.apply_last()
    }

    /// Applies a Blob holding the address of a handle cell.
    pub fn reference(mut self, value: Reference) -> Self {
        self.push_reference(value);
        self.apply_last()
    }

    pub fn apply(mut self, value: impl Into<Value<Runtime>>) -> Self {
        self.push_value(value.into());
        self.apply_last()
    }

    pub fn tuple(mut self, fields: impl FnOnce(&mut Fields<'_, 'a>)) -> Self {
        let mut tuple = Fields {
            request: &mut self,
            count: 0,
        };
        fields(&mut tuple);
        let count = tuple.count;
        self.push(step(arcane::ARCA_BUILD_TUPLE, 0, count));
        self.apply_last()
    }

    pub fn call_with_current_continuation(mut self) -> Value<Runtime> {
        self.push(step(arcane::ARCA_BUILD_CALL, 0, 0));
        unsafe {
            BUILDING = false;
            let steps = (&raw const STEP_BUFFER).cast::<arca_build_step>();
            assert!(arcane::arca_build(steps, self.steps) >= 0);
        }
        user::os::argument()
    }
}

impl<'a> Fields<'_, 'a> {
    pub fn word(&mut self, value: u64) {
        self.request.push(step(arcane::ARCA_BUILD_WORD, value, 0));
        self.count += 1;
    }

    pub fn reference(&mut self, value: Reference) {
        self.request.push_reference(value);
        self.count += 1;
    }

    pub fn value(&mut self, value: Value<Runtime>) {
        self.request.push_value(value);
        self.count += 1;
    }

    pub fn tuple(&mut self, fields: impl FnOnce(&mut Fields<'_, 'a>)) {
        let mut tuple = Fields {
            request: &mut *self.request,
            count: 0,
        };
        fields(&mut tuple);
        let count = tuple.count;
        self.request.push(step(arcane::ARCA_BUILD_TUPLE, 0, count));
        self.count += 1;
    }
}

pub fn receive(destination: Reference, function: Request<'_>) {
    let address = handles::address(destination);
    let result = function
        .word(address as u64)
        .call_with_current_continuation();
    drop(result);
}

pub fn read_reply(reply: Value<Runtime>) -> Reference {
    let blob = Blob::<Runtime>::try_from(reply).expect("expected a local handle");
    let mut bytes = [0; 8];
    assert_eq!(blob.len(), bytes.len());
    assert_eq!(blob.read(0, &mut bytes), bytes.len());
    u64::from_le_bytes(bytes) as usize as Reference
}

pub fn transfer(destination: Reference, name: Operation, value: Reference) {
    let _working = crate::memory::Working::new(fixhandle::accounting::WORKING);
    crate::locals::lift(&[value]);
    let result = operation(name)
        .reference(value)
        .word(handles::address(destination) as u64)
        .call_with_current_continuation();
    capture(result);
}

pub fn get(destination: Reference) {
    let _working = crate::memory::Working::new(fixhandle::accounting::WORKING);
    let result = operation(Operation::GetCc)
        .word(handles::address(destination) as u64)
        .call_with_current_continuation();
    capture(result);
}

fn capture(result: Value<Runtime>) {
    let result = if matches!(result, Value::Null(_)) {
        crate::locals::lift_all();
        crate::shell::clear_privilege_cache();
        let arena_bytes = crate::descriptors::prepare_capture();
        operation(Operation::Capture)
            .word(crate::memory::snapshot() as u64)
            .word(arena_bytes as u64)
            .tuple(attachments)
            .call_with_current_continuation()
    } else {
        result
    };
    drop(result);
}

/// `key` and `payload` are address and length pairs.
pub fn advise(value: Reference, key: (usize, usize), payload: (usize, usize)) {
    crate::locals::lift(&[value]);
    operation(Operation::Advise)
        .reference(value)
        .blob_at(key.0, key.1)
        .blob_at(payload.0, payload.1)
        .call_with_current_continuation();
}

/// `name` and `arguments` are address and length pairs. `arguments` holds
/// little-endian descriptor indices.
pub fn coordinate(destination: Reference, name: (usize, usize), arguments: (usize, usize)) -> u64 {
    crate::locals::lift_all();
    let changes = crate::descriptors::take_changes();
    let reply = operation(Operation::Coordinate)
        .blob(changes)
        .blob_at(name.0, name.1)
        .blob_at(arguments.0, arguments.1)
        .word(handles::address(destination) as u64)
        .call_with_current_continuation();
    let reply: Word<Runtime> = reply.try_into().expect("coordination returned no status");
    reply.read()
}

pub fn trap(code: u32) -> ! {
    operation(Operation::Trap)
        .word(u64::from(code))
        .call_with_current_continuation();
    panic!("resumed a trapped invocation")
}

pub fn finish(value: Reference) -> ! {
    crate::locals::lift(&[value]);
    operation(Operation::Return)
        .reference(value)
        .call_with_current_continuation();
    panic!("resumed a completed invocation")
}

fn attachments(entries: &mut Fields<'_, '_>) {
    unsafe {
        for index in 0..crate::rt::MEMORY_IDX {
            if crate::rt::MEMORY_ATTACHED[index] {
                let handle = crate::descriptors::address(crate::rt::MEMORY_HANDLES[index].unwrap());
                let size = (*crate::rt::MEMORIES[index]).size;
                entries.tuple(|entry| {
                    entry.word((index * SLOT_SIZE) as u64);
                    entry.reference(handle);
                    entry.word(size);
                    entry.word(0);
                    entry.word(0);
                });
            }
        }
    }
}
