# vulcan

![An engraving of a volcano erupting between two oak trees](assets/banner.webp)

Ultra-strict, performance-first Rust workspace template for financial and blockchain systems, and
any code where every microsecond and every allocation counts.

- **[TigerStyle], enforced.** The rules of [TigerBeetle], grounded in NASA's [Power of Ten], as
  lints and checks.
- **Static allocation.** Everything is allocated at start-up, then the allocator is sealed.
- **Fast building blocks.** Arenas, interners, bounded collections and a worker pool, all
  benchmarked.
- **One gate.** `cargo xtask pr` runs every check a pull request needs.

## Crates

- `vulcan`: allocator, arenas, interning, bounded collections, worker pool and other hot-path blocks
- `xtask`: build, lint and test tasks, and the style checks that clippy lacks

## Use

```sh
gh repo create my-project --template deltartificial/vulcan --private --clone
cargo xtask pr    # everything a pull request needs
cargo xtask help  # every task
```

The rules are in [docs/CODING.md](docs/CODING.md), the building blocks in
[docs/PERFORMANCE.md](docs/PERFORMANCE.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT)
at your option.

[TigerStyle]: https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md
[TigerBeetle]: https://github.com/tigerbeetle/tigerbeetle
[Power of Ten]: https://spinroot.com/gerard/pdf/P10.pdf
