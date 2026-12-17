# Releasing Rustbird (macOS)

Release artifacts are built on an Apple Silicon Mac, signed with
Developer ID, notarized by Apple and stapled, so they open without
Gatekeeper warnings. `scripts/release.sh` does all of it.

## Requirements

- Xcode, signed in to an Apple Developer Program account
  (*Xcode → Settings → Accounts*). That's all: signing uses the team's
  cloud-managed Developer ID certificate and notarization goes through
  the same account, so no local Developer ID certificate, app-specific
  password or `notarytool` profile is needed.
- The team ID is read from the account's "Apple Development"
  certificate in the keychain (Xcode creates it on sign-in); set
  `RUSTBIRD_TEAM_ID` to override.

## How it works

Rustbird is built with Cargo, not Xcode, so the script feeds Xcode's
distribution pipeline a hand-made archive:

1. `cargo build --release` and `scripts/build-app.sh` produce
   `Rustbird.app`; the `rustbird` CLI is copied into
   `Contents/Helpers/rustbird` so it is signed and notarized with the app.
2. The app goes into `Rustbird.xcarchive` (an `Info.plist` plus
   `Products/Applications/Rustbird.app`).
3. `xcodebuild -exportArchive` with `method = developer-id`,
   `destination = upload` re-signs everything with the Developer ID
   certificate (hardened runtime, secure timestamp) and submits it to
   Apple's notary service.
4. `xcodebuild -exportNotarizedApp` is retried until Apple accepts the
   submission, then returns the app with the ticket stapled.

## Cutting a release

1. Bump `version` in the workspace `Cargo.toml` (the app's
   `Info.plist` version is stamped from it at build time) and commit.
2. Build, sign, notarize and package:

   ```sh
   scripts/release.sh --label alpha        # omit --label for a final release
   ```

   Output in `target/release/dist/`:

   | File | Contents |
   |---|---|
   | `Rustbird-<ver>-macos-arm64.zip` | `Rustbird.app`, notarization ticket stapled (CLI included in `Contents/Helpers`) |
   | `rustbird-cli-<ver>-macos-arm64.tar.gz` | the same signed, notarized `rustbird` binary on its own |
   | `SHA256SUMS.txt` | checksums |

   A bare binary cannot carry a stapled ticket, so macOS checks the
   standalone CLI's notarization online the first time it runs.

3. Tag and publish (pre-release for alpha/beta labels):

   ```sh
   git tag -a v<ver>-alpha -m "Rustbird <ver> alpha" && git push origin v<ver>-alpha
   gh release create v<ver>-alpha target/release/dist/* --prerelease \
       --title "Rustbird <ver> alpha" --notes-file NOTES.md
   ```

## Options and troubleshooting

- `--skip-notarize` signs with Developer ID locally but does not upload,
  for checking the pipeline without a notary submission.
- `RUSTBIRD_SIGN_IDENTITY=- scripts/build-app.sh` builds an ad-hoc app
  with the hardened runtime, to check the app still runs under it.
- Logs from the last run are in `target/release/xcode-release/`
  (`export.log`, `notarized.log`). If notarization is still pending
  after 30 minutes the script stops and prints the command to fetch the
  app later.
- Verify a build the way users' Macs will:
  `spctl --assess --type execute --verbose=2 Rustbird.app` should say
  `accepted, source=Notarized Developer ID`.
