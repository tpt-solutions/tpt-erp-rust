# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Quality and compliance vertical (framework ask A15), mounted at `/qms` on `erp-server`: checklists with
  revisions, inspections that raise non-conformances, a non-conformance state machine, corrective and
  preventive actions, controlled documents with draft revisions, and `GET /qms/trace?lot=`.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.
