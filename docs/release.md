# Release process

Lines ships continuous **pre-alpha** builds. Releases are produced by the planning thread (orchestrator) as milestones land.

## Versioning
- `0.MINOR.PATCH`. MINOR bumps when a roadmap milestone is marked done; PATCH for fixes between milestones.
- Tag `vX.Y.Z` on `main`; a GitHub Release with notes and builds for Windows (`lines-vX.Y.Z-windows-x64.zip`: `lines.exe`, `LICENSE.md`, a short README), macOS (`lines-vX.Y.Z-macos-arm64.zip`) and Linux (`lines-vX.Y.Z-linux-x64.tar.gz`), plus `SHA256SUMS.txt` and `THIRD_PARTY_LICENSES.txt`.
- Releases are marked **pre-release** until 1.0.

## Linux system packages
GPUI's Linux backends (Wayland and X11, enabled in `crates/lines-app/Cargo.toml`) link system libraries:
- Building (CI and release runners, `ci.yml` and `release.yml`), on Debian/Ubuntu: `build-essential pkg-config libfontconfig-dev libfreetype-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev libvulkan1 libglib2.0-dev libzstd-dev libasound2-dev`.
- Running (the package's `README.txt`, `.github/release/README-linux.txt`): a Vulkan driver, and X11 or Wayland with xkbcommon and fontconfig: `libvulkan1 libxkbcommon0 libxkbcommon-x11-0 libxcb1 libwayland-client0 libfontconfig1`. xkbcommon (with its X11 part) and libxcb are linked into the binary, so even `--headless` needs them installed (Wayland's library is loaded only when used); the README says so. The owner allows planning to keep that README current (2026-11-10).
Change both lists and the README together when a backend's libraries change.

## A release requires
1. `main` builds, `cargo test --workspace` passes, clippy `-D warnings` and `cargo fmt --check` clean (CI once roadmap 1b lands, locally until then).
2. Release notes: what changed, known gaps, and the published benchmarks once they exist (`docs/positioning.md`). They list Databento as a source that needs the user's own Databento account (decision 0033).
3. No vendor connector, proto, kit, credential, account ID, or licensed data in the tree or the artifact (decisions 0010, 0014), except a data-only connector on the user's own credentials with public protocols and libraries (decision 0033: Databento).
4. **Live trading cannot be enabled in any public build.** Only mock, replay, Coinbase and Kraken public data, Databento market data (the user's own key), and paper trading ship.

## Always stops for the owner (never done autonomously)
- Anything involving money, contracts, vendor agreements, or legal terms (including license changes).
- Enabling live order routing, or connecting to any production trading system.
- Publishing outside GitHub (package registries, websites, app stores), code signing, notarization.
- Deleting branches, tags, releases or history; force-pushing `main`.
- Changing accepted decisions (proposals are fine; acceptance is the owner's).
- Manual UI checks are the owner's: UI-heavy milestones ship with screenshot evidence and are listed as "awaiting owner check" in the notes.

## Update signing key (decision 0031; owner only)
In-app updates run only what the project signed. Windows builds check the release feed; releases are signed since v0.3.12.
1. **Generate** the key pair on a machine you control: `minisign -G -p lines-update.pub -s lines-update.key` (choose a strong password; minisign 2.x also needs `-E`, or it makes a kind of key the app can't verify). Never commit, paste or upload the secret key file.
2. **CI secret:** add the secret key file's contents and its password as repository secrets (`UPDATE_SIGNING_KEY`, `UPDATE_SIGNING_PASSWORD`). The release workflow's `sign` job is the only one that sees them: it runs `.github/scripts/sign-update.sh` with a checksum-pinned minisign, never anything the build job made (build scripts and proc macros run there), and signs `lines.exe` with the trusted comment `lines <version> public pre-release x86_64-pc-windows-msvc` (exactly; the app refuses a signature naming another release) and writes `update.json` (version, channel, edition, and per target the file's URL, SHA-256 and the `.minisig` text).
3. **Public key:** commit the public key line (the second line of `lines-update.pub`) as `COMMITTED_KEY` in `crates/lines-app/src/update/verify.rs`. Builds from then on verify against it. **Committed: key ID `B11DD18F53C6E999`** (`RWSZ6cZTj9EdseUxeD0r05R5bTJtFcgCpSlQoVC61g9ms1ts/9LnE+R2`); a test pins the ID. A rotation replaces both and is checked against the ID minisign prints for the new pair. A build compiled with `LINES_UPDATE_PUBLIC_KEY` set trusts that key instead: official release builds must not set it.
4. **Custody:** keep the secret key and its password offline in two places (e.g. a password manager and an encrypted backup). Anyone holding both can ship code that every installed Lines will run.
5. **Rotation** (a suspected leak, or a planned change):
   1. Generate a new pair and replace the CI secrets.
   2. Commit the new public key and release a version signed with the **old** key, so installed builds update to one that trusts the new key.
   3. From the next release on, sign with the new key only, and delete the old secret everywhere.
   4. After a leak, also say so in the next release's notes: builds older than the rotation release still trust the old key until they update.
6. **Official build:** its feed (a private release feed or Settings-enabled connectors) is still to be chosen; until then only public builds update themselves.
