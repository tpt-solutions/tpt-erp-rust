# Changelog

All notable changes to this crate are documented in this file. This project adheres to [Semantic Versioning](https://semver.org).

## [Unreleased]

- **Breaking:** replaced wasmtime (Apache-2.0 WITH LLVM-exception only) with wasmi
  (MIT/Apache-2.0) so the dependency tree is MIT-compatible.
- **Breaking:** plugins are core WebAssembly modules, not components. The WIT contract
  (`wit/erp.wit`) is removed; the ABI is documented in the README and implemented by the
  new `tpt-erp-plugin-sdk` crate. Existing component plugins must be rebuilt.
- **Breaking:** removed the wall-clock watchdog (`RuntimeConfig::wall_clock`); fuel is
  the only CPU limit. `RuntimeConfig::max_tables` is now `max_table_elements`.
- `RuntimeError::Compile` is removed; compile failures are reported as `RuntimeError::InvalidPlugin`.
- **Breaking:** per-tenant usage billing is removed (`UsageMeter`, `UsageRecord`, `BillingReport`,
  `PluginRuntime::usage_meter`). Read a call's fuel from `PluginHandle::last_fuel_used()`.
- Signed plugin registry (`registry` module): a plugin's capability manifest is covered by its signature
  (domain tag `v2`), and `PluginRegistry::publish` re-verifies on every load.

## [0.1.0] - 2026-08-03

- Initial workspace scaffold and crate extraction.
- Safe WebAssembly plugin runtime for TPT ERP using wasmtime (WIT-based, computation-only, fuel/memory limited, hot-swappable).