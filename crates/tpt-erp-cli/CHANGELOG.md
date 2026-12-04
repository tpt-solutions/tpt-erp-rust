# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `tpt new --template api|vertical|plugin`: scaffolds a service or plugin. Generated code targets the framework
  git repository, or a local checkout with `--framework-path`. The vertical's end-to-end test passes against the real crates.
- `tpt entity new`: adds an entity module and a SQL migration, and regenerates `entities/mod.rs`.
- `tpt plugin test`: runs a compiled plugin against recorded cases, asserting output and fuel.
- `tpt plugin keygen|trust|publish|install`: Ed25519 publisher keys and a signed plugin registry in a `registry.json` file.
- `tpt openapi <spec.json> [--out] [--ts]`: emits an OpenAPI document and optionally a TypeScript client.
- `tpt replay`: rebuilds account balances from the event journal, optionally as of an instant (`--until`).

### Changed
- `tpt plugin run` prints the call's fuel instead of a billing usage line.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- TPT ERP CLI: 	pt plugin scaffolds, builds, validates, and runs WIT-based WebAssembly plugins.