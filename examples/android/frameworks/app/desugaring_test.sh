#!/bin/sh
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Checks that each APK has the desugared library as its last dex, and that it has every `j$` class
# that the app's dexes call instead of a `java.*` one.
set -eu
tmp=
rc=
for sig in 1 2 3 13 15; do eval "trap 'exit $((sig + 128))' $sig"; done
trap 'rc=$?; set +e; rm -rf "$tmp"; exit $rc' EXIT
tmp=$(mktemp -d)

for apk in "$@"; do
  dir="$tmp/$(basename "$apk")"
  mkdir "$dir"
  unzip -q "$apk" 'classes*.dex' -d "$dir"
  last=classes.dex
  n=2
  while [ -e "$dir/classes$n.dex" ]; do
    last="classes$n.dex"
    n=$((n + 1))
  done
  if ! grep -q -a 'Lj\$/time/LocalDate;' "$dir/$last" || grep -q -a -e 'Lkotlin/' -e 'Lcom/example/' "$dir/$last"; then
    echo "$apk: $last is not the desugared library on its own" >&2
    exit 1
  fi
  # Every `j$` class the app's dexes call must be in the library, which L8 trims to the min SDK.
  calls=0
  for dex in "$dir"/classes*.dex; do
    [ "$(basename "$dex")" = "$last" ] && continue
    grep -a -o 'Lj\$/[A-Za-z0-9_/$]*;' "$dex" | sort -u >"$tmp/classes" || true
    while read -r class; do
      calls=1
      if ! grep -q -a -F "$class" "$dir/$last"; then
        echo "$apk: $(basename "$dex") calls $class, which the desugared library does not have" >&2
        exit 1
      fi
    done <"$tmp/classes"
  done
  if [ "$calls" = 0 ]; then
    echo "$apk: no app dex calls the desugared library" >&2
    exit 1
  fi
done
