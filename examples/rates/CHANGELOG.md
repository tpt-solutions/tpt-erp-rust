# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Rate-card HTTP API under `/rates` (framework ask A34, slice 2): cards, drafts, two-person publishing, immutable versions,
  an audit trail with rule diffs, the impact query, and evaluation by version or fact date (`134f495`).
- Plugin composition (slice 4): a card can name a Wasm plugin whose adjustment is bounded by the card (`52af0b2`).

### Changed
- Rate-model errors are boxed in the routes, to keep `Result` small (`aaf4e59`).
