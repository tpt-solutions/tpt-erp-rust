# rate-adjust

> Rate-card adjustment Wasm plugin for TPT ERP.

An example plugin for ask A34, slice 4. A rate card names it with a bound. After the card's rules
run, the host sends the evaluation as JSON (`total`, `lines`, and the facts) and the plugin returns
`{"adjustment": "<signed decimal>"}`. The host refuses an adjustment whose size exceeds the bound on
the card, so the plugin cannot move a total further than the card allows.

This example gives a 5 percent rebate on the total. It is computation-only: no I/O, no host reads.

Build: `cargo build --release --target wasm32-unknown-unknown`, then copy
`target/wasm32-unknown-unknown/release/rate_adjust.wasm` to `rate-adjust.wasm` beside this file.
