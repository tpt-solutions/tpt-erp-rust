# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial construction job costing vertical (ask A22): jobs, cost codes, budgets, subcontracts, change orders that adjust the contract once on approval, costs with an over-budget warning, cumulative progress claims with retention, and the costing view.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.
### Fixed
- Approving a change order whose amount overflows the job's contract value returns 422 and leaves the job and the change order unchanged (`83752bf`).

