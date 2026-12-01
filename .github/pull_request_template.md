## Summary

<!-- What changes and why. Link the issue it fixes (e.g. "Fixes #48"). -->

## Verification

<!-- How you checked it. Delete the lines that don't apply. -->

- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`
- [ ] Android: `./gradlew testDebugUnitTest assembleDebug` (in `android/`)
- [ ] A test that fails without the fix and passes with it
- [ ] Hardware tests (`cargo test -p penflow-core -- --ignored`) for capture/encode changes
- [ ] Live check in the test VM (`tools/vm/`) or on a device: what you ran and what you saw

## Notes

<!-- Anything a reviewer should know: what's not verified, follow-ups, compatibility with older PC/Android versions. -->
