# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Procurement vertical (framework ask A14), mounted at `/proc` on `erp-server`: suppliers, requisitions with
  no self-approval and conversion to orders, purchase orders with a 1000.00 approval limit, and goods receipts
  that post against goods received not invoiced. GL demo chart gains `2100 Goods Received Not Invoiced`.
- Snapshot persistence through `erp-server` when `TPT_DATA_DIR` is set.
