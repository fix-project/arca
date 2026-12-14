# TeX

This package builds [Knuth’s TeX 3.141592653](https://ctan.org/tex-archive/systems/knuth/dist/tex)
and the `dvitype`, `pltotf`, `pooltype`, and `tftopl` utilities from pinned
TeX Live sources. Clang compiles both the Web2C generators and TeX for WALI,
so Make can run the generators in the same Flatware environment.

The package installs the generated Plain TeX format, Knuth’s macros and
hyphenation patterns, and Computer Modern fonts under `/usr/share/texmf`.

After [installing `system`](../../README.md), run these commands from the
repository checkout.

```sh
mkdir tex-example
cp packages/text/tex/hello.tex tex-example/
fix --config memory=262144 -l tex-example flatware run --mount '/work=@file("tex-example")' \
  -- sh -c 'cd /work && tex -interaction=nonstopmode -halt-on-error hello.tex && dvitype -output-level=0 hello.dvi'
fix flatware export '*[*[@label("tex-example") 0u64] 3u64]' tex-output
```

The first run builds TeX on demand. The export writes `tex-output/hello.dvi`
and `tex-output/hello.log`.
