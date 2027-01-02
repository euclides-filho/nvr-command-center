#!/usr/bin/env bash
# Report how far the fork is behind the original project and whether a merge is clean.
# Changes no branch and no file in the checkout. Pushes nothing.
#
# Usage: check.sh [--target REF] [--base REF] [--trial]
#   --target  what to merge (default: newest stable vX.Y.Z tag of upstream)
#   --base    what to merge into (default: origin/main)
#   --trial   also merge in a throwaway worktree and run "cargo test" there.
#             This RUNS upstream code: read the diff first.
# Exit: 0 up to date or trial passed | 10 behind, merges clean | 11 behind, conflicts
#       12 trial failed | 13 trial not possible (conflicts need a decision) | 2 error
set -euo pipefail

# One byte order for both tools; the locale's order makes comm reject sort's output.
sort() { LC_ALL=C command sort "$@"; }
comm() { LC_ALL=C command comm "$@"; }
die() { echo "ERROR: $*" >&2; exit 2; }
trap 'echo "ERROR: line $LINENO failed" >&2; exit 2' ERR

target="" base="origin/main" trial=0
while [ $# -gt 0 ]; do
  case "$1" in
    --target) [ $# -ge 2 ] || die "--target needs a value"; target="$2"; shift 2 ;;
    --base)   [ $# -ge 2 ] || die "--base needs a value"; base="$2"; shift 2 ;;
    --trial)  trial=1; shift ;;
    *) die "unknown argument: $1" ;;
  esac
done

cd "$(git rev-parse --show-toplevel)"
git remote get-url upstream >/dev/null 2>&1 || die "no 'upstream' remote"

# Upstream tags go to refs/upstream-tags/, so they can never be pushed as the fork's own.
git fetch --quiet --no-tags upstream \
  '+refs/heads/*:refs/remotes/upstream/*' '+refs/tags/*:refs/upstream-tags/*' || die "fetch upstream failed"
git fetch --quiet --no-tags origin || die "fetch origin failed"

latest=$(git for-each-ref --format='%(refname:lstrip=2)' refs/upstream-tags/ \
  | { grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' || true; } | sort -V | tail -n 1)
if [ -z "$target" ]; then
  [ -n "$latest" ] || die "upstream has no vX.Y.Z tag; pass --target"
  target="$latest"
fi
# An upstream tag wins over a local tag with the same name.
if git rev-parse -q --verify "refs/upstream-tags/$target^{commit}" >/dev/null; then
  t=$(git rev-parse "refs/upstream-tags/$target^{commit}")
else
  t=$(git rev-parse -q --verify "$target^{commit}") || die "unknown target: $target"
fi
b=$(git rev-parse -q --verify "$base^{commit}") || die "unknown base: $base"
mb=$(git merge-base "$b" "$t") || die "no common history between $base and $target"

ver() { git show "$1:Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -n 1; }
echo "base:            $base $(git rev-parse --short "$b") (version $(ver "$b"))"
echo "target:          $target $(git rev-parse --short "$t") (version $(ver "$t"))"
echo "latest release:  ${latest:-none}"
echo "after target:    $(git rev-list --count "$t..upstream/main") commit(s) on upstream/main"
git log --format='  %h %s' "$t..upstream/main"

if git merge-base --is-ancestor "$t" "$b"; then
  echo "RESULT: UP TO DATE"
  exit 0
fi

echo "behind / ahead:  $(git rev-list --count "$b..$t") / $(git rev-list --count "$t..$b")"
echo "already holding the target:"
git for-each-ref --contains "$t" --format='  %(refname:short)' refs/heads refs/remotes/origin

echo; echo "== Upstream commits not in base"
git log --no-merges --format='%h %ad %an: %s' --date=short "$b..$t"

echo; echo "== Files changed on both sides (read these even if they merge cleanly)"
comm -12 <(git diff --name-only "$mb" "$b" | sort) <(git diff --name-only "$mb" "$t" | sort) | sed 's/^/  /'

echo; echo "== Upstream changes to sensitive files"
git diff --stat "$mb" "$t" -- .github install.sh launch_viewer.sh setup_keyboard_shortcut.sh snap \
  build.rs .cargo Cargo.toml src/auth_gateway.rs src/p2p.rs

echo; echo "== Packages in upstream's Cargo.lock that base does not have"
pk() { git show "$1:Cargo.lock" | sed -n 's/^name = "\(.*\)"/\1/p' | sort -u; }
comm -13 <(pk "$b") <(pk "$t") | sed 's/^/  /'

rc=0
out=$(git merge-tree --write-tree --name-only --no-messages "$b" "$t") || rc=$?
[ "$rc" -le 1 ] || die "git merge-tree failed ($rc)"
conflicts=$(printf '%s\n' "$out" | tail -n +2 | sed '/^$/d' | sort -u)
echo; echo "== Conflicts"
if [ -n "$conflicts" ]; then printf '%s\n' "$conflicts" | sed 's/^/  /'; else echo "  none"; fi

if [ "$trial" -eq 0 ]; then
  if [ "$rc" -eq 0 ]; then echo "RESULT: BEHIND, MERGES CLEAN (not compiled)"; exit 10; fi
  echo "RESULT: BEHIND, CONFLICTS"; exit 11
fi

# CHANGELOG.md does not affect the build, and Cargo.lock can be derived from the fork's file.
hard=$(printf '%s\n' "$conflicts" | { grep -vxE 'CHANGELOG\.md|Cargo\.lock|' || true; })
if [ -n "$hard" ]; then
  echo "RESULT: TRIAL NOT RUN, these conflicts need a decision: $(echo $hard)"
  exit 13
fi

cache="${XDG_CACHE_HOME:-$HOME/.cache}/nvr-sync-upstream"
mkdir -p "$cache/tmp"
wt=$(mktemp -d "$cache/trial.XXXXXX")
trap 'git worktree remove --force "$wt" >/dev/null 2>&1 || echo "WARNING: trial worktree left at $wt" >&2' EXIT
git worktree add --quiet --detach "$wt" "$b"
log="$cache/trial.log"
echo; echo "== Trial merge and tests (log: $log)"
# A separate target directory keeps the running viewer's target/release untouched.
export CARGO_TARGET_DIR="$cache/target" TMPDIR="$cache/tmp"
trc=0
(
  cd "$wt"
  git merge --no-commit --no-ff "$t" >/dev/null 2>&1 || true
  git rev-parse -q --verify MERGE_HEAD >/dev/null || { echo "merge did not start"; exit 1; }
  if printf '%s\n' "$conflicts" | grep -qx 'Cargo.lock'; then
    git show "$b:Cargo.lock" > Cargo.lock && cargo metadata --format-version 1 >/dev/null || exit 1
  fi
  cargo test --locked
) 2>&1 | tee "$log" || trc=$?
if [ "$trc" -eq 0 ] && grep -q '^test result: ok' "$log"; then
  echo "RESULT: TRIAL PASSED"; exit 0
fi
echo "RESULT: TRIAL FAILED"; exit 12
