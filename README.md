# Bloodbird

<p align="center">
  <img src="crates/rustbird-gui/assets/icon.png" alt="" width="128" height="128">
</p>

**Bloodbird 0.0.1** is a fork of [Rustbird](https://github.com/PycKamil/rustbird):
a native, Thunderbird-style desktop mail client written in Rust with GPUI.
It keeps Rustbird's mail engine, local profile/store format, and desktop
workflow while giving the project its own release line and branding.

## Highlights

- **Native Rust desktop mail client** with a Thunderbird-style three-pane GPUI
  layout, resizable panes, quick filters, threaded messages and saved searches.
- **Encrypted local mail store** with Parquet/SQLite/Mbox/CAS storage,
  Thunderbird profile and sign-in import, and encrypted backups.
- **Gmail/Outlook OAuth2**, IMAP/POP3/SMTP sync with IDLE, CONDSTORE/QRESYNC
  and large-mailbox streaming support.
- **Calendar, contacts, compose, PDF viewer/editor and encrypted backups**,
  plus a CLI, TUI and read-only MCP server.

Bloodbird is not affiliated with or endorsed by Mozilla. "Thunderbird" is a
trademark of the Mozilla Foundation, used only to describe compatibility and
the sources credited in [NOTICE](NOTICE). Rustbird's MPL-2.0 license and
notices are preserved in [LICENSE](LICENSE) and [NOTICE](NOTICE).

## Download

Windows x64 build: [Bloodbird 0.0.1 release](https://github.com/ruletz/bloodbird/releases/tag/v0.0.1)
(`Bloodbird-0.0.1-windows-x64.zip`). Extract and run `bloodbird.exe`.

## Build and run

Requires a stable Rust toolchain (Rust 1.92 tested). Internal crate and binary
names remain `rustbird-*` for compatibility with the upstream Rustbird code.

```sh
cargo build --release          # binaries: rustbird, rustbird-gui, rustbird-design
cargo test --workspace         # unit + mock-server + CLI e2e tests

# Thunderbird-style design-parity desktop app
cargo run -p rustbird-design --release
./target/release/rustbird-design --profile DIR

# Functional-parity desktop app
cargo run -p rustbird-gui --release
./target/release/rustbird-gui --profile DIR
```

On Windows the desktop apps are GUI-subsystem executables with the Bloodbird
icon and metadata. On Linux the GPUI/keyring system libraries are required
(see the upstream build notes in [docs/](docs/)).

## Project layout

| Path | Purpose |
|---|---|
| `crates/rustbird-core` | accounts, folders, flags, search, address book, dates |
| `crates/rustbird-mime` | RFC 5322/MIME parsing/building, RFC 2047, HTML to text |
| `crates/rustbird-store` | encrypted storage backends, Gloda index, mbox import/export |
| `crates/rustbird-proto` | IMAP4rev1, POP3, SMTP, OAuth and CalDAV clients |
| `crates/rustbird-app` | account sync, SMTP send/draft/outbox, Gmail provisioning |
| `crates/rustbird-design` | Thunderbird design-parity GPUI desktop app |
| `crates/rustbird-gui` | functional-parity GPUI desktop app |
| `crates/rustbird-cli` | `rustbird` CLI and crossterm TUI |
| `crates/rustbird-media` | HTML view, remote images, PDF preview/stamping |
| `crates/rustbird-mcp` | read-only MCP server |
| `docs/` | architecture, parity ledger, upstream release notes |

## Fork notes

- Upstream Rustbird: https://github.com/PycKamil/rustbird
- Bloodbird repository: https://github.com/ruletz/bloodbird
- Bloodbird keeps upstream's internal `rustbird` crate, binary and
  `.rustbird-key` profile names so existing Rustbird profiles remain readable.
- The default profile is `%APPDATA%\Bloodbird` on Windows and `~/.bloodbird`
  on Unix; override it with `BLOODBIRD_HOME` (or `RUSTBIRD_HOME`). Automatic
  Thunderbird migration on first launch is off; use **Settings → Backup →
  Import Thunderbird** explicitly.
- User-facing branding, window titles, tray labels, About text and Windows
  version metadata use **Bloodbird 0.0.1**.
