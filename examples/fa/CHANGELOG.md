# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial fixed-assets vertical (ask A19): categories, assets with a version for If-Match, place in service, depreciation schedules and runs, disposal, and the register.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

