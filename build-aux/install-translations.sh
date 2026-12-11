#!/usr/bin/env bash
# Compiles each translation listed in po/LINGUAS into
# <prefix>/share/locale/<lang>/LC_MESSAGES/piopio.mo.
set -euo pipefail
cd "$(dirname "$0")/.."
prefix=${1:-/app}
while read -r lang; do
    [[ -z $lang || $lang == \#* ]] && continue
    mkdir -p "$prefix/share/locale/$lang/LC_MESSAGES"
    msgfmt --check -o "$prefix/share/locale/$lang/LC_MESSAGES/piopio.mo" "po/$lang.po"
done < po/LINGUAS
