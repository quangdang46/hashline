#!/usr/bin/env bash
# hashline e2e suite — happy cases + edge cases for every command.
#
# Usage:
#   bash scripts/e2e.sh [path-to-hashline-binary]
#   FILTER=ins bash scripts/e2e.sh          # only cases whose name matches
#   bash scripts/e2e.sh --list              # list case names, run nothing
#
# Adding a regression: append a `t "name" case_fn` block at the end and
# write the case as a function. Each case gets a fresh $WORK dir.
#
# Exit: 0 = all passed, 1 = at least one failure.

set -uo pipefail

HASHLINE="${1:-hashline}"
# ${1:-} throughout: bare $1 is unbound under `set -u` when run with no args.
if [ "${1:-}" = "--list" ] || [ "${1:-}" = "-l" ]; then
    LIST_ONLY=1
    HASHLINE="${2:-hashline}"
else
    LIST_ONLY=0
fi
case "$HASHLINE" in --list|-l) HASHLINE="hashline";; esac

PASS=0; FAIL=0; TOTAL=0; SKIP=0
FILTER="${FILTER:-}"
FAILED_NAMES=()
CURRENT=""
ROOT=$(mktemp -d)
WORK="$ROOT"
trap 'rm -rf "$ROOT"' EXIT

# ── Assertions ───────────────────────────────────────────────────────

_fail() {
    FAIL=$((FAIL + 1)); TOTAL=$((TOTAL + 1))
    FAILED_NAMES+=("$CURRENT: $1")
    echo "  ✗ $1"
    [ $# -gt 1 ] && printf '      expected: %s\n      actual:   %s\n' "$2" "$3"
}

_ok() { PASS=$((PASS + 1)); TOTAL=$((TOTAL + 1)); }

assert_eq() {
    if [ "$2" = "$3" ]; then _ok; else _fail "$1" "$2" "$3"; fi
}

assert_ne() {
    if [ "$2" != "$3" ]; then _ok; else _fail "$1" "different from '$2'"; fi
}

assert_contains() {
    # NOTE: grep reads the haystack from a here-string, not a printf
    # pipe: with `set -o pipefail`, `printf ... | grep -qF` fails when
    # grep matches early in a large output (grep exits, printf gets
    # SIGPIPE, the pipeline status is 141) even though the match was
    # found. The progress-on-read case (a ~600 KB read result with the
    # notifications at the top) hit exactly that.
    if grep -qF -- "$3" <<< "$2"; then _ok; else _fail "$1" "contains '$3'" "$2"; fi
}

assert_not_contains() {
    if grep -qF -- "$3" <<< "$2"; then _fail "$1" "does NOT contain '$3'" "$2"; else _ok; fi
}

assert_exit() {
    if [ "$2" = "$3" ]; then _ok; else _fail "$1" "exit $2" "exit $3"; fi
}

# assert_file <label> <path> <expected-content>
# Compares content ignoring trailing newlines — use for "what lines does the
# file hold". Use assert_file_exact when the trailing newline itself matters.
assert_file() {
    local actual expected
    actual=$(printf '%sx' "$(cat "$2" 2>/dev/null)"); actual=${actual%x}
    expected=$(printf '%sx' "$3"); expected=${expected%x}
    actual=${actual%$'\n'}; actual=${actual%$'\n'}
    expected=${expected%$'\n'}; expected=${expected%$'\n'}
    if [ "$expected" = "$actual" ]; then _ok; else _fail "$1" "$(printf '%q' "$expected")" "$(printf '%q' "$actual")"; fi
}

# assert_file_exact <label> <path> <expected-content>  (byte-exact, incl. newline)
assert_file_exact() {
    local actual
    actual=$(printf '%sx' "$(cat "$2" 2>/dev/null)"); actual=${actual%x}
    if [ "$3" = "$actual" ]; then _ok; else _fail "$1" "$(printf '%q' "$3")" "$(printf '%q' "$actual")"; fi
}

# ── Fixtures ─────────────────────────────────────────────────────────

# mk <name> <content> — write into the case's work dir, newline-terminated.
mk() { printf '%s\n' "$2" > "$WORK/$1"; }

# hash_of <file> <line> — current 4-char hash of a line, straight from `read`.
hash_of() {
    "$HASHLINE" read "$WORK/$1" 2>/dev/null \
        | awk -F'[:|]' -v n="$2" '$1==n {gsub(/ /,"",$2); print $2; exit}'
}

# anchor <file> <line> — "line:hash".
anchor() { printf '%s:%s' "$2" "$(hash_of "$1" "$2")"; }

# A hash that is guaranteed not to be the one on that line.
stale_hash_of() {
    local h; h=$(hash_of "$1" "$2")
    if [ "$h" = "0000" ]; then echo "0001"; else echo "0000"; fi
}

# ── Runner ───────────────────────────────────────────────────────────

run_case() {
    local name="$1" fn="$2"
    if [ -n "$FILTER" ] && ! printf '%s' "$name" | grep -qi -- "$FILTER"; then
        SKIP=$((SKIP + 1)); return
    fi
    CURRENT="$name"
    WORK="$ROOT/$(printf '%s' "$name" | tr -cs 'A-Za-z0-9' '_')"
    mkdir -p "$WORK"
    echo "── $name"
    "$fn"
}

t() {
    if [ "$LIST_ONLY" = "1" ]; then echo "$1"; return; fi
    run_case "$1" "$2"
}

# ═════════════════════════════════════════════════════════════════════
# read
# ═════════════════════════════════════════════════════════════════════

case_read_basic() {
    mk f.txt "alpha
beta
gamma"
    OUT=$("$HASHLINE" read "$WORK/f.txt")
    assert_exit "read exits 0" 0 $?
    assert_contains "read has header" "$OUT" "f.txt#"
    assert_contains "read shows line 1" "$OUT" "1:"
    assert_contains "read shows content" "$OUT" "|alpha"
    assert_eq "read line count" "3" "$(printf '%s\n' "$OUT" | grep -c '^[0-9]')"
}

case_read_json() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" read "$WORK/f.txt" --json)
    assert_exit "read --json exits 0" 0 $?
    assert_contains "json has path" "$OUT" '"path":'
    assert_contains "json has lines" "$OUT" '"lines":'
    assert_contains "json content a" "$OUT" '"content":"a"'
    assert_contains "json n=1" "$OUT" '"n":1'
}

case_read_empty_file() {
    : > "$WORK/empty.txt"
    OUT=$("$HASHLINE" read "$WORK/empty.txt" 2>&1)
    assert_exit "read empty exits 0" 0 $?
    assert_contains "read empty has header" "$OUT" "empty.txt#"
}

case_read_missing_file() {
    OUT=$("$HASHLINE" read "$WORK/nope.txt" 2>&1)
    assert_exit "read missing exits 1" 1 $?
    assert_contains "read missing errors" "$OUT" "ERR"
}

case_read_binary_file() {
    printf '\xff\xfe\x00\x01' > "$WORK/bin.dat"
    OUT=$("$HASHLINE" read "$WORK/bin.dat" 2>&1)
    assert_exit "read binary exits 1" 1 $?
    assert_contains "read binary errors" "$OUT" "ERR"
}

case_read_crlf() {
    printf 'a\r\nb\r\n' > "$WORK/crlf.txt"
    OUT=$("$HASHLINE" read "$WORK/crlf.txt" 2>&1)
    assert_exit "read CRLF exits 0" 0 $?
    assert_not_contains "CRLF stripped in anchors" "$OUT" $'\r'
}

case_read_unicode() {
    mk u.txt "café
nguyễn
日本"
    OUT=$("$HASHLINE" read "$WORK/u.txt" 2>&1)
    assert_exit "read unicode exits 0" 0 $?
    assert_contains "unicode preserved" "$OUT" "café"
    assert_contains "cjk preserved" "$OUT" "日本"
}

case_read_no_trailing_newline() {
    printf 'a\nb' > "$WORK/ntn.txt"
    OUT=$("$HASHLINE" read "$WORK/ntn.txt" 2>&1)
    assert_exit "read no-trailing-nl exits 0" 0 $?
    assert_eq "no-trailing-nl line count" "2" "$(printf '%s\n' "$OUT" | grep -c '^[0-9]')"
}

# ═════════════════════════════════════════════════════════════════════
# write / remove / rename
# ═════════════════════════════════════════════════════════════════════

case_write_new() {
    OUT=$("$HASHLINE" write "$WORK/new.txt" "hello" 2>&1)
    assert_exit "write new exits 0" 0 $?
    assert_contains "write new OK" "$OUT" "OK"
    assert_contains "write new reports lines" "$OUT" "lines=1"
    assert_file "write new content" "$WORK/new.txt" "hello"
}

