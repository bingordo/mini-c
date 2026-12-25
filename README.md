# Mini-C

A small, embeddable Rust frontend for a subset of C, with incremental parsing, preprocessing, semantic checking and an optional Cranelift reference backend. It is not a conforming ISO C implementation.

The [compiler](https://github.com/bingordo/compiler) project consumes checked Mini-C syntax and semantic items through its own native TypeId SSA adapter. Mini-C's frontend types and checked representation remain independent of compiler IR.

## Build and use

```sh
cargo build -p mini-c
cargo run -p mini-c -- check example.c
cargo run -p mini-c -- check -I include -DDEBUG=1 -UOLD example.c
cargo run -p mini-c -- check --cpp=cc example.c
cargo run -p mini-c -- check --cpp=none example.c
```

The checker validates syntax and semantics. The binary uses the internal preprocessor by default; `--cpp=cc`, `--cpp=clang` or a custom executable selects an external preprocessor. Use `--cpp=none` for preprocessed input. Builds without the default internal-preprocessor feature use external preprocessing. See [preprocessing](docs/M6_Preprocessing.md) and [internal CPP limitations](docs/Internal_CPP_Prototype.md).

The checker stops at the first error by default. Use `--max-errors=N` for bounded recovery or `--max-errors=0` for unlimited diagnostics. Recovery can collect independent syntax and semantic errors within function bodies and continue to later declarations.

## Reference backend and tests

```sh
cargo test -p mini-c-syntax -p mini-c-preprocess -p mini-c-sema -p mini-c -p mini-c-fuzz
cargo test -p mini-c-cranelift
cargo run -p mini-c-cranelift -- --emit-obj /tmp/example.o example.c
cc /tmp/example.o -o /tmp/example
cargo build -p mini-c-fuzz
python3 tools/fuzz_reference.py --seed-count 12 --steps 120
python3 tools/test_cranelift.py --seed-count 4
```

The optional Cranelift backend provides an independent executable reference for supported C features and ABI cases. It is not the production compiler backend. See [Cranelift constraints](docs/Cranelift.md) and [testing](docs/Testing.md). Extended validation runs in [compiler-ci](https://github.com/bingordo/compiler-ci).

## Updating the expression grammar

Normal builds use the checked-in parser. After editing `crates/syntax/src/grammar.lalrpop`:

```sh
cargo run --manifest-path tools/parser-codegen/Cargo.toml -- --write
cargo run --manifest-path tools/parser-codegen/Cargo.toml -- --check
cargo test -p mini-c-syntax -p mini-c-sema
```

Commit the grammar and generated parser together.

## Documentation

- [Specification and embedding contract](docs/Specification.md)
- [Semantic representation and limitations](docs/Semantics.md)
- [C99 frontend plan](docs/C99_Frontend_Plan.md)
- [Implementation plan](docs/Implementation_Plan.md)
- [Fuzzing](docs/Fuzzing.md)
