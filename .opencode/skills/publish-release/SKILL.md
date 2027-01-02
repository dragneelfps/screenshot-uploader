---
name: Publish Release
description: Validate and publish a Screenshot Uploader release to GitHub. Use when the user asks to create, tag, ship, or publish a release, or asks why a release cannot be published.
---

# Publish Release

Publishes a Windows release of Screenshot Uploader by validating the repository, then pushing an immutable version tag. The tag triggers `.github/workflows/release.yml`, which builds the configured NSIS installer with configured OAuth secrets (repository-level or `production` environment) and creates the GitHub Release.

## Scripts

Run all commands from the repository root on Windows.

- `scripts/validate-release.ps1` — read-only release preflight. Accepts optional `-Version 0.3.0` and `-Repo owner/name`; defaults to the version in `package.json` and the repository detected by `gh`.
- `scripts/generate-release-notes.ps1` — builds the release summary from commits between the previous merged `v*` tag that has a published GitHub Release and the target ref. A tag left by a failed release is not counted as the previous release; if the GitHub Release list cannot be queried it falls back to the newest merged tag. Commit subjects and scopes are escaped as literal Markdown, and contributors are resolved to GitHub handles through the GitHub CLI/API (omitted if the lookup is unavailable) rather than read from git author names or emails. Used by the preflight, the publish preview, and the release GitHub Action. Supports `-Version`, `-ToRef`, `-OutputPath`, and `-Repo`. Without `-OutputPath` it prints Markdown to stdout.
- `scripts/publish-release.ps1` — re-runs the full preflight, previews the generated release summary, and is dry-run by default. With `-Execute`, creates an annotated tag and pushes only that tag without force.

## Guardrails

- Never print, echo, log, or ask the user to paste OAuth secret values.
- Never bypass a failed validation. Fix the cause or stop and report it.
- Never force-push, move, reuse, or overwrite a release tag. Published tags are immutable.
- Never reuse a version that has an existing tag or GitHub Release; publish a new patch version instead.
- The target version must be newer than the previous merged release tag, and there must be at least one commit since that tag.
- Do not retry a failed release by retagging the same version. Fix on `main`, bump the patch version, and publish the next version.
- Only publish from `main` after a matching `origin/main`, clean working tree, and green CI for the exact HEAD commit.
- Use `-Execute` only after the user has explicitly asked to publish/create the release.

## Target version

1. If the user names a version, normalize `v0.3.0` or `0.3.0` to `0.3.0`.
2. Otherwise use the version already in `package.json`.
3. If the requested version differs from the current files, perform a separate version-bump commit first:
   - Run `npm.cmd version <version> --no-git-tag-version` (use `npm` on macOS/Linux) to update `package.json` and both version fields in `package-lock.json`.
   - Update the `[package]` version in `src-tauri/Cargo.toml`.
   - Update `version` in `src-tauri/tauri.conf.json`.
   - Run `cargo check --manifest-path src-tauri/Cargo.toml` so `src-tauri/Cargo.lock` records the new package version.
   - Commit the bump to `main`, push, and wait for the Windows CI run on that commit to pass.
   - Do not create a tag in the version-bump commit.

## Workflow

### 1. Run the release preflight

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\validate-release.ps1
```

Pass `-Version 0.3.0` when publishing a version other than the current `package.json` value.

The preflight verifies:

- Git is on `main`, the working tree is clean, and `HEAD` equals `origin/main` after fetch.
- `package.json`, both `package-lock.json` version fields, `src-tauri/Cargo.toml`, the root `screenshot-uploader` entry in `src-tauri/Cargo.lock`, and `src-tauri/tauri.conf.json` all match the target version.
- The target version is newer than the previous merged release tag, at least one commit exists since that tag, and the Markdown release summary generates successfully.
- Required workflows, Tauri config, and build script exist.
- The release workflow references `secrets.SU_GOOGLE_CLIENT_ID` and `secrets.SU_GOOGLE_CLIENT_SECRET`.
- GitHub CLI is authenticated and can access the repository.
- The `production` environment exists.
- Both OAuth secret names exist at repository level or in the `production` environment. Values are never read or printed.
- Neither a local tag, remote tag, nor GitHub Release exists for `v<version>`.
- A completed, successful Windows CI run exists for the exact HEAD commit.

If any check fails, stop and report the failing check plus the smallest corrective action. Do not tag.

### 2. Preview the release summary and publication (dry run)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\publish-release.ps1 -Version 0.3.0
```

Without `-Execute`, this re-runs validation, prints the generated Markdown release summary, and prints the version/repository without creating or pushing anything.

The summary is generated from `git log --no-merges` between the previous merged `v*` tag with a published GitHub Release and `HEAD`. Commits are grouped into Features, Fixes, Performance, Refactoring, Documentation, Tests, Build and CI, and Other Changes using their Conventional Commit prefix. It includes short commit links, GitHub contributor handles when they can be resolved, and a compare link. If there is no previous published release, the whole history is summarized as the initial release.

