# Mini-C compiler resource headers

These seven C99 compiler-owned resource headers are copied unchanged from
[noname0310/rcc](https://github.com/noname0310/rcc/tree/aa7ba4115a986cd533965ae297de6490315c35cb/lib/rcc/include)
at commit `aa7ba4115a986cd533965ae297de6490315c35cb`, the same revision
used for the vendored preprocessor. Upstream declares MIT OR Apache-2.0
in its README and workspace Cargo.toml.

They cover compiler-specific type and constant definitions, not the host libc.
Header search keeps project `-I` entries ahead of this directory, and
platform/system headers provide libc and POSIX interfaces. This change
restores the resource directory already expected by the pinned preprocessor;
it does not claim all C library headers or every target ABI are complete.
