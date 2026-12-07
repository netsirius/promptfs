#!/usr/bin/env bash
# The promptfs GitHub Action (D-045): check, eval and diff, then one pull-request comment.
# Every step runs even when an earlier one fails, so the review shows all of it; the job fails
# at the end if any did.
set -uo pipefail

dir="${PROMPTFS_DIR:-.}"
work="${RUNNER_TEMP:-/tmp}/promptfs"
mkdir -p "$work"
failed=0
blocking=false

# ── install ─────────────────────────────────────────────────────────────────────────────
# Built from the action's own checkout, so the binary always matches the action's version.
# The CLI needs no server, so the server feature is left out.
if ! command -v promptfs >/dev/null 2>&1; then
  echo "::group::Install promptfs"
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}"
  cargo install --locked --quiet --no-default-features \
    --path "$GITHUB_ACTION_PATH/crates/promptfs" --root "$work/bin" || exit 2
  export PATH="$work/bin/bin:$PATH"
  echo "::endgroup::"
fi

# ── check ───────────────────────────────────────────────────────────────────────────────
echo "::group::promptfs check"
if ! promptfs check "$dir"; then failed=1; blocking=true; fi
echo "::endgroup::"

# ── eval ────────────────────────────────────────────────────────────────────────────────
if [ "${PROMPTFS_EVAL:-true}" = "true" ]; then
  echo "::group::promptfs eval"
  if ! promptfs eval "$dir" --junit "$work/eval.xml"; then failed=1; blocking=true; fi
  echo "::endgroup::"
fi

# ── diff ────────────────────────────────────────────────────────────────────────────────
if [ -n "${PROMPTFS_BASE:-}" ]; then
  echo "::group::promptfs diff against ${PROMPTFS_BASE:0:12}"
  base_tree="$work/base"
  rm -rf "$base_tree"
  # A shallow checkout lacks the base commit; fetch only that one.
  git cat-file -e "${PROMPTFS_BASE}^{commit}" 2>/dev/null \
    || git fetch --no-tags --quiet --depth=1 origin "$PROMPTFS_BASE"
  git worktree add --detach --quiet "$base_tree" "$PROMPTFS_BASE" || exit 2
  review="$work/review.md"
  if ! promptfs diff "$base_tree/$dir" "$dir" --markdown "$review"; then
    failed=1
    blocking=true
  fi
  git worktree remove --force "$base_tree"
  echo "::endgroup::"

  cat "$review" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
  echo "review=$review" >> "${GITHUB_OUTPUT:-/dev/null}"

  # ── comment ─────────────────────────────────────────────────────────────────────────
  # One comment per pull request, found by the marker diff writes on its first line and edited
  # in place, so a busy pull request does not collect one comment per push.
  if [ "${PROMPTFS_COMMENT:-true}" = "true" ] && [ -n "${PROMPTFS_PR:-}" ]; then
    repo="$GITHUB_REPOSITORY"
    existing=$(gh api "repos/$repo/issues/$PROMPTFS_PR/comments?per_page=100" --paginate \
      --jq '.[] | select(.body | startswith("<!-- promptfs-review -->")) | .id' 2>/dev/null | head -n1)
    if [ -n "$existing" ]; then
      method=PATCH url="repos/$repo/issues/comments/$existing"
    else
      method=POST url="repos/$repo/issues/$PROMPTFS_PR/comments"
    fi
    if ! posted=$(gh api -X "$method" "$url" --field "body=@$review" 2>&1); then
      echo "::warning::promptfs could not comment on the pull request (a fork's token cannot, \
or the workflow lacks pull-requests: write). The review is in the job summary. ${posted:0:200}"
    fi
  fi
fi

echo "blocking=$blocking" >> "${GITHUB_OUTPUT:-/dev/null}"
exit "$failed"
