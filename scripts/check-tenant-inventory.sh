#!/usr/bin/env bash
# Tenant data inventory guard (ADR 0035 slice 0): every Neo4j label or Postgres table this service names must have a
# row in docs/tenant-data-inventory.md, so export and deletion (ADR 0035 §3–§4) never miss a record type.
# Usage: scripts/check-tenant-inventory.sh [--list]
# shortcut: the same script is copied into each service; move it into shared tooling once it exists.
set -euo pipefail
cd "$(dirname "$0")/.."
inventory=docs/tenant-data-inventory.md

# Production source only: Git's file list (tracked and new, ignored files skipped), without vendored code, build
# output and tests (test fixtures may create throwaway labels).
sources() {
  git ls-files -co --exclude-standard -- '*.rs' '*.cypher' '*.sql' |
    grep -vE '(^|/)(vendor|output|target|tests)/|(^|/)(tests?|test_[^/]*|[^/]*_tests?|[^/]*_test_[^/]*)\.rs$' || true
}

names() {
  local files; files=$(sources)
  if grep -qilE 'create table' $(grep -E '\.sql$' <<<"$files" || echo /dev/null) 2>/dev/null; then
    # Postgres: tables from migrations.
    grep -hioE 'create table (if not exists )?[a-z_][a-z0-9_]*' $(grep -E '\.sql$' <<<"$files") |
      awk '{print tolower($NF)}'
  fi
  # Neo4j: labels in node patterns `(n:Label`, `(:Label`, `FOR (n:Label)` and `n:Label` in SET/WHERE/REMOVE.
  # Rust type annotations always have a space after the colon, so they never match.
  grep -hoE '\([a-z_][A-Za-z0-9_]*:[A-Z][A-Za-z0-9]+|\(:[A-Z][A-Za-z0-9]+|(SET|REMOVE|WHERE|AND|OR|NOT) [a-z_][A-Za-z0-9_]*:[A-Z][A-Za-z0-9]+' \
    $(grep -E '\.(rs|cypher)$' <<<"$files" || echo /dev/null) 2>/dev/null |
    grep -oE ':[A-Z][A-Za-z0-9]+$' | tr -d ':' | grep -vxE 'CASE|WHEN|THEN|ELSE|END|NULL|TRUE|FALSE' || true
}

found=$(names | sort -u)
if [[ "${1:-}" == "--list" ]]; then echo "$found"; exit 0; fi
[[ -f $inventory ]] || { echo "✗ $inventory is missing (ADR 0035 slice 0)" >&2; exit 1; }

# A name counts as listed when it is the first cell of a table row: | `Name` | …
listed=$(grep -oE '^\| *`[A-Za-z_][A-Za-z0-9_]*`' "$inventory" | grep -oE '`[^`]+`' | tr -d '`' | sort -u)
missing=$(comm -23 <(echo "$found") <(echo "$listed") | sed '/^$/d')
if [[ -n "$missing" ]]; then
  echo "✗ Not in $inventory (add a row: owner, ownership key, export, delete step):" >&2
  sed 's/^/  - /' <<<"$missing" >&2
  exit 1
fi
echo "Tenant data inventory passed ($(grep -c . <<<"$found") names)."