case_write_existing_needs_force() {
    mk exists.txt "old"
    OUT=$("$HASHLINE" write "$WORK/exists.txt" "new" 2>&1)
    assert_exit "write existing exits 1" 1 $?
    assert_contains "write existing errors" "$OUT" "ERR"
    assert_file "write existing untouched" "$WORK/exists.txt" "old"
}

case_write_force() {
    mk exists.txt "old"
    OUT=$("$HASHLINE" write "$WORK/exists.txt" "new" --force 2>&1)
    assert_exit "write --force exits 0" 0 $?
    assert_file "write --force overwrote" "$WORK/exists.txt" "new"
}

case_write_json() {
    OUT=$("$HASHLINE" write "$WORK/j.txt" "hi" --json 2>&1)
    assert_exit "write --json exits 0" 0 $?
    assert_contains "write json success" "$OUT" '"success":true'
}

case_write_safe() {
    OUT=$("$HASHLINE" write "$WORK/s.txt" "atomic" --safe 2>&1)
    assert_exit "write --safe exits 0" 0 $?
    assert_file "write --safe content" "$WORK/s.txt" "atomic"
}

case_remove_file() {
    mk gone.txt "x"
    OUT=$("$HASHLINE" remove "$WORK/gone.txt" 2>&1)
    assert_exit "remove exits 0" 0 $?
    assert_contains "remove OK" "$OUT" "OK"
    if [ -e "$WORK/gone.txt" ]; then _fail "remove deleted the file"; else _ok; fi
}

case_remove_missing() {
    OUT=$("$HASHLINE" remove "$WORK/nope.txt" 2>&1)
    assert_exit "remove missing exits 1" 1 $?
    assert_contains "remove missing errors" "$OUT" "ERR"
}

case_rename_file() {
    mk a.txt "x"
    OUT=$("$HASHLINE" rename "$WORK/a.txt" "$WORK/b.txt" 2>&1)
    assert_exit "rename exits 0" 0 $?
    assert_contains "rename OK" "$OUT" "OK"
    if [ -e "$WORK/a.txt" ]; then _fail "rename removed source"; else _ok; fi
    if [ -e "$WORK/b.txt" ]; then _ok; else _fail "rename created destination"; fi
}

case_rename_dst_exists() {
    mk a.txt "x"; mk b.txt "y"
    OUT=$("$HASHLINE" rename "$WORK/a.txt" "$WORK/b.txt" 2>&1)
    assert_exit "rename onto existing exits 1" 1 $?
    assert_file "rename dst untouched" "$WORK/b.txt" "y"
}

# ═════════════════════════════════════════════════════════════════════
# SWAP
# ═════════════════════════════════════════════════════════════════════

case_swap_single() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 2):
+B" 2>&1)
    assert_exit "SWAP exits 0" 0 $?
    assert_contains "SWAP OK" "$OUT" "OK"
    assert_file "SWAP content" "$WORK/f.txt" "a
B
c"
}

case_swap_multi_line_payload() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 2):
+B1
+B2" 2>&1)
    assert_exit "SWAP multi exits 0" 0 $?
    assert_file "SWAP multi content" "$WORK/f.txt" "a
B1
B2
c"
}

case_swap_range() {
    mk f.txt "1
2
3
4"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 2..=3:
+mid" 2>&1)
    assert_exit "SWAP range exits 0" 0 $?
    assert_file "SWAP range content" "$WORK/f.txt" "1
mid
4"
}

case_swap_empty_payload_deletes() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 2):" 2>&1)
    assert_exit "SWAP empty exits 0" 0 $?
    assert_file "SWAP empty deletes line" "$WORK/f.txt" "a
c"
}

case_swap_stale_hash() {
    mk f.txt "a
b
c"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 2:$(stale_hash_of f.txt 2):
+X" 2>&1)
    assert_exit "SWAP stale exits 1" 1 $?
    assert_contains "SWAP stale error" "$OUT" "STALE"
    assert_contains "SWAP stale shows expected" "$OUT" "expected="
    assert_contains "SWAP stale shows actual" "$OUT" "actual="
    assert_file "SWAP stale leaves file untouched" "$WORK/f.txt" "$orig"
}

case_swap_no_hash_accepted() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 1:
+X" 2>&1)
    assert_exit "hashless SWAP exits 0" 0 $?
    assert_file "hashless SWAP content" "$WORK/f.txt" "X
b"
}

case_swap_invalid_anchor() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 99:
+X" 2>&1)
    assert_exit "SWAP out-of-range exits 1" 1 $?
    assert_contains "SWAP out-of-range errors" "$OUT" "ERR"
}

# ═════════════════════════════════════════════════════════════════════
# DEL
# ═════════════════════════════════════════════════════════════════════

case_del_single() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL $(anchor f.txt 2)" 2>&1)
    assert_exit "DEL exits 0" 0 $?
    assert_file "DEL content" "$WORK/f.txt" "a
c"
}

case_del_range() {
    mk f.txt "1
2
3
4"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL 2..=3" 2>&1)
    assert_exit "DEL range exits 0" 0 $?
    assert_file "DEL range content" "$WORK/f.txt" "1
4"
}

case_del_stale_hash() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL 2:$(stale_hash_of f.txt 2)" 2>&1)
    assert_exit "DEL stale exits 1" 1 $?
    assert_contains "DEL stale error" "$OUT" "STALE"
}

case_del_beyond_end() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL 1..=99" 2>&1)
    assert_exit "DEL beyond end exits 1" 1 $?
    assert_contains "DEL beyond end errors" "$OUT" "ERR"
    assert_file "DEL beyond end untouched" "$WORK/f.txt" "a
b"
}

# ═════════════════════════════════════════════════════════════════════
# INS.* — the regression surface for PR #123
# ═════════════════════════════════════════════════════════════════════

case_ins_pre_valid_hash() {
    mk f.txt "alpha
beta
gamma"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.PRE $(anchor f.txt 2):
+added" 2>&1)
    assert_exit "INS.PRE valid exits 0" 0 $?
    assert_file "INS.PRE lands before anchor" "$WORK/f.txt" "alpha
added
beta
gamma"
}

case_ins_post_valid_hash() {
    mk f.txt "alpha
beta
gamma"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST $(anchor f.txt 2):
+added" 2>&1)
    assert_exit "INS.POST valid exits 0" 0 $?
    assert_file "INS.POST lands after anchor" "$WORK/f.txt" "alpha
beta
added
gamma"
}

case_ins_pre_stale_hash_rejected() {
    mk f.txt "alpha
beta
gamma"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.PRE 2:$(stale_hash_of f.txt 2):
+added" 2>&1)
    assert_exit "INS.PRE stale exits 1" 1 $?
    assert_contains "INS.PRE stale error" "$OUT" "STALE"
    assert_contains "INS.PRE stale actual" "$OUT" "actual="
    assert_file "INS.PRE stale leaves file untouched" "$WORK/f.txt" "$orig"
}

case_ins_post_stale_hash_rejected() {
    mk f.txt "alpha
beta
gamma"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST 2:$(stale_hash_of f.txt 2):
+added" 2>&1)
    assert_exit "INS.POST stale exits 1" 1 $?
    assert_contains "INS.POST stale error" "$OUT" "STALE"
    assert_file "INS.POST stale leaves file untouched" "$WORK/f.txt" "$orig"
}

case_ins_hashless_accepted() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.PRE 2:
+p
INS.POST 2:
+q" 2>&1)
    assert_exit "hashless INS exits 0" 0 $?
    assert_file "hashless INS content" "$WORK/f.txt" "a
p
b
q"
}

case_ins_shorthand_ins() {
    # `INS N:` is shorthand for INS.POST and must honor its hash too.
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS 2:$(stale_hash_of f.txt 2):
+x" 2>&1)
    assert_exit "INS shorthand stale exits 1" 1 $?
    assert_contains "INS shorthand stale error" "$OUT" "STALE"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS $(anchor f.txt 2):
+x" 2>&1)
    assert_exit "INS shorthand valid exits 0" 0 $?
    assert_file "INS shorthand content" "$WORK/f.txt" "a
b
x"
}

case_ins_validated_against_original_snapshot() {
    # A SWAP earlier in the batch rewrites the anchor line. The INS hash must
    # still be checked against the ORIGINAL snapshot line, not the live one.
    mk f.txt "alpha
beta
gamma"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 2:
+CHANGED
INS.PRE $(anchor f.txt 2):
+before" 2>&1)
    assert_exit "INS after SWAP, original hash exits 0" 0 $?
    assert_file "INS after SWAP content" "$WORK/f.txt" "alpha
before
CHANGED
gamma"
}

case_ins_stale_after_earlier_shift() {
    # Earlier inserts shift the anchor's live position; hash still checked
    # against the original entry.
    mk f.txt "alpha
beta
gamma"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.HEAD:
+header
INS.POST 2:$(stale_hash_of f.txt 2):
+x" 2>&1)
    assert_exit "INS stale after shift exits 1" 1 $?
    assert_contains "INS stale after shift error" "$OUT" "STALE"
    assert_file "INS stale after shift untouched" "$WORK/f.txt" "$orig"
}

