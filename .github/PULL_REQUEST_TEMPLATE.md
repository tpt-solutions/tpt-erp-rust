## Summary

<!-- What changes, and why. Link the todo.md item or issue if there is one. -->

## Checks

- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes
- [ ] `cargo test --workspace --all-targets` passes
- [ ] New or changed behaviour has a test (or the reason it does not is below)

## Security and data

- [ ] No secrets, keys or tokens in the diff
- [ ] Tenant isolation and authentication paths are unaffected, or the change is called out below

## Notes for reviewers

<!-- Anything that needs a closer look, known gaps, or follow-ups. -->
