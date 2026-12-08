# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial field service vertical (ask A21): customers, sites and equipment; jobs with dispatch, technician overlap checks, the on-site lifecycle, time and parts (parts post to the ledger), sign-off references, invoice requests, and the day schedule.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