case_ins_head_tail() {
    mk f.txt "x"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.HEAD:
+head
INS.TAIL:
+tail" 2>&1)
    assert_exit "INS.HEAD/TAIL exits 0" 0 $?
    assert_file "INS.HEAD/TAIL content" "$WORK/f.txt" "head
x
tail"
}

case_json_patch_structured() {
    # Structured JSON input lowers to the same edits as the text DSL.
    mk f.txt "alpha
beta
gamma"
    local a2; a2=$(anchor f.txt 2)
    local h2; h2=${a2#*:}
    OUT=$(printf '%s' "{\"operations\": [{\"op\": \"swap\", \"line\": 2, \"hash\": \"$h2\", \"lines\": [\"BETA\"]}, {\"op\": \"insert\", \"at\": \"eof\", \"lines\": [\"delta\"]}]}" | "$HASHLINE" patch "$WORK/f.txt" --input-format json - 2>&1)
    assert_exit "JSON patch exits 0" 0 $?
    assert_file "JSON patch content" "$WORK/f.txt" "alpha
BETA
gamma
delta"
    # A bad hash in JSON is a hard rejection, file untouched.
    mk f.txt "alpha
beta"
    OUT=$(printf '%s' "{\"operations\": [{\"op\": \"delete\", \"line\": 1, \"hash\": \"xyz\"}]}" | "$HASHLINE" patch "$WORK/f.txt" --input-format json - 2>&1)
    assert_exit "JSON patch bad hash exits 1" 1 $?
    assert_file "JSON patch bad hash untouched" "$WORK/f.txt" "alpha
beta"
}

case_ins_repeated_same_anchor_stacks() {
    mk f.txt "a"
    local a; a=$(anchor f.txt 1)
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST $a:
+one
INS.POST $a:
+two" 2>&1)
    assert_exit "repeated INS.POST exits 0" 0 $?
    assert_file "repeated INS.POST order" "$WORK/f.txt" "a
one
two"
}

case_ins_beyond_visible_lines() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST 99:
+x" 2>&1)
    assert_exit "INS beyond EOF exits 1" 1 $?
    assert_contains "INS beyond EOF errors" "$OUT" "ERR"
}

case_ins_symbol_only_line_hash() {
    # Symbol-only lines are position-seeded; their hash must still validate
    # and a neighbouring symbol line's hash must be rejected.
    printf 'fn a() {\n}\nfn b() {\n}\n' > "$WORK/s.rs"
    local h2 h4
    h2=$(hash_of s.rs 2); h4=$(hash_of s.rs 4)
    OUT=$("$HASHLINE" patch "$WORK/s.rs" "INS.PRE 2:$h2:
+    // note" 2>&1)
    assert_exit "INS on symbol line, own hash exits 0" 0 $?
    OUT=$("$HASHLINE" patch "$WORK/s.rs" "INS.POST 2:$h4:
+x" 2>&1)
    assert_exit "INS on symbol line, other hash exits 1" 1 $?
    assert_contains "INS symbol mismatch error" "$OUT" "STALE"
}

# ═════════════════════════════════════════════════════════════════════
# Block ops
# ═════════════════════════════════════════════════════════════════════

case_swap_blk() {
    printf 'fn a() {\n    let x = 1;\n}\nfn b() {\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "SWAP.BLK $(anchor f.rs 1):
+fn c() {
+}" 2>&1)
    assert_exit "SWAP.BLK exits 0" 0 $?
    assert_contains "SWAP.BLK OK" "$OUT" "OK"
    assert_contains "SWAP.BLK replaced" "$(cat "$WORK/f.rs")" "fn c() {"
}

case_del_blk() {
    printf 'fn a() {\n    let x = 1;\n}\nfn b() {\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "DEL.BLK 1" 2>&1)
    assert_exit "DEL.BLK exits 0" 0 $?
    assert_not_contains "DEL.BLK removed block" "$(cat "$WORK/f.rs")" "let x = 1;"
    assert_contains "DEL.BLK kept sibling" "$(cat "$WORK/f.rs")" "fn b()"
}

case_ins_blk_post_pre() {
    printf 'fn a() {\n    let x = 1;\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "INS.BLK.POST $(anchor f.rs 1):
+fn after() {
+}" 2>&1)
    assert_exit "INS.BLK.POST exits 0" 0 $?
    assert_contains "INS.BLK.POST inserted" "$(cat "$WORK/f.rs")" "fn after()"
    printf 'fn a() {\n    let x = 1;\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "INS.BLK.PRE $(anchor f.rs 1):
+fn before() {
+}" 2>&1)
    assert_exit "INS.BLK.PRE exits 0" 0 $?
    assert_eq "INS.BLK.PRE is first line" "fn before() {" "$(head -1 "$WORK/f.rs")"
}

case_block_stale_hash() {
    printf 'fn a() {\n}\n' > "$WORK/f.rs"
    local orig; orig=$(cat "$WORK/f.rs"; printf x); orig=${orig%x}
    local stale; stale=$(stale_hash_of f.rs 1)
    local -a patches=(
        "SWAP.BLK 1:$stale:
+x"
        "DEL.BLK 1:$stale"
        "INS.BLK.POST 1:$stale:
+x"
        "INS.BLK.PRE 1:$stale:
+x"
    )
    local i=0
    for patch in "${patches[@]}"; do
        i=$((i + 1))
        OUT=$("$HASHLINE" patch "$WORK/f.rs" "$patch" 2>&1)
        assert_exit "block op $i stale exits 1" 1 $?
        assert_contains "block op $i stale errors" "$OUT" "STALE"
        assert_file "block op $i stale untouched" "$WORK/f.rs" "$orig"
    done
}

case_block_degraded_insert_hash() {
    # Unresolvable block degrades to a plain insert on a .txt file, and must
    # still validate the supplied hash.
    mk f.txt "line one
line two"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.BLK.POST 2:$(stale_hash_of f.txt 2):
+x" 2>&1)
    assert_exit "degraded INS.BLK.POST stale exits 1" 1 $?
    assert_contains "degraded block stale error" "$OUT" "STALE"
}

# ═════════════════════════════════════════════════════════════════════
# CUT / PUT
# ═════════════════════════════════════════════════════════════════════

case_cut_put_roundtrip() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "CUT 2 @r
PUT @r <1" 2>&1)
    assert_exit "CUT/PUT exits 0" 0 $?
    assert_file "CUT/PUT moved line" "$WORK/f.txt" "b
a
c"
}

case_cut_stale_hash() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "CUT 2:$(stale_hash_of f.txt 2) @r" 2>&1)
    assert_exit "CUT stale exits 1" 1 $?
    assert_contains "CUT stale errors" "$OUT" "STALE"
}

case_put_missing_register() {
    mk f.txt "a"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "PUT @nope <1" 2>&1)
    assert_exit "PUT missing register exits 1" 1 $?
    assert_contains "PUT missing register errors" "$OUT" "ERR"
}

# ═════════════════════════════════════════════════════════════════════
# Output modes
# ═════════════════════════════════════════════════════════════════════

case_output_compact() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" 2>&1)
    assert_contains "compact has OK header" "$OUT" "OK"
    assert_contains "compact shows modified marker" "$OUT" "~1:"
}

case_output_json() {
    mk f.txt "a"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" --json 2>&1)
    assert_contains "json success" "$OUT" '"success":true'
    assert_contains "json changed type" "$OUT" '"type":"modified"'
}

case_output_verbose() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" --verbose 2>&1)
    assert_contains "verbose shows file header" "$OUT" "f.txt#"
    assert_contains "verbose shows all lines" "$OUT" "|b"
}

case_output_dry_run() {
    mk f.txt "a
b"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" --dry-run 2>&1)
    assert_exit "dry-run exits 0" 0 $?
    assert_contains "dry-run shows diff" "$OUT" "+X"
    assert_file "dry-run leaves file untouched" "$WORK/f.txt" "$orig"
}

case_output_emit_anchors() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" --emit-anchors 2>&1)
    assert_contains "emit-anchors has file header" "$OUT" "f.txt#"
    assert_contains "emit-anchors has all lines" "$OUT" "|b"
}

# ═════════════════════════════════════════════════════════════════════
# ═════════════════════════════════════════════════════════════════════
# Streaming patch fast-path (issue #132) — needs a 100+ line file.
# ═════════════════════════════════════════════════════════════════════

# mk_big <name> [lines] — a numbered file, LF-terminated.
mk_big() {
    local n="${2:-150}"
    seq 1 "$n" | sed 's/^/line /' > "$WORK/$1"
}

