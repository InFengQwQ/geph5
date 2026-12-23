#!/usr/bin/env bash
# Merge upstream into a generated SYNC_BRANCH for review: keep the fork side of
# conflicts and list them in the PR so the sync can always be inspected and
# decided on. Never rewrite or reuse manual commits on SYNC_BRANCH.
set -euo pipefail

: "${SYNC_BRANCH:?SYNC_BRANCH is required}"
: "${UPSTREAM_BRANCH:?UPSTREAM_BRANCH is required}"
: "${FORK_BRANCH:?FORK_BRANCH is required}"
GUI_UPSTREAM_REPO="${GUI_UPSTREAM_REPO:-geph-official/gephgui-pkg}"

notes="${RUNNER_TEMP:-/tmp}/sync-notes.md"
: > "$notes"

git config user.name "github-actions[bot]"
git config user.email "41898282+github-actions[bot]@users.noreply.github.com"

if ! git remote get-url upstream >/dev/null 2>&1; then
  git remote add upstream "${UPSTREAM_URL:-https://github.com/${UPSTREAM_REPO}.git}"
fi
git fetch --no-tags upstream "$UPSTREAM_BRANCH"
upstream="upstream/$UPSTREAM_BRANCH"

# SYNC_BRANCH is generated. Refuse to overwrite a manual commit on the remote
# branch; only tips produced by this workflow may be replaced.
remote_tip="$(git ls-remote --heads origin "$SYNC_BRANCH" | awk 'NR == 1 {print $1}')"
if [ -n "$remote_tip" ]; then
  git fetch --no-tags origin "$SYNC_BRANCH" >/dev/null
  remote_subject="$(git log -1 --format=%s "$remote_tip")"
  case "$remote_subject" in
    "chore: sync upstream "*) ;;
    *)
      echo "Refusing to overwrite non-generated commit $remote_tip on $SYNC_BRANCH: $remote_subject" >&2
      exit 1
      ;;
  esac
fi

git switch -C "$SYNC_BRANCH"

# Keep the GUI package submodule on the latest stable upstream tag. The build
# derives its version prefix from that tag; geph5 itself is built from this repo.
gui_changed=false
gui_repo_url="https://github.com/${GUI_UPSTREAM_REPO}.git"
gui_tags="$(git ls-remote --tags --refs "$gui_repo_url" 'refs/tags/v*' || true)"
gui_tag="$(printf '%s\n' "$gui_tags" | awk '$2 !~ /-/ {sub("refs/tags/", "", $2); print $2}' | sort -V | tail -n 1)"
if [ -n "$gui_tag" ]; then
  gui_sha="$(git ls-remote "$gui_repo_url" "refs/tags/${gui_tag}^{}" | awk 'NR == 1 {print $1}')"
  if [ -z "$gui_sha" ]; then
    gui_sha="$(git ls-remote "$gui_repo_url" "refs/tags/${gui_tag}" | awk 'NR == 1 {print $1}')"
  fi
  gui_current="$(git rev-parse -q --verify "HEAD:third_party/gephgui-pkg" || true)"
  if [ -n "$gui_sha" ] && [ "$gui_sha" != "$gui_current" ]; then
    gui_changed=true
  fi
fi

count="$(git rev-list --count "HEAD..$upstream")"
{
  printf 'Sync `%s@%s`: **%s** new upstream commit(s).\n\n' \
    "${UPSTREAM_REPO:-upstream}" "$UPSTREAM_BRANCH" "$count"
  if [ "$count" -gt 0 ]; then
    printf '<details><summary>Upstream commits</summary>\n\n'
    git log -n 50 --format='- `%h` %s' "HEAD..$upstream"
    printf '\n</details>\n\n'
  fi
} > "$notes"
if [ "$gui_changed" = true ]; then
  printf '### GUI package sync\n\nUpdated `third_party/gephgui-pkg` to upstream `%s` (`%s`).\n\n' "$gui_tag" "$gui_sha" >> "$notes"
