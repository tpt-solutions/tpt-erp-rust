# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial aquaculture and hatchery vertical (ask A27): units, stocking batches with a lifecycle, feed, bounded
  mortality, samples, readings with alarm rules and events, count-conserving splits, harvest into lots at cost, server
  performance ratios, and lot trace.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