case_stream_unequal_swap() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "SWAP 100:
+new-a
+new-b
+new-c" 2>&1)
    assert_exit "stream unequal swap exits 0" 0 $?
    assert_contains "stream unequal swap OK" "$OUT" "OK"
    assert_eq "stream unequal swap line count" "152" "$(wc -l < "$WORK/big.txt" | tr -d ' ')"
    assert_eq "stream unequal swap line 100" "new-a" "$(sed -n '100p' "$WORK/big.txt")"
    assert_eq "stream unequal swap line 102" "new-c" "$(sed -n '102p' "$WORK/big.txt")"
    assert_eq "stream unequal swap line 103" "line 101" "$(sed -n '103p' "$WORK/big.txt")"
}

case_stream_insert_inside_range() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "DEL 50..52
INS.POST 51:
+inside" 2>&1)
    assert_exit "stream insert-inside exits 0" 0 $?
    assert_eq "stream insert-inside line 50" "inside" "$(sed -n '50p' "$WORK/big.txt")"
    assert_eq "stream insert-inside line 51" "line 53" "$(sed -n '51p' "$WORK/big.txt")"
}

case_stream_crlf() {
    mk_big big.txt
    awk '{ printf "%s\r\n", $0 }' "$WORK/big.txt" > "$WORK/crlf.txt"
    OUT=$("$HASHLINE" patch "$WORK/crlf.txt" "SWAP 100:
+replaced 100" 2>&1)
    assert_exit "stream CRLF exits 0" 0 $?
    assert_eq "stream CRLF lines kept" "150" "$(grep -c $'\r' "$WORK/crlf.txt")"
    assert_eq "stream CRLF line 100" "replaced 100" "$(sed -n '100p' "$WORK/crlf.txt" | tr -d '\r')"
}

case_stream_dry_run() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "SWAP 100:
+replaced 100" --dry-run 2>&1)
    assert_exit "stream dry-run exits 0" 0 $?
    assert_contains "stream dry-run shows removed" "$OUT" "-line 100"
    assert_contains "stream dry-run shows added" "$OUT" "+replaced 100"
    assert_eq "stream dry-run leaves file untouched" "line 100" "$(sed -n '100p' "$WORK/big.txt")"
}

case_stream_verbose() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "SWAP 100:
+replaced 100" --verbose 2>&1)
    assert_exit "stream verbose exits 0" 0 $?
    assert_contains "stream verbose header" "$OUT" "big.txt#"
    assert_contains "stream verbose shows replaced line" "$OUT" "100:"
    assert_contains "stream verbose shows new content" "$OUT" "replaced 100"
}

case_stream_emit_anchors() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "SWAP 100:
+replaced 100" --emit-anchors 2>&1)
    assert_exit "stream emit-anchors exits 0" 0 $?
    assert_contains "stream emit-anchors header" "$OUT" "big.txt#"
    assert_contains "stream emit-anchors shows replaced line" "$OUT" "100:"
    assert_contains "stream emit-anchors shows new content" "$OUT" "replaced 100"
}
case_stream_cut_put_move_down() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102 @m
PUT @m <110" 2>&1)
    assert_exit "stream CUT/PUT move down exits 0" 0 $?
    assert_contains "stream CUT/PUT move down OK" "$OUT" "OK"
    assert_eq "stream CUT/PUT move down line count" "150" "$(wc -l < "$WORK/big.txt" | tr -d ' ')"
    assert_eq "stream CUT/PUT move down line 100" "line 103" "$(sed -n '100p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT move down line 107" "line 100" "$(sed -n '107p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT move down line 110" "line 110" "$(sed -n '110p' "$WORK/big.txt")"
}

case_stream_cut_put_move_up() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102 @m
PUT @m <50" 2>&1)
    assert_exit "stream CUT/PUT move up exits 0" 0 $?
    assert_eq "stream CUT/PUT move up line count" "150" "$(wc -l < "$WORK/big.txt" | tr -d ' ')"
    assert_eq "stream CUT/PUT move up line 50" "line 100" "$(sed -n '50p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT move up line 53" "line 50" "$(sed -n '53p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT move up line 103" "line 103" "$(sed -n '103p' "$WORK/big.txt")"
}

case_stream_cut_put_to_head() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102 @m
PUT @m" 2>&1)
    assert_exit "stream CUT/PUT to head exits 0" 0 $?
    assert_eq "stream CUT/PUT to head line 1" "line 100" "$(sed -n '1p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT to head line 4" "line 1" "$(sed -n '4p' "$WORK/big.txt")"
}

case_stream_cut_without_put() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102" 2>&1)
    assert_exit "stream CUT without PUT exits 0" 0 $?
    assert_eq "stream CUT without PUT line count" "147" "$(wc -l < "$WORK/big.txt" | tr -d ' ')"
    assert_eq "stream CUT without PUT line 100" "line 103" "$(sed -n '100p' "$WORK/big.txt")"
}

case_stream_cut_put_crlf() {
    mk_big big.txt
    awk '{ printf "%s\r\n", $0 }' "$WORK/big.txt" > "$WORK/crlf.txt"
    OUT=$("$HASHLINE" patch "$WORK/crlf.txt" "CUT 100..102 @m
PUT @m <110" 2>&1)
    assert_exit "stream CUT/PUT CRLF exits 0" 0 $?
    assert_eq "stream CUT/PUT CRLF lines kept" "150" "$(grep -c $'\r' "$WORK/crlf.txt")"
    assert_eq "stream CUT/PUT CRLF line 100" "line 103" "$(sed -n '100p' "$WORK/crlf.txt" | tr -d '\r')"
    assert_eq "stream CUT/PUT CRLF line 107" "line 100" "$(sed -n '107p' "$WORK/crlf.txt" | tr -d '\r')"
}

case_stream_cut_put_dry_run() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102 @m
PUT @m <110" --dry-run 2>&1)
    assert_exit "stream CUT/PUT dry-run exits 0" 0 $?
    assert_contains "stream CUT/PUT dry-run shows removed" "$OUT" "-line 100"
    assert_contains "stream CUT/PUT dry-run shows added" "$OUT" "+line 100"
    assert_eq "stream CUT/PUT dry-run leaves file untouched" "line 100" "$(sed -n '100p' "$WORK/big.txt")"
}

case_stream_cut_put_verbose() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..102 @m
PUT @m <110" --verbose 2>&1)
    assert_exit "stream CUT/PUT verbose exits 0" 0 $?
    assert_contains "stream CUT/PUT verbose header" "$OUT" "big.txt#"
    assert_contains "stream CUT/PUT verbose shows moved line" "$OUT" "line 100"
}

case_stream_cut_put_fallback_long_jump() {
    # A cut longer than the run it jumps over falls back to the normal
    # path (the LCS would report the jumped-over lines as moved), but
    # the result is still correct.
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "CUT 100..110 @m
PUT @m <115" 2>&1)
    assert_exit "stream CUT/PUT long jump exits 0" 0 $?
    assert_eq "stream CUT/PUT long jump line count" "150" "$(wc -l < "$WORK/big.txt" | tr -d ' ')"
    assert_eq "stream CUT/PUT long jump line 100" "line 111" "$(sed -n '100p' "$WORK/big.txt")"
    assert_eq "stream CUT/PUT long jump line 104" "line 100" "$(sed -n '104p' "$WORK/big.txt")"
}

case_stream_cut_put_fallback_missing_register() {
    mk_big big.txt
    OUT=$("$HASHLINE" patch "$WORK/big.txt" "PUT @nope <5" 2>&1)
    assert_exit "stream PUT missing register exits 1" 1 $?
    assert_contains "stream PUT missing register errors" "$OUT" "ERR"
    assert_eq "stream PUT missing register leaves file untouched" "line 1" "$(sed -n '1p' "$WORK/big.txt")"
}

mk_block_big() {
    # 150-line .rs file: filler, then fn alpha [101..105], blank 106,
    # fn beta [107..112], blank 113, fn gamma [114..117], blank 118,
    # then filler to 150 — mirrors the unit-test block_content().
    { seq 1 100 | sed 's/^/line /'
      printf 'fn alpha() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n\nfn beta() {\n    let d = 4;\n    let e = 5;\n    let f = 6;\n    let g = 7;\n}\n\nfn gamma() {\n    let h = 8;\n    let i = 9;\n}\n\n'
      seq 119 150 | sed 's/^/line /'
    } > "$WORK/$1"
}

mk_block_big_nested() {
    # 150-line .rs file: fn outer [101..107] with an if block [102..104]
    # and a blank line 105 inside it — the shape where an INS.BLK span
    # covers a DEL.BLK trailing blank.
    { seq 1 100 | sed 's/^/line /'
      printf 'fn outer() {\n    if cond {\n        let x = 1;\n    }\n\n    let y = 2;\n}\n\n'
      seq 109 150 | sed 's/^/line /'
    } > "$WORK/$1"
}

