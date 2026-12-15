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
| `5u64` | Select     |


## Coupon Exchanges

The "coupon collector" is an LCF-style theorem prover that uses coupons as
theorem objects. It is implemented in WebAssembly, formally verified against
the Fix semantics in Rocq, and embedded in the Fix kernel.

It receives requests in the form:
```
request = [rule, lhs, rhs, witnesses]
witnesses = [witness...]
witness = [coupon, claim]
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
| `6u64`                    | ForceToEncode                          |
| `7u64`, `8u64`            | EvalEq, ForceEq                        |
| `9u64`, `10u64`, `11u64`  | Symmetry, Transitivity, Reflexivity    |
| `12u64`, `13u64`, `14u64` | ThunkEq, ThunkStrictEq, ThunkShallowEq |
| `15u64`                   | EvalResultEq                           |

