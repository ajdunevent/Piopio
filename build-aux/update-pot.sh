#!/usr/bin/env bash
# Gathers every translatable text into po/piopio.pot, for translators.
#
# Texts are marked with gettext("…"), ngettext("…", "…", n) and
# pgettext("context", "…") in the Rust code; "{name}" places in them are
# filled in after translating and stay as they are. xgettext reads Rust well
# enough as C for these calls.

set -euo pipefail
cd "$(dirname "$0")/.."

grep -rl --include=*.rs -E '\b(n|p)?gettext\(' crates | grep -v '/tests/' | sort > po/POTFILES
# Lifetimes and apostrophes in comments look like broken C character
# constants to xgettext; those warnings are dropped.
xgettext \
    --language=C --from-code=UTF-8 \
    --keyword=gettext --keyword=ngettext:1,2 --keyword=pgettext:1c,2 \
    --add-comments=Translators \
    --package-name=Piopio --msgid-bugs-address=https://dev.dunevent.net/aj/Piopio/issues \
    --files-from=po/POTFILES --output=po/piopio.pot \
    2> >(grep -v "unterminated character constant" >&2)
# Existing translations take in the new texts.
while read -r lang; do
    [[ -z $lang || $lang == \#* ]] && continue
    msgmerge --quiet --update --backup=none "po/$lang.po" po/piopio.pot
done < po/LINGUAS
echo "po/piopio.pot: $(grep -c '^msgid ' po/piopio.pot) texts"
