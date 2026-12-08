# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Inventory vertical (framework ask A11), mounted at `/inv` on `erp-server`: items and locations, stock moves
  with a no-negative-stock rule, count sheets with admin approval that posts variance adjustments, stock levels,
  and average-cost valuation.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.
