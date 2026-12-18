# Releasing Rustbird

Pushing a version tag builds every platform in GitHub Actions
(`.github/workflows/release.yml`) and attaches the files to a draft
GitHub release:

- **macOS** (Apple Silicon `arm64` and Intel `x86_64`, cross-compiled) is
  built on a macOS runner by `scripts/release.sh`: signed with Developer
  ID, notarized by Apple and stapled, so it opens without Gatekeeper
  warnings.
- **Linux** (`x86_64`, `arm64`) and **Windows** (`x86_64`) are built on
  GitHub's native runners.

## Cutting a release

1. Bump `version` in the workspace `Cargo.toml` (the app's `Info.plist`
   version is stamped from it at build time) and commit.
2. Tag and push. The tag must match the version (`v0.5.0` for `0.5.0`;
   `v0.5.0-alpha` for a labelled build); the macOS job fails otherwise.

   ```sh
   git tag -a v<ver> -m "Rustbird <ver>" && git push origin main v<ver>
   ```

3. Wait for the workflow (`gh run watch`, about 20–30 minutes; macOS
   notarization is usually the slowest part). It creates the release as a
   draft (a pre-release for labelled tags) with every file:

   | File | Contents |
   |---|---|
   | `Rustbird-<ver>-macos-<arch>.zip` | `Rustbird.app`, notarization ticket stapled (CLI included in `Contents/Helpers`) |
   | `rustbird-cli-<ver>-macos-<arch>.tar.gz` | the same signed, notarized `rustbird` binary on its own |
   | `Rustbird-<ver>-linux-<arch>.tar.gz` | `rustbird-gui`, `rustbird` CLI, desktop entry + icon, `install.sh` (installs to `~/.local`) |
   | `Rustbird-<ver>-windows-x86_64.zip` | `rustbird-gui.exe`, `rustbird.exe` |
   | `SHA256SUMS-macos.txt`, `SHA256SUMS-linux-windows.txt` | checksums |

   with macOS `<arch>` = `arm64`/`x86_64` and Linux `<arch>` = `x86_64`/`arm64`.
   A bare binary cannot carry a stapled ticket, so macOS checks the
   standalone CLI's notarization online the first time it runs.

4. Write the notes and publish (as the repository owner's `gh` account;
   other accounts cannot see drafts):

   ```sh
   gh release edit v<ver> --notes-file NOTES.md --draft=false
   ```

## CI signing setup (macOS)

The macOS job imports a Developer ID certificate into a throwaway keychain
and notarizes with an App Store Connect API key. Repository secrets
(*Settings → Secrets and variables → Actions*):

| Secret | Value |
|---|---|
| `DEVELOPER_ID_P12` | base64 of the "Developer ID Application" certificate and its private key, exported as `.p12` |
| `DEVELOPER_ID_P12_PASSWORD` | the password chosen when exporting it |
| `ASC_KEY_P8` | base64 of an App Store Connect API key (`AuthKey_XXXX.p8`) |
| `ASC_KEY_ID` | that key's ID |
| `ASC_ISSUER_ID` | the issuer ID shown above the keys list (*Users and Access → Integrations → App Store Connect API*) |

To try the whole pipeline without publishing anything, run the workflow by
hand (`gh workflow run release.yml --ref <branch>`); the archives are kept
on the run as artifacts (`gh run download`), named `<ver>-dev.<sha>`.

## Building macOS locally

`scripts/release.sh` also runs on an Apple Silicon Mac, writing to
`target/release/dist/`; upload the files with
`gh release upload v<ver> target/release/dist/* --clobber`. It signs one of
two ways:

- **API key** (what CI uses): with `ASC_KEY_PATH`, `ASC_KEY_ID` and
  `ASC_ISSUER_ID` set, it signs with the "Developer ID Application" identity
  in the keychain (hardened runtime, secure timestamp) and notarizes with
  `notarytool`, both architectures in parallel.
- **Xcode account** (default): Xcode signed in to an Apple Developer
  Program account (*Xcode → Settings → Accounts*); no local Developer ID
  certificate needed. The team ID is read from the account's "Apple
  Development" certificate (`RUSTBIRD_TEAM_ID` overrides). Each Cargo-built
  app is wrapped in an `.xcarchive`, then `xcodebuild -exportArchive`
  (`method = developer-id`, `destination = upload`) re-signs and submits
  it, and `xcodebuild -exportNotarizedApp` fetches the stapled app.

Either way, `cargo build --release --target <triple>` and
`RUSTBIRD_TARGET=<triple> scripts/build-app.sh` produce the app, and the
`rustbird` CLI is copied into `Contents/Helpers/rustbird` so it is signed
and notarized with it. Both Rust targets are needed:
`rustup target add aarch64-apple-darwin x86_64-apple-darwin`.

## Linux and Windows notes

- The Linux build runs on Ubuntu 22.04, so it needs glibc 2.35 or newer.
  It needs a Vulkan driver at runtime (GPUI renders through Vulkan), and
  stores passwords in the Secret Service (GNOME Keyring or KWallet).
- The Windows executables are **not code-signed**, so SmartScreen warns
  on first launch ("More info → Run anyway"). Passwords go into the
  Windows Credential Manager, and the profile lives in
  `%APPDATA%\Rustbird`.

## Options and troubleshooting (macOS)

- `--arch arm64` or `--arch x86_64` builds only that architecture.
- `--skip-notarize` signs with Developer ID locally but does not upload,
  for checking the pipeline without a notary submission.
- `RUSTBIRD_SIGN_IDENTITY=- scripts/build-app.sh` builds an ad-hoc app
  with the hardened runtime, to check the app still runs under it.
- Logs from the last run are in `target/release/xcode-release/<arch>/`:
  `submit.json` and `info.json` on the API-key path (a failed CI run
  uploads them as the `macos-notarization-logs` artifact, and prints
  Apple's notarization log), `export.log` and `notarized.log` on the
  Xcode path. Both stop waiting after 30 minutes.
- Verify a build the way users' Macs will:
  `spctl --assess --type execute --verbose=2 Rustbird.app` should say
  `accepted, source=Notarized Developer ID`.
