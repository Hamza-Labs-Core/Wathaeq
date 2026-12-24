#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Open the smaller copies in folder $1 with qpdf and poppler: nothing is wrong with them, and the
# text is the same as in the file they were made from.
set -euo pipefail
cd "$1"
fail() { echo "::error::$1" >&2; exit 1; }
tried=0
for file in *.pdf; do
  name=${file%.pdf}
  qpdf --check "$file" || fail "$name: qpdf finds something wrong"
  want=$(pdftotext -layout "$name.source" -)
  [ -n "$want" ] || fail "$name: no text to compare"
  [ "$(pdftotext -layout "$file" -)" = "$want" ] || fail "$name: pdftotext reads other text"
  pdftoppm -r 40 "$file" page 2> errors.txt
  [ ! -s errors.txt ] || { cat errors.txt; fail "$name: poppler complains"; }
  ls -l "$name.source" "$file"
  pdfimages -list "$file"
  tried=$((tried + 1))
done
[ "$tried" -eq 3 ] || fail "only $tried copies"