case_stream_delblk_blank_covered_by_earlier_delete() {
    # The covering DEL comes first in patch order, so the normal path
    # skips the DEL.BLK consume (already-deleted) and the patch streams.
    mk_block_big f.rs
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "DEL 113
DEL.BLK 107" 2>&1)
    assert_exit "stream DEL.BLK covered-by-earlier-DEL exits 0" 0 $?
    assert_eq "stream DEL.BLK covered-by-earlier-DEL line count" "143" "$(wc -l < "$WORK/f.rs" | tr -d ' ')"
    assert_eq "stream DEL.BLK covered-by-earlier-DEL line 107" "fn gamma() {" "$(sed -n '107p' "$WORK/f.rs")"
    assert_not_contains "stream DEL.BLK covered-by-earlier-DEL removed beta" "$(cat "$WORK/f.rs")" "fn beta"
}

case_stream_delblk_blank_covered_by_later_delete() {
    # The covering DEL comes second: the normal path errors
    # (already-deleted), so the patch still falls back and fails loudly.
    mk_block_big f.rs
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "DEL.BLK 107
DEL 113" 2>&1)
    assert_exit "stream DEL.BLK covered-by-later-DEL exits 1" 1 $?
    assert_contains "stream DEL.BLK covered-by-later-DEL errors" "$OUT" "PATCH_REJECTED"
    assert_eq "stream DEL.BLK covered-by-later-DEL leaves file untouched" "fn beta() {" "$(sed -n '107p' "$WORK/f.rs")"
}

case_stream_delblk_blank_covered_by_insblk() {
    # An INS.BLK span covering the trailing blank never deletes it, so
    # the DEL.BLK consumes the blank and the patch streams.
    mk_block_big_nested f.rs
    OUT=$("$HASHLINE" patch "$WORK/f.rs" "INS.BLK.POST 101:
+extra
DEL.BLK 102" 2>&1)
    assert_exit "stream DEL.BLK covered-by-INS.BLK exits 0" 0 $?
    assert_eq "stream DEL.BLK covered-by-INS.BLK line count" "147" "$(wc -l < "$WORK/f.rs" | tr -d ' ')"
    assert_eq "stream DEL.BLK covered-by-INS.BLK line 104" "extra" "$(sed -n '104p' "$WORK/f.rs")"
    assert_not_contains "stream DEL.BLK covered-by-INS.BLK removed if" "$(cat "$WORK/f.rs")" "if cond"
}


# Patch semantics / atomicity
# ═════════════════════════════════════════════════════════════════════

case_atomic_batch_on_stale() {
    # A valid op followed by a stale-anchored op must write nothing.
    mk f.txt "a
b
c"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 1:
+A
INS.PRE 2:$(stale_hash_of f.txt 2):
+x" 2>&1)
    assert_exit "batch with stale exits 1" 1 $?
    assert_contains "batch with stale errors" "$OUT" "STALE"
    assert_file "batch with stale is atomic" "$WORK/f.txt" "$orig"
}

case_patch_stdin_multi_op() {
    mk f.txt "a
b
c"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" - <<'EOF'
SWAP 1:
+A
DEL 3
INS.TAIL:
+tail
EOF
)
    assert_exit "stdin multi-op exits 0" 0 $?
    assert_file "stdin multi-op content" "$WORK/f.txt" "A
b
tail"
}

case_patch_stale_after_external_change() {
    mk f.txt "orig1
orig2
orig3"
    local a; a=$(anchor f.txt 2)
    printf 'orig1\nEXTERNAL\norig3\n' > "$WORK/f.txt"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $a:
+X" 2>&1)
    assert_exit "stale after external change exits 1" 1 $?
    assert_contains "stale after external change errors" "$OUT" "STALE"
    assert_file "external change preserved" "$WORK/f.txt" "orig1
EXTERNAL
orig3"
}

case_patch_missing_file() {
    OUT=$("$HASHLINE" patch "$WORK/nope.txt" "INS.TAIL:
+x" 2>&1)
    assert_exit "patch missing file exits 1" 1 $?
    assert_contains "patch missing file errors" "$OUT" "ERR"
}

case_patch_unknown_op_rejected() {
    mk f.txt "a"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "FOOBAR 1:
+x" 2>&1)
    assert_exit "unknown op exits 1" 1 $?
    assert_file "unknown op untouched" "$WORK/f.txt" "$orig"
}

case_patch_empty_rejected() {
    mk f.txt "a"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "" 2>&1)
    assert_exit "empty patch exits 1" 1 $?
    assert_contains "empty patch errors" "$OUT" "ERR"
}

case_patch_hash_shift_survives_insert() {
    # A later INS targeting a line whose live position shifted must still
    # resolve via the original snapshot hash.
    mk f.txt "a
b
c"
    local b; b=$(anchor f.txt 2)
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.TAIL:
+z
INS.PRE $b:
+before-b" 2>&1)
    assert_exit "INS after tail insert exits 0" 0 $?
    assert_file "INS after tail insert content" "$WORK/f.txt" "a
before-b
b
c
z"
}

# ═════════════════════════════════════════════════════════════════════
# Payload / formatting edge cases
# ═════════════════════════════════════════════════════════════════════

case_payload_dash_item() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST $(anchor f.txt 1):
+- item" 2>&1)
    assert_exit "dash payload exits 0" 0 $?
    assert_file "dash payload content" "$WORK/f.txt" "a
- item
b"
}

case_payload_literal_plus() {
    mk f.txt "a"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.POST $(anchor f.txt 1):
++plus" 2>&1)
    assert_exit "escaped plus exits 0" 0 $?
    assert_file "escaped plus content" "$WORK/f.txt" "a
+plus"
}

case_payload_unicode() {
    mk f.txt "a"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.TAIL:
+café 日本" 2>&1)
    assert_exit "unicode payload exits 0" 0 $?
    assert_contains "unicode payload content" "$(cat "$WORK/f.txt")" "café 日本"
}

