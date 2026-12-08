# Changelog

All notable changes to this crate are documented in this file.

## [Unreleased]

- Initial rentals and bookings vertical (ask A24): resources with rate cards, customers, availability, bookings with clash checks and quotes, deposits taken and returned through the ledger, check-out and check-in with condition notes, charges, and close with the deposit less fees.

### Added
- Snapshot save and restore (`snapshot` module), used by `erp-server` when `TPT_DATA_DIR` is set, with snapshot tests.

