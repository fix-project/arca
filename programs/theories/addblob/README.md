# Evaluation modulo addition

`addblob-theory` compares the multisets of eight-byte Blobs in two nested
`addblob` expressions and issues one equivalence coupon when they match. It
recognizes the `addblob` executable installed with the example. The
`addblob-scheduler` scheduler tries to normalize addition trees by sorting and
balancing their operands. It uses congruence to lift equivalence through ordinary
trees and enclosing thunks and encodes. Hint evaluates the normalized input,
and the scheduler uses the equivalence to obtain an Eval coupon under the theory
for the original input.

```sh
bazel run //programs/theories/addblob:install
fix -l sum --config scheduler=addblob-scheduler --config theory=addblob-theory eval \
  '*#(268435456u64 @label("addblob") 2u64 *#(268435456u64 @label("addblob") 4u64 *#(268435456u64 @label("addblob") 1u64 8u64)))'
fix info sum
```

`fix config theory addblob-theory` enables the theory for the repository. The
CLI reports a scoped result's theory on stderr and prints the result handle on
stdout. CLI and TUI inspection show the theory on stored coupons.
