# Publish xmla-rs to crates.io

`v0.10.1` is the first version intended for crates.io. It changes packaging
and documentation, not the API. The existing Git tag `v0.10.0` stays put.
An uploaded version cannot be replaced, even if you yank it.

## First upload (owner only)

[Trusted Publishing](https://crates.io/docs/trusted-publishing) requires an
existing crate. Sign in to crates.io with GitHub and verify your email.

1. Confirm that `v0.10.1` points to a commit on `main` with a successful
   **CI** push run. In a fresh **PowerShell 7** session with stable Rust:

   ```powershell
   git clone --branch v0.10.1 https://github.com/savoy9/xmla-rs.git
   cd xmla-rs
   cargo package --list --locked
   cargo publish --dry-run --locked --all-features --registry crates-io
   ```

   Stop on any failure. Inspect the archive in `target/package`: expect only
   Rust sources under `src`, README, LICENSE, THIRD-PARTY-NOTICES.md, Cargo's
   manifests, lockfile and VCS metadata. Check for private data before upload.
2. [Create a token](https://crates.io/settings/tokens/new) with a short expiry
   (custom: tomorrow), **only** `publish-new` (Publish new crates) and
   **Crates → Add pattern → `xmla-rs`** (no wildcard). Never put the token
   in a file, command argument, chat or GitHub secret.
3. From the same unchanged checkout, paste it at the masked prompt below.
   The dry run already built the crate, so this skips running builds with
   the token in scope.

   ```powershell
   try {
       $env:CARGO_REGISTRY_TOKEN = Read-Host 'crates.io token' -MaskInput
       cargo publish --locked --registry crates-io --no-verify
       if ($LASTEXITCODE -ne 0) { throw 'Check crates.io before retrying' }
   } finally {
       Remove-Item Env:CARGO_REGISTRY_TOKEN -ErrorAction SilentlyContinue
   }
   ```

4. Immediately [revoke the token](https://crates.io/settings/tokens), even on
   failure. Check [the version](https://crates.io/crates/xmla-rs/0.10.1)
   before any retry and [the docs build](https://docs.rs/crate/xmla-rs/0.10.1/builds).

## Enable later releases once

1. In GitHub **Settings → Environments**, create `crates-io`. Require
   `savoy9` as the only reviewer. Allow self-review for a solo maintainer,
   disable administrator bypass, and select **Selected branches and tags**
   with only the **branch** rule `main` and no tags. That keeps the workflow
   definition on protected `main`. Add no secrets. Protect `v*` tags
   against updates and deletion with an active tag ruleset.
2. In the crate's **Settings → Trusted Publishing → Add → GitHub**, enter
   owner `savoy9`, repository `xmla-rs`, workflow filename `publish.yml`
   and environment `crates-io`. Do not leave the environment blank.

## Publish a later version

Merge the version bump (manifest, lockfile and README), wait for **CI** on
that `main` commit and tag it `vX.Y.Z` matching `Cargo.toml`. Pushing a tag
does not publish. From this repository, run
`gh workflow run publish.yml --ref main -f tag=vX.Y.Z` with the actual tag. Review the
commit and dry run before approving the `crates-io` deployment. The job
rechecks the tag, version, CI and protection rules before requesting a
temporary credential. Check crates.io and docs.rs after upload.
