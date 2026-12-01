# Releasing

A release is a `v*` tag on `main`. The `Release` workflow then builds the
Windows MSI and the Android APK and attaches both to a **draft** GitHub
release. Nothing is public until the draft is published.

## Before

- Everything meant for the release is merged and `main` is green.
- The test VM (`tools/vm/`) passes against `main`:
  - `Invoke-PenflowVMTest.ps1` (input cases);
  - the hardware tests in the guest (capture, encoders);
  - `Invoke-PenflowKritaTest.ps1` for pen changes.
- The Android signing secrets are set (`ANDROID_KEYSTORE_BASE64`,
  `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, `ANDROID_KEY_PASSWORD`).
  Without them the workflow falls back to a debug-signed APK. Users then
  can't update over a signed install.

## Steps

1. **Bump the version** on a branch:

   ```powershell
   tools/release/Set-Version.ps1 0.1.5
   ```

   This sets the version in Cargo.toml, tauri.conf.json, package.json /
   package-lock.json and build.gradle, raises the Android `versionCode`,
   and refreshes Cargo.lock. CI runs `Set-Version.ps1 -Check`, so the
   copies can't drift apart.
2. **Commit** as `Release vX.Y.Z`, with the user-visible changes in the
   body. Open a PR and merge it.
3. **Tag the merge commit and push the tag:**

   ```powershell
   git switch main; git pull
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

4. **Wait for the `Release` workflow.** It creates the draft release with
   `penflow-X.Y.Z-x64_en-US.msi` (or similar) and `penflow-android-vX.Y.Z.apk`.
5. **Smoke test the artifacts** from the draft:
   - install the MSI over the previous version, then start a session with
     the tablet in extend and in input-only mode;
   - install the APK over the previous signed version with
     `adb install -r`. This must succeed without uninstalling. The one
     exception is the first signed release (see below);
   - check `%APPDATA%\Penflow\logs\penflow.log` was written.
6. **Write the release notes** in the draft. Group them by what users
   notice, link the issues and PRs, and call out anything users must do.
   Then publish.
7. **Close the loop:** comment on the issues fixed in this release that
   it's out.

## Notes

- **First signed APK.** Releases up to v0.1.4 were signed with throwaway
  debug keys. The first release signed with the project key can't update
  them: users uninstall the old app once. Say so prominently in that
  release's notes.
- **PC and Android are released together but updated separately.** A new
  PC side must keep working with the previous Android app and vice versa.
  `HELLO_ANDROID.protocol_version` carries what the app supports.
- **A broken release:** don't move a published tag. Fix forward with a
  patch release.
