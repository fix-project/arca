# MapReduce word count

The example takes a Blob haystack or a Tree of Blob Refs, plus a Blob needle,
and returns an eight-byte little-endian count. For a single Blob, the planner
extends each split to the next line boundary or EOF. For a Tree, each Blob Ref
defines one chunk. Supply complete lines in each chunk, with a line break at
each boundary between chunks. The final line may end at EOF. The mapper receives
each chunk as a Blob. LF and CRLF delimit lines. Matches are case-sensitive
literal byte matches, including overlaps. An empty needle counts zero. The
needle must contain no LF. This uses the line-oriented text input described
for distributed grep.
[MapReduce paper, §§4.4 and 5.2][paper].

The count program returns a fixed, balanced tree of mapper calls and
`addblob` applications. With the example scheduler and addition theory,
mapper calls run independently. On one node, the scheduler adds partial
counts as they become ready. With remote workers, it uses Hint's placement
decisions to group mappers by worker, sends each group with its reduction,
and combines the returned subtotals. The addition theory checks that the
new reduction tree uses the same mapper calls, including duplicates. The
CLI reports the theory on the resulting Eval coupon.

Install the example and select its scheduler and theory in the repository:

```sh
bazel run //programs/theories/word_count:install
fix config scheduler word-count-scheduler
fix config theory addblob-theory
```

Run it with two Fix arguments, the file and the needle:

```sh
fix run programs/theories/word_count/count.fix '@file("input.txt")' '"needle"'
```

To supply pre-chunked input, pass a tree of references as the first argument:

```sh
fix run programs/theories/word_count/count.fix '(&@file("part1.txt") &@file("part2.txt"))' '"needle"'
```

The Fix source binds the mapper, reducer, and target split size of 64 KiB:

```
count = (0u64 @label("word-count") @label("word-count-mapper") @label("addblob") 65536u64)
*#(268435456u64 count $0 $1)
```

`fix run` displays the count as a `u64` and prints its handle to stdout.

[paper]: https://www.usenix.org/legacy/event/osdi04/tech/full_papers/dean/dean_html/
