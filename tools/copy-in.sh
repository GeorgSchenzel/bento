#!/usr/bin/env bash
# A `copy` entry: replaces <dir>/<name> with the tar archive on stdin, whose
# single top-level entry is named <name>. With `if-missing`, a path that is
# there (a dangling link counts) stays as it is.
#
#   copy-in.sh <dir> <name> [if-missing]
set -eu
if [ "${3:-}" = if-missing ] && { [ -e "$1/$2" ] || [ -L "$1/$2" ]; }; then exit 0; fi
mkdir -p -- "$1"
rm -rf -- "$1/$2"
tar -x --no-same-owner -C "$1" -f -
