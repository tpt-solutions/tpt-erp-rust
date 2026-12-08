# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial rental property vertical (ask A23): properties, units, tenants, leases with overlap checks and renewal, monthly charge runs (once per period), payments applied oldest first with credit, arrears, owner statements, and maintenance requests. Adds a tenant deposits liability account to the demo chart.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

