# Fix Coupons

A "coupon" in Fix is a representation of a computational fact proven by the Fix
implementation. Concretely, it is a two-field tag:

```
coupon = tag [author, &claim]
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

## Fix Modulo Theories

In order to represent weaker notions of equivalence, Fix support quotienting
coupons against specific theories of equivalence.  These theories are Fix
procedures which produce their own coupons (with themselves as the author).  An
equivalence coupon of this form should be interpreted as a statement that two
values are in the same equivalence class in the theory, not that they are truly
equivalent in pure Fix.

We extend the request format to include an optional fifth field:
```
request = [rule, lhs, rhs, witnesses, theory]
```

When given a request of this form, the coupon collector will accept `theory` as
an additional valid coupon author for witnesses---however, it will produce its
result coupon under the theory's name rather than the kernel's. As an
exception, the coupon collector *will not* reconstruct a tag based on modular
witnesses.

It is a scheduler's choice whether or not to invoke a theory to make use of
additional equivalence.  For example, a scheduler for `mapreduce` might take
advantage of a reducer that is associative and/or commutative to execute a
different reduction tree than initially requested and still produce a valid
result.
