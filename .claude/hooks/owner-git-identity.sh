#!/usr/bin/env bash
# Commit as the person running the session, never as Claude (see CLAUDE.md,
# Commits). Cloud sessions start with git set to "Claude"; this sets it to the
# session owner's own identity, taken from their earlier commits on main, so no
# name or email is stored in this public repository. Anyone without commits on
# main, or a session that does not say whose it is, is left unchanged.
set -u
email="${CLAUDE_CODE_USER_EMAIL:-}"
[ -n "$email" ] || exit 0
cd "${CLAUDE_PROJECT_DIR:-.}" 2>/dev/null || exit 0
git rev-parse --git-dir >/dev/null 2>&1 || exit 0

ref=origin/main
git rev-parse --verify -q "$ref" >/dev/null || git fetch -q origin main 2>/dev/null
git rev-parse --verify -q "$ref" >/dev/null || ref=HEAD

name=$(git log --format=$'%ae\t%an' "$ref" 2>/dev/null \
  | awk -F'\t' -v e="$email" 'tolower($1) == tolower(e) && $2 != "Claude" { print $2; exit }')
[ -n "$name" ] || exit 0

git config user.name "$name"
git config user.email "$email"
