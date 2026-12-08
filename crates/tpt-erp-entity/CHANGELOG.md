# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `openapi` module: field metadata from `TptEntity` feeds an OpenAPI document, and `typescript_client`
  generates typed client functions.
- `csv_io`: RFC 4180 export and import with typed cells and per-row validation.
- Tenant-aware Postgres `Repository` (feature `postgres`).

### Changed
- Generated handlers stamp audit fields (`created_by`, `updated_by`) from the principal on create and replace.
- Validation fixes in the derive output.

### Added
- `delete_versioned` and `DeleteOutcome`: `DELETE` honours `If-Match` in one conditional statement, in memory and in
  Postgres. A stale version is 412 and a missing row is 404.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Runtime support for TPT ERP entities: table mapping, validation, audit, and repository traits backing the TptEntity/TptApi derives.