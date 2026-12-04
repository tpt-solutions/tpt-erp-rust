# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `TptApi` serves `<path>/openapi.json` and a `<path>/docs` reference page.
- `TptApi` serves `GET <path>/export.csv` and `POST <path>/import.csv`. Import validates every row before writing any.
- `TptEntity` emits field metadata for the OpenAPI document.
- List pushdown: list filters are applied in the Postgres query.
- Generated `TptEntity` filters support range (`*_min`, `*_max`) and text (`*_contains`, `*_prefix`) matching.

### Changed
- Generated create and replace handlers stamp audit fields from the principal.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Procedural macros for TPT ERP: StateMachine derive (TptEntity/TptApi planned).