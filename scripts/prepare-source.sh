#!/usr/bin/env bash
# Build the source tree for a PDF fork release: an upstream Zed tag plus the
# changes on the fork's pdf-viewer branch.
#
# Usage: scripts/prepare-source.sh <upstream_tag> <out_dir>
#
# The pdf-viewer branch is "upstream tag + our commits". The tag it is based on
# is recorded in crates/pdf_viewer/UPSTREAM_BASE on that branch. If that base is
# the requested tag, the branch is checked out as is. Otherwise the diff
# BASE..pdf-viewer (without Cargo.lock) is applied with `git apply --3way` on top
# of the requested tag. Cargo resolves the added dependencies at build time.
#
# Only shallow fetches are used, because Zed's history is large.
#
# Environment overrides (mostly for testing):
#   UPSTREAM_REMOTE_URL  default: https://github.com/zed-industries/zed
#   FORK_REMOTE_URL      default: https://github.com/looooonk/zed (a local path works)
#   FORK_BRANCH          default: pdf-viewer
#
# When GITHUB_OUTPUT is set, base_tag, fork_sha and mode are written to it.

set -euo pipefail

UPSTREAM_REMOTE_URL="${UPSTREAM_REMOTE_URL:-https://github.com/zed-industries/zed}"
FORK_REMOTE_URL="${FORK_REMOTE_URL:-https://github.com/looooonk/zed}"
FORK_BRANCH="${FORK_BRANCH:-pdf-viewer}"
BASE_FILE="crates/pdf_viewer/UPSTREAM_BASE"

die() {
    echo "error: $*" >&2
    if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
        echo "::error title=prepare-source::$*"
    fi
    exit 1
}

