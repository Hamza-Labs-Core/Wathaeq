#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Open the locked files in folder $1 with qpdf and poppler: each password opens them, nothing else
# does, and the text is the same as in the file they were made from.
set -euo pipefail
cd "$1"
tried=0
# The folder may belong to another user of the runner.
open=$(mktemp -d)/open.pdf
fail() { echo "::error::$1" >&2; exit 1; }

for file in *.pdf; do
  name=${file%.pdf}
  want=$(pdftotext -layout "$name.source" -)
  [ -n "$want" ] || fail "$name: no text to compare"
  for kind in user owner; do
    password=$(cat "$name.$kind")
    # Without a password of its own the file opens for everyone, or has only one.
    [ -n "$password" ] || [ "$name" = "limits-en" ] || [ "$name" = "limits-ar" ] || continue
    qpdf --check --password="$password" "$file" || fail "$name: qpdf refuses the $kind password"
    qpdf --decrypt --password="$password" "$file" "$open"
    qpdf --is-encrypted "$open" && fail "$name: still encrypted"
    [ "$(pdftotext -layout "$open" -)" = "$want" ] || fail "$name: qpdf reads other text"
    option=$([ "$kind" = user ] && echo -upw || echo -opw)
    [ "$(pdftotext -layout "$option" "$password" "$file" -)" = "$want" ] \
      || fail "$name: pdftotext reads other text with the $kind password"
    tried=$((tried + 1))
  done
  if [ -n "$(cat "$name.user")" ]; then
    for wrong in "" "wrong" "خطأ"; do
      if qpdf --check --password="$wrong" "$file" >/dev/null 2>&1; then
        fail "$name: qpdf opens it with a wrong password"
      fi
      if pdftotext -upw "$wrong" "$file" - >/dev/null 2>&1; then
        fail "$name: pdftotext opens it with a wrong password"
      fi
    done
  fi
  qpdf --show-encryption --password="$(cat "$name.user")" "$file"
done
[ "$tried" -eq 18 ] || fail "only $tried passwords tried"
echo "$tried passwords open their files"