case_patch_crlf_preserved() {
    printf 'a\r\nb\r\n' > "$WORK/crlf.txt"
    local h; h=$(hash_of crlf.txt 2)
    OUT=$("$HASHLINE" patch "$WORK/crlf.txt" "SWAP 2:$h:
+B" 2>&1)
    assert_exit "CRLF patch exits 0" 0 $?
    if grep -q $'\r' "$WORK/crlf.txt"; then _ok; else _fail "CRLF preserved after patch"; fi
}

case_patch_no_trailing_newline_preserved() {
    printf 'a\nb' > "$WORK/ntn.txt"
    local h; h=$(hash_of ntn.txt 2)
    OUT=$("$HASHLINE" patch "$WORK/ntn.txt" "SWAP 2:$h:
+B" 2>&1)
    assert_exit "no-trailing-nl patch exits 0" 0 $?
    assert_file_exact "no trailing newline kept" "$WORK/ntn.txt" "a
B"
}

# ═════════════════════════════════════════════════════════════════════
# find-block / guide
# ═════════════════════════════════════════════════════════════════════

case_find_block() {
    printf 'fn a() {\n    x\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" find-block "$WORK/f.rs" 2 2>&1)
    assert_exit "find-block exits 0" 0 $?
    assert_contains "find-block OK" "$OUT" "OK"
    assert_contains "find-block shows opening" "$OUT" "fn a() {"
}

case_find_block_json() {
    printf 'fn a() {\n    x\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" find-block "$WORK/f.rs" 2 --json 2>&1)
    assert_contains "find-block json file" "$OUT" '"file":'
    assert_contains "find-block json lines" "$OUT" '"block_lines":'
}

case_find_block_bad_anchor() {
    printf 'fn a() {\n}\n' > "$WORK/f.rs"
    OUT=$("$HASHLINE" find-block "$WORK/f.rs" 99 2>&1)
    assert_exit "find-block bad anchor exits 1" 1 $?
    assert_contains "find-block bad anchor errors" "$OUT" "ERR"
}

case_guide_runs() {
    OUT=$("$HASHLINE" guide 2>&1)
    assert_exit "guide exits 0" 0 $?
    assert_ne "guide produces output" "" "$OUT"
}


# ═════════════════════════════════════════════════════════════════════
# MCP stdio
# ═════════════════════════════════════════════════════════════════════

# Frame one JSON-RPC message the way a real MCP client sends it:
# a Content-Length header (byte length), a blank line, then exactly
# that many bytes of JSON. Multi-message cases pipe several frames.
mcp_frame() {
    local payload="$1" len
    len=$(printf '%s' "$payload" | wc -c); len=${len//[[:space:]]/}
    printf 'Content-Length: %d\r\n\r\n%s' "$len" "$payload"
}

mcp_call() {
    # The server parses the frame now: a -32700 here means the frame
    # itself was rejected. Cases assert its absence (a -32700 must never
    # precede the real response); the assertion lives in the case body,
    # not here, because _fail inside a command substitution is lost.
    mcp_frame "$1" | "$HASHLINE" mcp 2>/dev/null
}

case_mcp_ins_stale() {
    mk f.txt "alpha
beta
gamma"
    local stale; stale=$(stale_hash_of f.txt 2)
    local op req
    for op in INS.PRE INS.POST; do
        req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"patch\",\"arguments\":{\"file\":\"$WORK/f.txt\",\"patch\":\"$op 2:$stale:\\n+added\"}}}"
        OUT=$(mcp_call "$req")
        assert_not_contains "MCP $op stale has no -32700" "$OUT" '"code":-32700'
        assert_contains "MCP $op stale isError" "$OUT" '"isError":true'
        assert_contains "MCP $op stale message" "$OUT" "changed since last read"
    done
}

case_mcp_ins_valid() {
    mk f.txt "alpha
beta
gamma"
    local req
    req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"patch\",\"arguments\":{\"file\":\"$WORK/f.txt\",\"patch\":\"INS.PRE $(anchor f.txt 2):\\n+added\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP valid INS has no -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP valid INS has no error" "$OUT" '"isError":true'
    assert_contains "MCP valid INS wrote file" "$(cat "$WORK/f.txt")" "added"
}

case_mcp_read() {
    mk f.txt "a
b"
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"read\",\"arguments\":{\"file\":\"$WORK/f.txt\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP read has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP read content" "$OUT" "a"
    assert_not_contains "MCP read no error" "$OUT" '"isError":true'
}

# ═════════════════════════════════════════════════════════════════════
# Regression: hashless-anchor warning (v0.9.25)
# ═════════════════════════════════════════════════════════════════════

case_swap_qualified_no_hashless_warning() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP $(anchor f.txt 1):
+X" 2>&1)
    assert_exit "qualified SWAP exits 0" 0 $?
    assert_not_contains "qualified SWAP has no bare-anchor warning" "$OUT" "bare line-number anchors"
}

case_del_bare_warns_hashless() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL 1" 2>&1)
    assert_exit "bare DEL exits 0" 0 $?
    assert_contains "bare DEL warns hashless" "$OUT" "bare line-number anchors"
}

case_swap_qualified_range_no_warning() {
    mk f.txt "1
2
3"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "SWAP 1:$(hash_of f.txt 1)..3:
+x" 2>&1)
    assert_exit "qualified range SWAP exits 0" 0 $?
    assert_not_contains "qualified range has no bare-anchor warning" "$OUT" "bare line-number anchors"
}

# ═════════════════════════════════════════════════════════════════════
# Patch grammar: file ops, markers, alt range syntax
# ═════════════════════════════════════════════════════════════════════

case_patch_rem_file_op() {
    mk del.txt "x"
    OUT=$("$HASHLINE" patch "$WORK/del.txt" "[del.txt#0000]
REM" 2>&1)
    assert_exit "patch REM exits 0" 0 $?
    if [ -e "$WORK/del.txt" ]; then _fail "patch REM deleted the file"; else _ok; fi
}

case_patch_mv_file_op() {
    mk old.txt "x"
    OUT=$("$HASHLINE" patch "$WORK/old.txt" "[old.txt#0000]
MV moved.txt" 2>&1)
    assert_exit "patch MV exits 0" 0 $?
    if [ -e "$WORK/old.txt" ]; then _fail "patch MV removed source"; else _ok; fi
    assert_file "patch MV content" "$WORK/moved.txt" "x"
}

case_patch_abort_marker() {
    mk f.txt "a
b"
    local orig; orig=$(cat "$WORK/f.txt"; printf x); orig=${orig%x}
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "*** Abort
SWAP 1:
+X" 2>&1)
    assert_exit "Abort exits 1" 1 $?
    assert_file "Abort leaves file untouched" "$WORK/f.txt" "$orig"
}

case_patch_envelope_markers() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "*** Begin Patch
[f.txt#0000]
INS.TAIL:
+tail
*** End Patch" 2>&1)
    assert_exit "envelope patch exits 0" 0 $?
    assert_file "envelope patch content" "$WORK/f.txt" "a
b
tail"
}

case_patch_end_of_file_marker() {
    mk f.txt "a
b"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "INS.TAIL:
+tail
*** End of File
INS.TAIL:
+ignored" 2>&1)
    assert_exit "End of File patch exits 0" 0 $?
    assert_file "End of File truncates hunks" "$WORK/f.txt" "a
b
tail"
}

case_patch_dot_eq_range() {
    mk f.txt "1
2
3
4"
    OUT=$("$HASHLINE" patch "$WORK/f.txt" "DEL 2.=3" 2>&1)
    assert_exit "N.=M range exits 0" 0 $?
    assert_file "N.=M range content" "$WORK/f.txt" "1
4"
}

# ═════════════════════════════════════════════════════════════════════
# write/remove/rename edge cases + update
# ═════════════════════════════════════════════════════════════════════

case_write_stdin_dash() {
    OUT=$(printf 'line1\nline2\n' | "$HASHLINE" write "$WORK/stdin.txt" - 2>&1)
    assert_exit "write stdin exits 0" 0 $?
    assert_file "write stdin content" "$WORK/stdin.txt" "line1
line2"
}

case_write_dev_full_enospc() {
    # Regression v0.9.26: /dev/full reads as infinite NULs — the rollback
    # snapshot must not fs::read non-regular files (hang/OOM on Linux).
    [ -e /dev/full ] || { SKIP=$((SKIP + 1)); TOTAL=$((TOTAL + 1)); return; }
    OUT=$("$HASHLINE" write /dev/full "data" 2>&1)
    assert_exit "write /dev/full exits 1" 1 $?
    assert_contains "write /dev/full errors" "$OUT" "ERR"
}

case_remove_directory_refused() {
    mkdir -p "$WORK/adir"
    OUT=$("$HASHLINE" remove "$WORK/adir" 2>&1)
    assert_exit "remove dir exits 1" 1 $?
    assert_contains "remove dir errors" "$OUT" "ERR"
}

case_rename_force_and_parents() {
    mk src.txt "x"; mk dst.txt "y"
    OUT=$("$HASHLINE" rename "$WORK/src.txt" "$WORK/dst.txt" --force 2>&1)
    assert_exit "rename --force exits 0" 0 $?
    assert_file "rename --force content" "$WORK/dst.txt" "x"
    mk deep.txt "z"
    OUT=$("$HASHLINE" rename "$WORK/deep.txt" "$WORK/sub/dir/deep.txt" 2>&1)
    assert_exit "rename creates parents exits 0" 0 $?
    assert_file "rename parent dirs content" "$WORK/sub/dir/deep.txt" "z"
}

case_update_check_json() {
    OUT=$("$HASHLINE" update --check --json 2>&1)
    assert_exit "update --check --json exits 0" 0 $?
    assert_contains "update json has status" "$OUT" '"status"'
}

# ═════════════════════════════════════════════════════════════════════
# serve daemon (unix socket)
# ═════════════════════════════════════════════════════════════════════

case_serve_unix_socket() {
    command -v python3 >/dev/null 2>&1 || { SKIP=$((SKIP + 1)); TOTAL=$((TOTAL + 1)); return; }
    local sock="$WORK/d.sock"
    "$HASHLINE" serve --socket "$sock" >/dev/null 2>&1 &
    local pid=$!
    # Wait for the socket to appear (max ~5s).
    local i
    for i in $(seq 1 50); do [ -S "$sock" ] && break; sleep 0.1; done
    if [ ! -S "$sock" ]; then kill "$pid" 2>/dev/null; _fail "serve socket never appeared"; return; fi
    mk s.txt "daemon"
    OUT=$(HASHLINE_SOCKET="$sock" "$HASHLINE" patch "$WORK/s.txt" "INS.TAIL:
+via-daemon" 2>&1)
    kill "$pid" 2>/dev/null
    for i in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
    assert_exit "serve-routed patch exits 0" 0 $?
    assert_file "serve-routed patch content" "$WORK/s.txt" "daemon
via-daemon"
}

case_serve_default_socket_routing() {
    # bd-4knw: no HASHLINE_SOCKET/HASHLINE_URL — a daemon at the default
    # ~/.hashline/daemon.sock is found automatically; a stale socket
    # file falls through to local execution.
    # Short HOME under /tmp: the default socket path must stay well
    # under the ~104-byte sun_path limit (macOS mktemp dirs are long).
    local home
    home=$(mktemp -d /tmp/hl-home.XXXXXX)
    local sock="$home/.hashline/daemon.sock"
    HOME="$home" "$HASHLINE" serve >"$WORK/serve-default.log" 2>&1 &
    local pid=$!
    local i
    for i in $(seq 1 150); do [ -S "$sock" ] && break; sleep 0.1; done
    if [ ! -S "$sock" ]; then
        kill "$pid" 2>/dev/null
        echo "--- serve log ---" >&2; cat "$WORK/serve-default.log" >&2
        _fail "default serve socket never appeared"; return
    fi
    mk s.txt "daemon"
    OUT=$(env -u HASHLINE_SOCKET -u HASHLINE_URL HOME="$home" "$HASHLINE" patch "$WORK/s.txt" "INS.TAIL:
+via-default-daemon" 2>&1)
    local rc=$?
    kill "$pid" 2>/dev/null
    for i in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
    assert_exit "default-socket routed patch exits 0" 0 $rc
    assert_file "default-socket routed patch content" "$WORK/s.txt" "daemon
via-default-daemon"
    # Stale socket file (bound then closed, nobody listening): local.
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.close()' "$sock" 2>/dev/null
        OUT=$(env -u HASHLINE_SOCKET -u HASHLINE_URL HOME="$home" "$HASHLINE" read "$WORK/s.txt" 2>&1)
        assert_exit "stale default socket read exits 0" 0 $?
        assert_contains "stale default socket falls through to local" "$OUT" "via-default-daemon"
    fi
}

# ═════════════════════════════════════════════════════════════════════
# MCP remaining tools + env opt-in
# ═════════════════════════════════════════════════════════════════════

case_mcp_write_tool() {
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"write\",\"arguments\":{\"file\":\"$WORK/m.txt\",\"content\":\"mcp-write\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP write has no -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP write no error" "$OUT" '"isError":true'
    assert_file "MCP write content" "$WORK/m.txt" "mcp-write"
}

case_mcp_remove_rename_tools() {
    mk rm.txt "x"; mk rn.txt "y"
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"remove_file\",\"arguments\":{\"file\":\"$WORK/rm.txt\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP remove_file has no -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP remove_file no error" "$OUT" '"isError":true'
    if [ -e "$WORK/rm.txt" ]; then _fail "MCP remove_file deleted file"; else _ok; fi
    req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"rename_file\",\"arguments\":{\"src\":\"$WORK/rn.txt\",\"dst\":\"$WORK/rn2.txt\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP rename_file has no -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP rename_file no error" "$OUT" '"isError":true'
    assert_file "MCP rename_file content" "$WORK/rn2.txt" "y"
}

# ═════════════════════════════════════════════════════════════════════
# MCP protocol depth (issue #133): prompts, cancellation, progress
# ═════════════════════════════════════════════════════════════════════

case_mcp_prompts_list() {
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\"}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP prompts/list has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP prompts/list edit-with-anchors" "$OUT" "edit-with-anchors"
    assert_contains "MCP prompts/list multi-file-edit" "$OUT" "multi-file-edit"
    assert_contains "MCP prompts/list find-and-patch" "$OUT" "find-and-patch"
}

case_mcp_prompts_get() {
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/get\",\"params\":{\"name\":\"edit-with-anchors\",\"arguments\":{\"file\":\"src/x.rs\",\"goal\":\"rename the helper\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP prompts/get has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP prompts/get file substituted" "$OUT" "src/x.rs"
    assert_contains "MCP prompts/get goal substituted" "$OUT" "rename the helper"
    assert_contains "MCP prompts/get references read tool" "$OUT" "read"
}

case_mcp_cancelled_request() {
    # A notifications/cancelled for id 7, then the request with id 7,
    # must answer -32800 without executing.
    local cancel="{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7}}"
    local req="{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}"
    OUT=$(printf '%s\n%s\n' "$cancel" "$req" | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP cancelled request answers -32800" "$OUT" '"code":-32800'
}

case_mcp_progress_on_read() {
    seq 1 20000 > "$WORK/big.txt"
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"read\",\"arguments\":{\"file\":\"$WORK/big.txt\"},\"_meta\":{\"progressToken\":\"tok-1\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP progress has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP progress notification emitted" "$OUT" "notifications/progress"
    assert_contains "MCP progress carries the supplied token" "$OUT" "tok-1"
    assert_contains "MCP progress final tick" "$OUT" '"progress":20000'
}

# Roots: a roots/list_changed notification is consumed silently — the
# server neither answers it nor logs an error (issue #133). One-shot
# harness: no roots/list round-trip is possible here (a server-initiated
# request needs an interactive client); the round-trip is covered by
# crates/core/tests/mcp_roots.rs.
case_mcp_roots_list_changed_notification() {
    OUT=$(printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}' | "$HASHLINE" mcp 2>/dev/null)
    assert_eq "MCP roots list_changed produces no output" "" "$OUT"
}

# Roots: a client answering roots/list is routed to the pending fetch,
# not treated as a malformed request (issue #133). One-shot harness: no
# fetch is pending, so the response is dropped silently.
case_mcp_roots_list_response_routed() {
    OUT=$(printf '%s\n' '{"jsonrpc":"2.0","id":"hashline-roots-1","result":{"roots":[{"uri":"file:///tmp","name":"tmp"}]}}' | "$HASHLINE" mcp 2>/dev/null)
    assert_eq "MCP roots/list response produces no output" "" "$OUT"
}

# Roots: initialize with the roots capability is accepted like any
# other capability (issue #133). The server advertises no roots
# capability itself — roots is a client capability.
case_mcp_initialize_with_roots_capability() {
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"roots\":{\"listChanged\":true}},\"clientInfo\":{\"name\":\"e2e\",\"version\":\"0\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP initialize has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP initialize with roots capability answers protocolVersion" "$OUT" '"protocolVersion":"2024-11-05"'
    assert_contains "MCP initialize advertises tools capability" "$OUT" '"tools":{}'
    assert_contains "MCP initialize advertises resources capability" "$OUT" '"resources":{}'
}

# Framing (issue #133): a framed request is answered with no -32700
# before the real response — the header line is parsed, not answered
# as a malformed line the way the old line reader did.
case_mcp_framed_request() {
    local req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"e2e\",\"version\":\"0\"}}}"
    OUT=$(mcp_call "$req")
    assert_not_contains "MCP framed request has no -32700" "$OUT" '"code":-32700'
    assert_contains "MCP framed request answers protocolVersion" "$OUT" '"protocolVersion":"2024-11-05"'
    assert_contains "MCP framed request echoes id" "$OUT" '"id":1'
}

# Framing: a framed notifications/cancelled is consumed like a
# line-delimited one — the request with that id answers -32800.
case_mcp_framed_cancelled_request() {
    local cancel="{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7}}"
    local req="{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}"
    OUT=$( { mcp_frame "$cancel"; mcp_frame "$req"; } | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP framed cancelled request answers -32800" "$OUT" '"code":-32800'
    assert_not_contains "MCP framed cancelled has no -32700" "$OUT" '"code":-32700'
}

# Framing: a framed roots/list_changed notification is consumed
# silently, like the line-delimited one.
case_mcp_framed_roots_list_changed() {
    local note="{\"jsonrpc\":\"2.0\",\"method\":\"notifications/roots/list_changed\"}"
    OUT=$(mcp_frame "$note" | "$HASHLINE" mcp 2>/dev/null)
    assert_eq "MCP framed roots list_changed produces no output" "" "$OUT"
}

# Framing: line-delimited and framed messages mix in one stream, in
# order — backward compatibility for clients that do not frame.
case_mcp_framed_mixed_modes() {
    local line_req="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}"
    local framed_req="{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}"
    OUT=$( { printf '%s\n' "$line_req"; mcp_frame "$framed_req"; } | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP mixed modes answers line-delimited id" "$OUT" '"id":1'
    assert_contains "MCP mixed modes answers framed id" "$OUT" '"id":2'
    assert_not_contains "MCP mixed modes has no -32700" "$OUT" '"code":-32700'
}

# Framing: a pretty-printed (multi-line) body is read by length, not
# by newline — line-delimited reading could never carry this.
case_mcp_framed_multiline_body() {
    local req=$'{\n  "jsonrpc": "2.0",\n  "id": 3,\n  "method": "ping"\n}'
    OUT=$(mcp_frame "$req" | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP framed multiline body answers id" "$OUT" '"id":3'
    assert_not_contains "MCP framed multiline body has no -32700" "$OUT" '"code":-32700'
}

# Framing: an unparseable Content-Length fails loudly with one -32700
# and the reader ends — the frame boundary is unknown, so the body
# must NOT execute as a standalone message afterwards.
case_mcp_bad_content_length() {
    OUT=$(printf 'Content-Length: abc\r\n\r\n{"jsonrpc":"2.0","id":9,"method":"ping"}' | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP bad Content-Length answers -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP bad Content-Length body is not executed" "$OUT" '"id":9'
    assert_not_contains "MCP bad Content-Length has no result" "$OUT" '"result"'
}

# Framing: a Content-Length past the 16 MiB frame limit is refused
# with one -32700 (same cap as the HTTP transport) and the reader ends.
case_mcp_content_length_too_large() {
    OUT=$(printf 'Content-Length: 16777217\r\n\r\n{}' | "$HASHLINE" mcp 2>/dev/null)
    assert_contains "MCP oversized Content-Length answers -32700" "$OUT" '"code":-32700'
    assert_not_contains "MCP oversized Content-Length has no result" "$OUT" '"result"'
}

case_env_return_anchors() {
    mk f.txt "a
b"
    OUT=$(HASHLINE_RETURN_ANCHORS=1 "$HASHLINE" patch "$WORK/f.txt" "INS.TAIL:
+r" 2>&1)
    assert_exit "env anchors exits 0" 0 $?
    assert_contains "env anchors emits listing" "$OUT" "f.txt#"
    assert_contains "env anchors has fresh line" "$OUT" "|r"
}

# ═════════════════════════════════════════════════════════════════════
# Registry
# ═════════════════════════════════════════════════════════════════════

t "read: basic anchors"                  case_read_basic
t "read: json"                           case_read_json
t "read: empty file"                     case_read_empty_file
t "read: missing file"                   case_read_missing_file
t "read: binary file"                    case_read_binary_file
t "read: crlf"                           case_read_crlf
t "read: unicode"                        case_read_unicode
t "read: no trailing newline"            case_read_no_trailing_newline

t "write: new file"                      case_write_new
t "write: existing needs --force"        case_write_existing_needs_force
t "write: --force"                       case_write_force
t "write: json"                          case_write_json
t "write: --safe"                        case_write_safe

t "remove: file"                         case_remove_file
t "remove: missing"                      case_remove_missing

t "rename: file"                         case_rename_file
t "rename: dst exists"                   case_rename_dst_exists

t "swap: single line"                    case_swap_single
t "swap: multi-line payload"             case_swap_multi_line_payload
t "swap: range"                          case_swap_range
t "swap: empty payload deletes"          case_swap_empty_payload_deletes
t "swap: stale hash"                     case_swap_stale_hash
t "swap: hashless accepted"              case_swap_no_hash_accepted
t "swap: invalid anchor"                 case_swap_invalid_anchor

t "del: single line"                     case_del_single
t "del: range"                           case_del_range
t "del: stale hash"                      case_del_stale_hash
t "del: beyond end"                      case_del_beyond_end

t "ins: INS.PRE valid hash"              case_ins_pre_valid_hash
t "ins: INS.POST valid hash"             case_ins_post_valid_hash
t "ins: INS.PRE stale rejected"          case_ins_pre_stale_hash_rejected
t "ins: INS.POST stale rejected"         case_ins_post_stale_hash_rejected
t "ins: hashless accepted"               case_ins_hashless_accepted
t "ins: INS shorthand validated"         case_ins_shorthand_ins
t "ins: validated vs original snapshot"  case_ins_validated_against_original_snapshot
t "ins: stale after earlier shift"       case_ins_stale_after_earlier_shift
t "ins: HEAD/TAIL"                       case_ins_head_tail
t "patch: structured JSON"                 case_json_patch_structured
t "ins: repeated anchor stacks"          case_ins_repeated_same_anchor_stacks
t "ins: beyond visible lines"            case_ins_beyond_visible_lines
t "ins: symbol-only line hash"           case_ins_symbol_only_line_hash

t "block: SWAP.BLK"                      case_swap_blk
t "block: DEL.BLK"                       case_del_blk
t "block: INS.BLK.POST/PRE"              case_ins_blk_post_pre
t "block: stale hash on all ops"         case_block_stale_hash
t "block: degraded insert hash"          case_block_degraded_insert_hash

t "cut/put: roundtrip"                   case_cut_put_roundtrip
t "cut: stale hash"                      case_cut_stale_hash
t "put: missing register"                case_put_missing_register

t "output: compact"                      case_output_compact
t "output: json"                         case_output_json
t "output: verbose"                      case_output_verbose
t "output: dry-run"                      case_output_dry_run
t "output: emit-anchors"                 case_output_emit_anchors

t "stream: unequal swap"                 case_stream_unequal_swap
t "stream: insert inside range"          case_stream_insert_inside_range
t "stream: crlf"                         case_stream_crlf
t "stream: dry-run"                      case_stream_dry_run
t "stream: verbose"                      case_stream_verbose
t "stream: emit-anchors"                 case_stream_emit_anchors
t "stream: cut/put move down"            case_stream_cut_put_move_down
t "stream: cut/put move up"              case_stream_cut_put_move_up
t "stream: cut/put to head"              case_stream_cut_put_to_head
t "stream: cut without put"              case_stream_cut_without_put
t "stream: cut/put crlf"                 case_stream_cut_put_crlf
t "stream: cut/put dry-run"              case_stream_cut_put_dry_run
t "stream: cut/put verbose"              case_stream_cut_put_verbose
t "stream: cut/put long-jump fallback"   case_stream_cut_put_fallback_long_jump
t "stream: cut/put missing register"     case_stream_cut_put_fallback_missing_register
t "stream: DEL.BLK blank covered by earlier DEL" case_stream_delblk_blank_covered_by_earlier_delete
t "stream: DEL.BLK blank covered by later DEL"  case_stream_delblk_blank_covered_by_later_delete
t "stream: DEL.BLK blank covered by INS.BLK"    case_stream_delblk_blank_covered_by_insblk

t "patch: atomic batch on stale"         case_atomic_batch_on_stale
t "patch: stdin multi-op"                case_patch_stdin_multi_op
t "patch: stale after external change"   case_patch_stale_after_external_change
t "patch: missing file"                  case_patch_missing_file
t "patch: unknown op rejected"           case_patch_unknown_op_rejected
t "patch: empty rejected"                case_patch_empty_rejected
t "patch: hash shift survives insert"    case_patch_hash_shift_survives_insert

t "payload: dash item"                   case_payload_dash_item
t "payload: literal plus"                case_payload_literal_plus
t "payload: unicode"                     case_payload_unicode
t "patch: crlf preserved"                case_patch_crlf_preserved
t "patch: no trailing newline kept"      case_patch_no_trailing_newline_preserved

t "find-block: basic"                    case_find_block
t "find-block: json"                     case_find_block_json
t "find-block: bad anchor"               case_find_block_bad_anchor
t "guide: runs"                          case_guide_runs

t "mcp: INS stale rejected"              case_mcp_ins_stale
t "mcp: INS valid"                       case_mcp_ins_valid
t "mcp: read"                            case_mcp_read
t "mcp: write tool"                      case_mcp_write_tool
t "mcp: remove/rename tools"             case_mcp_remove_rename_tools
t "mcp: prompts/list"                    case_mcp_prompts_list
t "mcp: prompts/get"                     case_mcp_prompts_get
t "mcp: cancelled request"               case_mcp_cancelled_request
t "mcp: progress on read"                case_mcp_progress_on_read
  t "mcp: roots list_changed notification" case_mcp_roots_list_changed_notification
  t "mcp: roots/list response routed"     case_mcp_roots_list_response_routed
  t "mcp: initialize with roots cap"      case_mcp_initialize_with_roots_capability
  t "mcp: framed request"                 case_mcp_framed_request
  t "mcp: framed cancelled request"       case_mcp_framed_cancelled_request
  t "mcp: framed roots list_changed"      case_mcp_framed_roots_list_changed
  t "mcp: framed mixed modes"             case_mcp_framed_mixed_modes
  t "mcp: framed multiline body"          case_mcp_framed_multiline_body
  t "mcp: bad Content-Length"             case_mcp_bad_content_length
  t "mcp: Content-Length too large"       case_mcp_content_length_too_large

t "anchors: qualified SWAP no warning"   case_swap_qualified_no_hashless_warning
t "anchors: bare DEL warns"              case_del_bare_warns_hashless
t "anchors: qualified range no warning"  case_swap_qualified_range_no_warning

t "patch: REM file op"                   case_patch_rem_file_op
t "patch: MV file op"                    case_patch_mv_file_op
t "patch: Abort marker"                  case_patch_abort_marker
t "patch: envelope markers"              case_patch_envelope_markers
t "patch: End of File marker"            case_patch_end_of_file_marker
t "patch: N.=M range syntax"             case_patch_dot_eq_range

t "write: stdin dash"                    case_write_stdin_dash
t "write: /dev/full ENOSPC"              case_write_dev_full_enospc
t "remove: directory refused"            case_remove_directory_refused
t "rename: --force and parent dirs"      case_rename_force_and_parents
t "update: --check --json"               case_update_check_json
t "serve: unix socket roundtrip"         case_serve_unix_socket
t "serve: default socket routing"        case_serve_default_socket_routing
t "env: HASHLINE_RETURN_ANCHORS"         case_env_return_anchors

# ═════════════════════════════════════════════════════════════════════

if [ "$LIST_ONLY" = "1" ]; then exit 0; fi

echo ""
echo "========================================="
echo "  $PASS passed, $FAIL failed, $SKIP skipped ($TOTAL assertions)"
echo "========================================="
if [ "$FAIL" -gt 0 ]; then
    echo "  Failures:"
    for n in "${FAILED_NAMES[@]}"; do echo "    - $n"; done
    exit 1
fi
echo "  All passed."
