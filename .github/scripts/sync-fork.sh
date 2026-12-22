#!/usr/bin/env bash
# Merge upstream into SYNC_BRANCH for review: keep the fork side of conflicts
# and list them in the PR so the sync can always be inspected and decided on.
set -euo pipefail

: "${SYNC_BRANCH:?SYNC_BRANCH is required}"
: "${UPSTREAM_BRANCH:?UPSTREAM_BRANCH is required}"
: "${FORK_BRANCH:?FORK_BRANCH is required}"

notes="${RUNNER_TEMP:-/tmp}/sync-notes.md"
: > "$notes"

git config user.name "github-actions[bot]"
git config user.email "41898282+github-actions[bot]@users.noreply.github.com"

if ! git remote get-url upstream >/dev/null 2>&1; then
  git remote add upstream "${UPSTREAM_URL:-https://github.com/${UPSTREAM_REPO}.git}"
fi
git fetch --no-tags upstream "$UPSTREAM_BRANCH"
upstream="upstream/$UPSTREAM_BRANCH"

git switch -C "$SYNC_BRANCH"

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

# Upstream should not ship binaries. Catch anything the merge added or changed.
binaries="$(git diff --cached --name-only --diff-filter=AM |
  grep -Ei '\.(exe|dll|jar|zip|pak|node)$' || true)"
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

if git diff --cached --quiet; then
  git merge --abort >/dev/null 2>&1 || true
  printf 'Nothing to merge: the fork already has every upstream change.\n' >> "$notes"
  echo "changed=false" >> "${GITHUB_OUTPUT:-/dev/null}"
else
  git commit -q -m "chore: sync upstream $(date -u +%Y-%m-%d)"
  git push --force origin "$SYNC_BRANCH"
  echo "changed=true" >> "${GITHUB_OUTPUT:-/dev/null}"
fi

cat "$notes" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
