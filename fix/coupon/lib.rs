#![no_std]

pub const MAX_WITNESSES: usize = 1 << 20;

/// A batch exchange whose first operand names the theory.
pub const CHECK_EXCHANGE_IN_THEORY: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Exchange {
    Congruence = 0,
    ForceResultEq = 1,
    Think = 2,
    ThinkToForce = 3,
    Eval = 5,
    ForceToEncode = 6,
    EvalEq = 7,
    ForceEq = 8,
    Symmetry = 9,
    Transitivity = 10,
    Reflexivity = 11,
    ThunkEq = 12,
    ThunkStrictEq = 13,
    ThunkShallowEq = 14,
    EvalResultEq = 15,
}
