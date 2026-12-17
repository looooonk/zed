# Zed with a PDF viewer

This is a personal fork of [Zed](https://github.com/zed-industries/zed) that adds a native PDF viewer.
Builds are for macOS on Apple Silicon only.

This branch, `fork-ci`, is the repository's default branch. It has no Zed history and holds only the
release automation. The editor code lives on the `pdf-viewer` branch.

## How releases are made

- `pdf-viewer` is an upstream stable tag plus our commits. `crates/pdf_viewer/UPSTREAM_BASE` names that tag.
- `.github/workflows/build.yml` runs every 6 hours and on demand. It looks up the latest upstream stable
  release (for example `v0.233.10`). If the release `pdf-v0.233.10` does not exist yet, or `pdf-viewer` has
  new commits since that release was built (each release records the commit in its notes), it:
  1. builds the source tree in the runner with `scripts/prepare-source.sh` (shallow fetches only). If the
     branch is based on that tag, it is used as is. Otherwise the diff `UPSTREAM_BASE..pdf-viewer`, minus
     `Cargo.lock`, is applied onto the new tag with `git apply --3way`. The one-line insertions in
     `crates/zed/Cargo.toml` and `crates/zed/src/main.rs` use a union merge, so upstream adding its own
     line at the same spot is not a conflict. This step also runs on a Linux runner first, so conflicts
     are reported without spending macOS time;
  2. runs upstream's `script/bundle-mac`, unmodified, on a `macos-26` runner
     (its default Xcode has the macOS 26 SDK that upstream requires). Without signing secrets it
     ad-hoc signs and skips notarization. `ZED_UPDATE_EXPLANATION` is set, which turns off Zed's own updater;
  3. adds `libpdfium.dylib` to `Zed.app/Contents/Frameworks`, ad-hoc signs and verifies the bundle, and
     smoke tests it (`scripts/package-mac.sh`);
  4. publishes `Zed-PDF-v0.233.10-aarch64.zip` (and `.dmg`), their `.sha256` files and `build-id.txt` as
     release `pdf-v0.233.10`, tagged on the `fork-ci` commit.
- Nothing is ever pushed to the repository, so `GITHUB_TOKEN` never has to touch workflow files.
  Release tags start with `pdf-`, never `v`, so upstream's workflows are not triggered.

To run it by hand: Actions > Build Zed with PDF viewer > Run workflow. `tag` builds a specific upstream
stable tag. `force` rebuilds and replaces an existing release even when nothing changed.

## Install

```sh
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/looooonk/zed/fork-ci/scripts/zed-pdf-update)" zed-pdf-update --install-launch-agent
```

This command:
- replaces `/Applications/Zed.app` and keeps the old app in `~/Library/Caches/zed-pdf-update/Zed.app.previous`;
- installs the command `~/.local/bin/zed-pdf-update`;
- links `~/.local/bin/zed` to the bundled CLI, unless a `zed` link to the app already exists (like
  Zed's own installer does);
- installs the LaunchAgent described below. Leave out `--install-launch-agent` if you do not want it.

The app is the stable channel, so it uses your normal Zed settings and data. If Zed came from Homebrew,
run `brew uninstall --cask zed` first (without `--zap`), or a later `brew upgrade` puts official Zed back.

The app is ad-hoc signed, not notarized. If you download the zip or dmg with a browser instead, run
`xattr -dr com.apple.quarantine /Applications/Zed.app` after installing.

## Using the viewer

Open a `.pdf` from the project panel or the file finder. The view reloads when the file changes on disk
(for example after a LaTeX build) and keeps its zoom and position.

- `cmd-f` opens Zed's search bar. Case, whole-word and regex options work, `enter`/`shift-enter` or
  `cmd-g`/`cmd-shift-g` step through matches. Words split by a hyphen at a line break are found whole.
- `cmd-=`/`cmd--` zoom, `cmd-0` fits the width, `cmd-shift-0` fits a page, `cmd-1` is actual size.
  `cmd`+scroll and pinch zoom around the pointer.
- `left`/`right` go to the previous/next page, `home`/`end` (or `cmd-up`/`cmd-down`) to the first/last,
  `space`/`shift-space` scroll by a screen.
- Drag to select text, double-click for a word, triple-click for a line, `shift`-click to extend.
  Dragging past the edge of the view scrolls it. `cmd-c` copies, `cmd-a` selects all, and right-click
  offers both.

To see how long opening, the first paint, text extraction and searches take, quit Zed and start it with
`ZED_LOG=pdf_viewer=debug /Applications/Zed.app/Contents/MacOS/zed`. The times go to
`~/Library/Logs/Zed/Zed.log`.

## Updates

Zed's built-in updater is compiled out. "Check for Updates" points to `zed-pdf-update` instead.

The LaunchAgent runs `zed-pdf-update --yes --if-not-running` at login and daily at 12:00. If Zed is running,
it skips the update and shows a notification. The log is in `~/Library/Logs/zed-pdf-update.log`.

```sh
zed-pdf-update --check                   # show installed and latest builds
zed-pdf-update                           # update now (asks first; --yes to skip)
zed-pdf-update --uninstall-launch-agent  # stop automatic updates
```

To roll back, remove the LaunchAgent first, then:

```sh
rm -rf /Applications/Zed.app
mv ~/Library/Caches/zed-pdf-update/Zed.app.previous /Applications/Zed.app
```

## When a build fails

GitHub emails you when a scheduled run fails. A failed upstream tag and `pdf-viewer` commit pair is not
retried on later schedules (for up to a week); pushing to `pdf-viewer`, a new upstream release, or
running the workflow with `force` retries it. Use `force` after a failure that was not your code's fault,
such as a network error.

If the "Check that pdf-viewer applies" step says "rebase needed", it lists the conflicted files and shows
the conflicts. Rebase `pdf-viewer` onto the new tag:

```sh
git fetch --depth 1 upstream refs/tags/v0.234.0:refs/tags/v0.234.0
git switch pdf-viewer
git rebase --onto v0.234.0 v0.233.10      # new tag, then the old UPSTREAM_BASE
# On conflicts: fix the files, `git add` them, `git rebase --continue`.
# For Cargo.lock, take upstream's copy: `git checkout --ours Cargo.lock`.
echo v0.234.0 > crates/pdf_viewer/UPSTREAM_BASE
cargo check -p zed                        # also adds our dependencies to Cargo.lock
git commit -am "Rebase onto v0.234.0"
git push --force-with-lease origin pdf-viewer
```

The next scheduled run retries, because the branch has a new commit. You can also run the workflow by
hand. Compile errors after an upstream API change are fixed the same way.

Notes for the `pdf-viewer` branch:
- `Cargo.lock` is not carried to newer tags, so pin crates whose API must not move, e.g.
  `pdfium-render = "=0.9.7"`.
- `bundle-mac` runs `script/generate-licenses`, which fails if a new dependency has a license that
  `script/licenses/zed-licenses.toml` does not accept. New crates should use `publish.workspace = true`.
- The app loads PDFium from `<exe dir>/../Frameworks/libpdfium.dylib` (override:
  `ZED_PDFIUM_LIBRARY_PATH`). The PDFium build is `PDFIUM_VERSION` in `build.yml`.

## One-time GitHub setup

1. Push this branch: `git push origin fork-ci`, and push `pdf-viewer`.
2. Settings > General > Default branch: choose `fork-ci`. Scheduled workflows only run on the default
   branch, so only `build.yml` runs.
3. Actions tab: enable workflows ("I understand my workflows, go ahead and enable them"). Forks start with
   Actions disabled.
4. Actions > Build Zed with PDF viewer > Run workflow, once, to check that everything works.
5. Do not push or "Sync fork" the fork's `main` branch: pushes to `main` trigger upstream's workflows. You
   can delete `main`.

GitHub disables schedules in public repositories after 60 days without activity. The workflow re-enables
itself on every scheduled run. If it gets disabled anyway, enable it again in the Actions tab.
