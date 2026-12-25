#!/bin/sh
# Tests deploy/select-release. Needs Linux. Usage: tests/select-release.sh [path to script]
set -u
script=$(realpath "${1:-$(dirname "$0")/../deploy/select-release}")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
fails=0

# A store with 1.0.0 installed and 2.0.0 on trial after $1 starts.
store() {
  s="$work/$(date +%N)"; mkdir -p "$s/releases/1.0.0" "$s/releases/2.0.0"
  for v in 1.0.0 2.0.0; do echo x > "$s/releases/$v/pi-music-player"; chmod +x "$s/releases/$v/pi-music-player"; done
  ln -s releases/2.0.0 "$s/current"; ln -s releases/1.0.0 "$s/previous"
  [ -z "${1:-}" ] || echo "2.0.0 $1" > "$s/pending"
}
run() { sh "$script" "$s" > /dev/null; }
check() { # description, expected version, expected pending, expected rejected
  got="$(basename "$(readlink "$s/current")")|$(cat "$s/pending" 2>/dev/null)|$(cat "$s/rejected" 2>/dev/null)"
  if [ "$got" = "$2|$3|$4" ]; then echo "ok   $1"; else echo "FAIL $1: $got"; fails=$((fails + 1)); fi
}

store; run;                              check "normal start changes nothing" 2.0.0 "" ""
store 0; run;                            check "first trial start is counted" 2.0.0 "2.0.0 1" ""
store 0; run; run; run;                  check "three starts are allowed" 2.0.0 "2.0.0 3" ""
store 0; run; run; run; run;             check "fourth start rolls back" 1.0.0 "" 2.0.0
store 3; run; run;                       check "rollback is stable" 1.0.0 "" 2.0.0
store 0; ln -sfn releases/1.0.0 "$s/current"; run
                                         check "power cut before the switch keeps the old version" 1.0.0 "" ""
store; : > "$s/pending"; run;            check "empty trial file is ignored" 2.0.0 "" ""
store; rm "$s/releases/2.0.0/pi-music-player"; run
                                         check "missing app file rolls back" 1.0.0 "" 2.0.0
store 3; rm -r "$s/releases/1.0.0"; run; check "never switches to a missing version" 2.0.0 "" ""
store; rm "$s/current"; run;             check "missing current link recovers" 1.0.0 "" ""
[ "$fails" = 0 ]