To preview only the summary, run:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\generate-release-notes.ps1 -Version 0.3.0
```

Show the generated summary to the user in the final report.

### 3. Publish the tag

After validation passes and the user has requested publication:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\publish-release.ps1 -Version 0.3.0 -Execute
```

The script:

1. Re-runs full preflight immediately before tagging.
2. Creates annotated tag `v<version>` at `HEAD`.
3. Pushes only `refs/tags/v<version>` to `origin` with no force.
4. Removes the newly created local tag if the push is rejected.
5. Waits up to 60 seconds to find the `Release` workflow run and prints its ID and URL.

Do not create tags manually when this skill is being followed.

### 4. Watch the release workflow

Use the run ID printed by the publish script:

```powershell
gh run watch <run-id> --repo <owner/repo> --exit-status
```

The Windows release build can take 20–30 minutes from a cold cache. If the environment is long-running, use the harness background capability instead of blocking or repeatedly polling. While it runs, report the tag and run URL to the user.

The workflow:

- Runs a secretless gate job that checks out full Git history and tags (`fetch-depth: 0`), validates tag format and version consistency, verifies the tagged commit is reachable from `origin/main`, and confirms the release workflow/scripts on the tag match `origin/main`.
- Confirms a successful Windows CI run exists for the exact tagged commit before the build job can enter the protected `production` environment. Releases only deploy from `v*` tags and require maintainer approval of the `production` environment deployment.
- Verifies release secrets are configured.
- Runs frontend and Rust validation before bundling: `npm run check`, `npm run build`, `cargo fmt --all -- --check`, `cargo test --locked`, and `cargo clippy --all-targets --locked -- -D warnings`.
- Builds the NSIS installer with production OAuth credentials.
- Passes the workflow token to `generate-release-notes.ps1` so it can identify the previous published GitHub Release and write `release-notes.md`.
- Publishes `Screenshot-Uploader-Setup-<version>.exe`, `screenshot-uploader-<version>.exe`, and `SHA256SUMS.txt`.
- Publishes with the preinstalled GitHub CLI: `gh release create <tag> <assets...> --title ... --notes-file release-notes.md --verify-tag`. This replaces GitHub's automatic commit-list notes with the generated summary and requires no third-party release action.

### 5. Verify the published release

After the workflow succeeds:

```powershell
gh release view v0.3.0 --repo <owner/repo> --json url,isDraft,isPrerelease,assets,body
```

Confirm:

- Release URL exists.
- `isDraft` is `false` and `isPrerelease` is `false`.
- The release body starts with `## Release Summary` and references the previous release tag or "Initial release".
- Assets include:
  - `Screenshot-Uploader-Setup-<version>.exe`
  - `screenshot-uploader-<version>.exe`
  - `SHA256SUMS.txt`
- The release workflow conclusion is `success`.

Report the tag, commit, release URL, workflow run URL, asset names, and the generated release summary. Do not install the release or sign in to a Google account unless the user separately asks for smoke testing.

## Failure handling

| Failure | Action |
|---|---|
| Dirty working tree | Commit or stash changes, push, and wait for CI. |
| Not on `main` or `HEAD != origin/main` | Switch to `main`, pull/merge, push, and wait for CI. |
| Version mismatch | Align all six version values and commit; run `cargo check` to refresh `Cargo.lock`. |
| CI missing, queued, or failed | Wait for or fix CI on `main`; never tag a failing commit. |
| Missing secret | Ask the user to configure `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` as repository secrets or `production` environment secrets. Never request the values in chat. |
| Tag or release already exists | Stop. Publish a new patch version; do not delete or move the existing tag. |
| Version is not newer than the previous tag | Bump to a higher semantic version before publishing. |
| No commits since the previous release | There is nothing new to release. Do not tag until new commits are on `main`. |
| Release summary is missing or wrong | Run `generate-release-notes.ps1` directly, inspect the previous-tag selection and commit range, and fix the script before tagging. |
| Tag push rejected | Leave the remote untouched. The script cleans up the local tag. Diagnose permissions/protection and retry only if the tag was not created remotely. |
| Release workflow fails after tag push | Inspect with `gh run view <run-id> --log-failed` (redact secrets), fix on `main`, bump the patch version, and publish the next tag. The failed tag is not treated as the previous published release by the summary generator. Do not retag the failed version. |
| Release assets missing | Treat the workflow as failed and follow the previous row. |

## Useful commands

```powershell
gh run list --repo <owner/repo> --workflow ci.yml --limit 5
gh run list --repo <owner/repo> --workflow release.yml --limit 5
gh run view <run-id> --repo <owner/repo> --log-failed
gh release list --repo <owner/repo> --limit 10
```

Repository: `dragneelfps/screenshot-uploader` (public). Default branch: `main`. Release workflow: `.github/workflows/release.yml`.
