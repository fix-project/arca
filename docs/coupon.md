# Fix Coupons

A "coupon" in Fix is a representation of a computational fact proven by the Fix
implementation. Concretely, it is a two-field tag:

```
coupon = [author, &claim]
claim = [kind, x, y]
```

## Coupon Claims

Every fact claimed by a coupon is a binary relation.  "Kernel" coupons (those
trusted implicitly by Fix) use an empty tree as their `author` field.  There
are 6 coupon `kind`s:


| Code   | Claim kind |
|--------|------------|
| `0u64` | Equiv      |
| `1u64` | Eval       |
| `2u64` | Apply      |
| `3u64` | Force      |
| `4u64` | Think      |
| `6u64` | Select     |

Claim 5 is obsolete.

## Coupon Exchanges

The "coupon collector" is an LCF-style theorem prover that uses coupons as
theorem objects. It is implemented in WebAssembly, formally verified against
the Fix semantics in Rocq, and embedded in the Fix kernel.

It receives requests in the form:
```
[rule, lhs, rhs, witnesses...]
```
and, if the requested exchange is valid, produces coupons.

The rules are:


| Rule ID                   | Rule                                   |
|---------------------------|----------------------------------------|
| `0u64`                    | Congruence                             |
| `1u64`                    | ForceResultEq                          |
| `2u64`                    | Think                                  |
| `3u64`                    | ThinkToForce                           |
| `5u64`                    | Eval                                   |
| `7u64`                    | ForceToEncode                          |
| `8u64`, `24u64`           | EvalEq, ForceEq                        |
| `10u64`, `11u64`, `12u64` | Symmetry, Transitivity, Reflexivity    |
| `13u64`, `14u64`, `15u64` | ThunkEq, ThunkStrictEq, ThunkShallowEq |
| `20u64`                   | EvalResultEq                           |

Rules 9 and 19 are obsolete and rejected.
