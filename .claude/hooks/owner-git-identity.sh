#!/usr/bin/env bash
# Commit as the repository owner, never as Claude (see CLAUDE.md, Commits).
# The identity is read from git history at session start, so no name or
# email is stored in this public repository: the author of the root
# "Initial commit" on main, or else the latest author on main who is not Claude.
set -u
cd "${CLAUDE_PROJECT_DIR:-.}" 2>/dev/null || exit 0
git rev-parse --git-dir >/dev/null 2>&1 || exit 0

ref=origin/main
git rev-parse --verify -q "$ref" >/dev/null || git fetch -q origin main 2>/dev/null
git rev-parse --verify -q "$ref" >/dev/null || ref=HEAD

not_claude() { grep -viE $'^(claude|github)\t|\t(noreply@anthropic\\.com|noreply@github\\.com)$' | head -1; }

who=$(git log --max-parents=0 --format=$'%an\t%ae\t%s' "$ref" 2>/dev/null \
  | awk -F'\t' '$3 == "Initial commit" { print $1 "\t" $2 }' | not_claude)
[ -n "$who" ] || who=$(git log --format=$'%an\t%ae' "$ref" 2>/dev/null | not_claude)
[ -n "$who" ] || exit 0

git config user.name "${who%%$'\t'*}"
git config user.email "${who#*$'\t'}"