fi

# A conflict here is expected; the conflict policy below settles it.
git merge --no-commit --no-ff "$upstream" || true

if [ "$count" -gt 0 ] && ! git rev-parse -q --verify MERGE_HEAD >/dev/null; then
  echo "Merge of $upstream did not start; refusing to report success." >&2
  exit 1
fi

conflicts="$(git diff --name-only --diff-filter=U || true)"
if [ -n "$conflicts" ]; then
  {
    printf '### Conflicts kept on the fork side\n\n'
    printf 'Upstream changes to these files were not applied. Review them before merging.\n\n'
    while IFS= read -r file; do
      printf -- '- `%s`\n' "$file"
    done <<< "$conflicts"
    printf '\n'
  } >> "$notes"

  while IFS= read -r file; do
    mode="$(git ls-tree HEAD -- "$file" | awk '{print $1}')"
    if [ "$mode" = "160000" ]; then
      sha="$(git rev-parse -q --verify "HEAD:$file")"
      git update-index --add --cacheinfo "160000,$sha,$file"
    elif [ -n "$mode" ]; then
      git checkout --ours -- "$file"
      git add -- "$file"
    else
      git rm -q -f -- "$file"
    fi
  done <<< "$conflicts"
fi

git add -A
if [ "$gui_changed" = true ]; then
  git update-index --add --cacheinfo "160000,$gui_sha,third_party/gephgui-pkg"
fi

# Upstream should not ship binaries. Catch anything the merge added, changed, or
# renamed, including the common Unix library and archive extensions.
binaries="$(git diff --cached --name-only --diff-filter=ACMR |
  grep -Ei '\.(exe|dll|so|dylib|jar|zip|7z|tar|gz|pak|node|bin)$' || true)"
if [ -n "$binaries" ]; then
  {
    printf '### Binaries are not allowed\n\n'
    printf 'Remove these paths or put them in a GitHub Release instead.\n\n'
    while IFS= read -r file; do
      printf -- '- `%s`\n' "$file"
    done <<< "$binaries"
    printf '\n'
  } >> "$notes"
  echo "Binaries left after the merge:" >&2
  echo "$binaries" >&2
  exit 1
fi

lfs_pointers="$(git grep --cached -lE '^version https://git-lfs\.github\.com/spec/v1' || true)"
if [ -n "$lfs_pointers" ]; then
  {
    printf '### LFS pointers are not allowed\n\n'
    while IFS= read -r file; do
      printf -- '- `%s`\n' "$file"
    done <<< "$lfs_pointers"
    printf '\n'
  } >> "$notes"
  echo "LFS pointers left after the merge:" >&2
  echo "$lfs_pointers" >&2
  exit 1
fi

# A merge commit is a real sync even when the resolved tree matches HEAD: every
# upstream edit may have been kept on the fork side. Record the merge so the
# same commits are not silently dropped and retried forever; the PR notes list
# any conflicts that made the tree unchanged.
if git rev-parse -q --verify MERGE_HEAD >/dev/null; then
  if git diff --cached --quiet; then
    printf 'Resolved tree matches the fork tip; this merge only records upstream ancestry (see conflicts above).\n\n' >> "$notes"
  fi
  git commit --allow-empty -q -m "chore: sync upstream $(date -u +%Y-%m-%d)"
  git push --force-with-lease origin "$SYNC_BRANCH"
  echo "changed=true" >> "${GITHUB_OUTPUT:-/dev/null}"
elif [ "$gui_changed" = true ]; then
  git commit -q -m "chore: sync upstream $(date -u +%Y-%m-%d)"
  git push --force-with-lease origin "$SYNC_BRANCH"
  echo "changed=true" >> "${GITHUB_OUTPUT:-/dev/null}"
else
  printf 'Nothing to merge: upstream is already merged into the fork.\n' >> "$notes"
  echo "changed=false" >> "${GITHUB_OUTPUT:-/dev/null}"
fi

cat "$notes" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
