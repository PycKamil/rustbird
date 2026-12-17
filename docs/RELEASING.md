# Releasing Rustbird

A release has two halves that end up on the same GitHub release:

- **macOS** (Apple Silicon `arm64` and Intel `x86_64`, cross-compiled)
  is built on an Apple Silicon Mac by `scripts/release.sh`: signed with
  Developer ID, notarized by Apple and stapled, so it opens without
  Gatekeeper warnings.
- **Linux** (`x86_64`, `arm64`) and **Windows** (`x86_64`) are built on
  GitHub's native runners by `.github/workflows/release.yml` when the
  version tag is pushed.

## Requirements (macOS)

- Xcode, signed in to an Apple Developer Program account
  (*Xcode → Settings → Accounts*). That's all: signing uses the team's
  cloud-managed Developer ID certificate and notarization goes through
  the same account, so no local Developer ID certificate, app-specific
  password or `notarytool` profile is needed.
- The team ID is read from the account's "Apple Development"
  certificate in the keychain (Xcode creates it on sign-in); set
  `RUSTBIRD_TEAM_ID` to override.
- Both Rust targets: `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.

## How the macOS build works

Rustbird is built with Cargo, not Xcode, so the script feeds Xcode's
distribution pipeline a hand-made archive, once per architecture:

1. `cargo build --release --target <triple>` and
   `RUSTBIRD_TARGET=<triple> scripts/build-app.sh` produce
   `target/<triple>/release/Rustbird.app`; the `rustbird` CLI is copied into
   `Contents/Helpers/rustbird` so it is signed and notarized with the app.
2. The app goes into `Rustbird.xcarchive` (an `Info.plist` plus
   `Products/Applications/Rustbird.app`).
3. `xcodebuild -exportArchive` with `method = developer-id`,
   `destination = upload` re-signs everything with the Developer ID
   certificate (hardened runtime, secure timestamp) and submits it to
   Apple's notary service.
4. `xcodebuild -exportNotarizedApp` is retried until Apple accepts the
   submission, then returns the app with the ticket stapled. Both
   architectures are uploaded before the script starts waiting, so they
   notarize in parallel.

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
   | `Rustbird-<ver>-macos-<arch>.zip` | `Rustbird.app`, notarization ticket stapled (CLI included in `Contents/Helpers`) |
   | `rustbird-cli-<ver>-macos-<arch>.tar.gz` | the same signed, notarized `rustbird` binary on its own |
   | `SHA256SUMS-macos.txt` | checksums |

   with `<arch>` = `arm64` (Apple Silicon) and `x86_64` (Intel).

   A bare binary cannot carry a stapled ticket, so macOS checks the
   standalone CLI's notarization online the first time it runs.

3. Tag and push. This starts the Linux/Windows workflow (about 15–25
   minutes), which attaches its archives to the tag's release and
   creates that release as a draft if it doesn't exist yet:

   ```sh
   git tag -a v<ver>-alpha -m "Rustbird <ver> alpha" && git push origin v<ver>-alpha
   ```

4. Add the macOS files to the same release, as a draft so nothing is
   public until every platform is there (`--prerelease` for alpha/beta
   labels):

   ```sh
   T=v<ver>-alpha
   gh release view $T >/dev/null 2>&1 || gh release create $T --draft --prerelease \
       --title "Rustbird <ver> alpha" --notes-file NOTES.md
   gh release upload $T target/release/dist/* --clobber
   ```

5. Once the workflow has finished (`gh run watch`) and the release lists
   all three platforms, set the notes if CI created the draft, and publish:

   ```sh
   gh release edit $T --notes-file NOTES.md --draft=false
   ```

   | File (from CI) | Contents |
   |---|---|
   | `Rustbird-<ver>-linux-<arch>.tar.gz` | `rustbird-gui`, `rustbird` CLI, desktop entry + icon, `install.sh` (installs to `~/.local`) |
   | `Rustbird-<ver>-windows-x86_64.zip` | `rustbird-gui.exe`, `rustbird.exe` |
   | `SHA256SUMS-linux-windows.txt` | checksums |

   with Linux `<arch>` = `x86_64` and `arm64`.

## Linux and Windows notes

- The Linux build runs on Ubuntu 22.04, so it needs glibc 2.35 or newer.
  It needs a Vulkan driver at runtime (GPUI renders through Vulkan), and
  stores passwords in the Secret Service (GNOME Keyring or KWallet).
- The Windows executables are **not code-signed**, so SmartScreen warns
  on first launch ("More info → Run anyway"). Passwords go into the
  Windows Credential Manager, and the profile lives in
  `%APPDATA%\Rustbird`.
- To try the workflow without publishing anything, run it by hand
  (*Actions → Release → Run workflow*, or `gh workflow run release.yml
  --ref <branch>`). The archives are kept on the run as artifacts
  (`gh run download`).

## Options and troubleshooting (macOS)

- `--arch arm64` or `--arch x86_64` builds only that architecture.
- `--skip-notarize` signs with Developer ID locally but does not upload,
  for checking the pipeline without a notary submission.
- `RUSTBIRD_SIGN_IDENTITY=- scripts/build-app.sh` builds an ad-hoc app
  with the hardened runtime, to check the app still runs under it.
- Logs from the last run are in `target/release/xcode-release/<arch>/`
  (`export.log`, `notarized.log`). If notarization is still pending
  after 30 minutes the script stops and prints the command to fetch the
  app later.
- Verify a build the way users' Macs will:
  `spctl --assess --type execute --verbose=2 Rustbird.app` should say
  `accepted, source=Notarized Developer ID`.
