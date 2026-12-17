# Matrix multiplication modulo associativity

A matrix is a tree `(rows cols data)` with positive `u64` dimensions and
a Blob of little-endian `u64` entries in row-major order. Multiplication
uses wrapping arithmetic modulo 2⁶⁴. The theory checks that both trees
contain the same ordered sequence of operands.

```sh
bazel run //programs/theories/matmul:install
fix config scheduler matmul-scheduler
fix config theory matmul-theory
fix run programs/theories/matmul/example.fix
```

The example requests `(A × B) × C`. The scheduler chooses `A × (B × C)`,
reducing the number of multiply-adds from 16 to 6. Both yield the 2×1
matrix with entries 140 and 210. The CLI reports the theory when it
uses an equivalence coupon.

For a generated workload, pass the sequence of dimensions as a Fix tree:

```sh
fix run programs/theories/matmul/driver.fix '(1000u64 10u64 1000u64 10u64)'
```

The driver creates one matrix per adjacent pair of dimensions and fills
matrix 1 with ones, matrix 2 with twos, and so on. It returns a
left-associated chain, such as `(A × B) × C` for four dimensions. The
scheduler finds the matrix chain during evaluation and chooses its
parenthesization. With the dimensions above, the planned scalar work
falls from 20 million multiply-adds to 200,000 on one worker.

For a matrix whose data is remote, supply a strict identification of a
matrix tree containing a strict identification of the data Blob. The
scheduler can read the dimensions from the tree before fetching the data.
For example, in a Fix expression where `part` names a Blob Ref, use
`*'&(1000u64 10u64 *'part)`.

The scheduler considers multiplication and transfer time together. It
derives multiply-add counts and intermediate sizes from the dimensions
and uses worker inventories to locate operands. Subtrees assigned to the
same worker can be evaluated together. The planner accounts for an
intermediate coming back through the coordinator when two consecutive
subtrees use different remote workers.

Timing samples come from actual evaluation and transfer phases. A worker
starts with estimated rates, and requests handled by the same scheduler
instance can reuse the observed rates. Timing includes runtime and
network overhead. Evaluation starts without a calibration benchmark.