if [[ $# -ne 2 ]]; then
    echo "usage: $0 <upstream_tag> <out_dir>" >&2
    exit 2
fi

tag="$1"
out_dir="$2"
tag_re='^v[0-9]+\.[0-9]+\.[0-9]+(-pre)?$'

[[ "$tag" =~ $tag_re ]] || die "'$tag' does not look like an upstream release tag (e.g. v0.233.10)"
[[ "$FORK_BRANCH" =~ ^[A-Za-z0-9._/-]+$ ]] || die "invalid FORK_BRANCH '$FORK_BRANCH'"

if [[ -e "$out_dir" ]] && [[ -n "$(ls -A "$out_dir" 2>/dev/null)" ]]; then
    die "output directory '$out_dir' exists and is not empty"
fi
mkdir -p "$out_dir"
cd "$out_dir"

git init -q
git config advice.detachedHead false
git remote add upstream "$UPSTREAM_REMOTE_URL"
git remote add fork "$FORK_REMOTE_URL"

fork_ref="refs/remotes/fork/$FORK_BRANCH"
echo "Fetching $FORK_BRANCH from $FORK_REMOTE_URL (depth 1)"
git fetch --quiet --depth 1 --no-tags fork "+refs/heads/$FORK_BRANCH:$fork_ref" ||
    die "could not fetch branch '$FORK_BRANCH' from $FORK_REMOTE_URL"
fork_sha="$(git rev-parse "$fork_ref^{commit}")"

base="$(git show "$fork_ref:$BASE_FILE" 2>/dev/null | tr -d '[:space:]')" ||
    die "$BASE_FILE is missing on $FORK_BRANCH"
[[ "$base" =~ $tag_re ]] || die "$BASE_FILE on $FORK_BRANCH contains '$base', which is not an upstream tag"

# Catch a stale UPSTREAM_BASE (branch rebased but the file not updated): the
# version in crates/zed/Cargo.toml on the branch must match the base tag.
fork_version="$(git show "$fork_ref:crates/zed/Cargo.toml" | sed -n 's/^version = "\([^"]*\)".*/\1/p' | head -n 1)"
expected_version="${base#v}"
expected_version="${expected_version%-pre}"
if [[ "$fork_version" != "$expected_version" ]]; then
    die "$BASE_FILE says $base, but crates/zed/Cargo.toml on $FORK_BRANCH has version '$fork_version'. Update $BASE_FILE to the tag the branch is really based on."
fi

echo "$FORK_BRANCH is at $fork_sha, based on upstream $base"

if [[ "$base" == "$tag" ]]; then
    echo "Base equals the requested tag: using $FORK_BRANCH as is"
    git checkout -q --detach "$fork_sha"
    mode="checkout"
else
    echo "Fetching upstream tags $base and $tag (depth 1)"
    git fetch --quiet --depth 1 --no-tags upstream \
        "+refs/tags/$base:refs/tags/$base" \
        "+refs/tags/$tag:refs/tags/$tag" ||
        die "could not fetch tags $base and $tag from $UPSTREAM_REMOTE_URL"

    patch_file="$(git rev-parse --absolute-git-dir)/pdf-viewer.patch"
    git diff --binary "refs/tags/$base^{commit}" "$fork_sha" -- . ':(exclude)Cargo.lock' >"$patch_file"
    [[ -s "$patch_file" ]] || die "$FORK_BRANCH has no changes relative to $base"

    echo "Changes on $FORK_BRANCH relative to $base (Cargo.lock is not applied):"
    git --no-pager diff --stat=120 "refs/tags/$base^{commit}" "$fork_sha"

    git checkout -q --detach "refs/tags/$tag^{commit}"

    # These files only get one-line insertions (a dependency, an init call). Upstream
    # often adds its own line at the same spot, which a normal 3-way merge reports as a
    # conflict; a union merge keeps both lines. A real clash, such as upstream changing
    # the neighboring line, then fails at compile time instead of here. The keymap JSON
    # is deliberately not listed: a union merge there could silently duplicate keys.
    info_dir="$(git rev-parse --absolute-git-dir)/info"
    mkdir -p "$info_dir"
    printf '%s merge=union\n' crates/zed/Cargo.toml crates/zed/src/main.rs >>"$info_dir/attributes"

    echo "Applying the patch onto $tag with git apply --3way"
    apply_log="$(mktemp)"
    if ! git apply --3way --whitespace=nowarn "$patch_file" >"$apply_log" 2>&1; then
        cat "$apply_log" >&2
        rm -f "$apply_log"
        conflicts="$(git diff --name-only --diff-filter=U)"
        {
            echo
            echo "=================================================================="
            echo "The $FORK_BRANCH changes (based on $base) do not apply cleanly to $tag."
            if [[ -n "$conflicts" ]]; then
                echo "Conflicted files:"
                while IFS= read -r file; do
                    echo "  $file"
                done <<<"$conflicts"
                echo
                echo "Conflicts (truncated):"
                # Applied files are staged by --3way, so this shows only the conflicts.
                git --no-pager diff | head -n 300
            else
                echo "git apply failed before producing a merge; see the output above."
            fi
            echo
            echo "To fix: rebase $FORK_BRANCH onto $tag locally, resolve the conflicts,"
            echo "write $tag to $BASE_FILE, push the branch, then re-run the workflow."
            echo "=================================================================="
        } >&2
        if [[ -n "$conflicts" ]]; then
            die "rebase needed: $FORK_BRANCH (based on $base) conflicts with $tag in: $(echo "$conflicts" | paste -sd ' ' -)"
        fi
        die "rebase needed: $FORK_BRANCH (based on $base) does not apply to $tag"
    fi
    cat "$apply_log"
    rm -f "$apply_log"
    mode="patched"
fi

echo "Source tree ready in $(pwd): upstream $tag + $FORK_BRANCH@${fork_sha:0:12} (base $base, mode $mode)"

if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "base_tag=$base"
        echo "fork_sha=$fork_sha"
        echo "mode=$mode"
    } >>"$GITHUB_OUTPUT"
fi
