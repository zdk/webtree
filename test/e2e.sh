#!/bin/sh
# End-to-end check against a real browser.
# Open test/one.html in the browser first, and keep its window active.
# Usage: test/e2e.sh <webtree binary> <browser>
set -eu
# A full path, because the script changes folder below.
webtree=$(cd "$(dirname "$1")" && pwd)/$(basename "$1") browser=$2
WEBTREE_DIR=$(mktemp -d)/web
export WEBTREE_DIR
step=start
trap 'test $? = 0 || { echo "FAILED at step: $step"; find "$WEBTREE_DIR" -type f | sort; cat "$WEBTREE_DIR/_text"; }' EXIT

step="snapshot"
"$webtree" "$browser"
cd "$WEBTREE_DIR"
grep -qx "webtree test one" _title
grep -q "one.html" _url
for file in primary_navigation/home_link main/welcome_heading main/inline_link \
    main/login_form/email_input main/login_form/nickname_input \
    main/login_form/sign_in_btn main/login_form/sign_in_btn_2; do
    test -f "$file"
done
grep -q "Plain paragraph with an inline link inside." _text
grep -q "two.html" primary_navigation/second_page_link

step="type, then click"
"$webtree" type main/login_form/email_input Ada Lovelace
grep -qx "value: Ada Lovelace" main/login_form/email_input
"$webtree" click main/login_form/sign_in_btn
grep -q "Hello, Ada Lovelace" _text

step="type over the old value"
"$webtree" type main/login_form/email_input Grace
grep -qx "value: Grace" main/login_form/email_input

step="follow a link"
"$webtree" click primary_navigation/second_page_link
grep -qx "webtree test two" _title
test -f main/back_to_one_link
test ! -e main/login_form

step="list tabs"
"$webtree" tab | grep -q "webtree test two"

step="go back"
"$webtree" click main/back_to_one_link
grep -qx "webtree test one" _title

step="a look-alike page in front"
# Keep the folder of this page, then move the browser to the same page at another address.
old=$(mktemp -d)/web
cp -R "$WEBTREE_DIR" "$old"
"$webtree" click primary_navigation/same_page_again_link
grep -q "again" _url
if WEBTREE_DIR=$old "$webtree" type "$old/main/login_form/email_input" Wrong; then
    echo "typed into a page the folder was not made from"
    exit 1
fi

step="open an address"
"$webtree" open "$(sed 's/one\.html.*/two.html/' _url)"
grep -qx "webtree test two" _title
if "$webtree" open --version; then
    echo "passed an option to the browser"
    exit 1
fi

echo "ok: $browser"
