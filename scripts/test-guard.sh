#!/usr/bin/env bash
# Table test for astlens-guard.sh and `astlens guard`; run from anywhere. Needs jq.
set -u
SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_DIR=$(cd "$SCRIPT_DIR/.." && pwd)
GUARD=$SCRIPT_DIR/astlens-guard.sh
if [ -n "${ASTLENS_TEST_BIN:-}" ]; then
  BIN=$ASTLENS_TEST_BIN
else
  CARGO_BIN=$(command -v cargo || true)
  [ -n "$CARGO_BIN" ] || CARGO_BIN="$HOME/.cargo/bin/cargo"
  "$CARGO_BIN" build --quiet --locked --manifest-path "$REPO_DIR/Cargo.toml" || exit 1
  BIN="$REPO_DIR/target/debug/astlens"
fi
WS=$(mktemp -d)
OUTSIDE=$(mktemp -d)
trap 'rm -rf "$WS" "$OUTSIDE"' EXIT
mkdir -p "$WS/src"
echo 'fn main() {}' >"$WS/src/main.rs"
ln -s src/main.rs "$WS/notes.md"
ln -s notes.md "$WS/alias"
ln -s "$WS/src/main.rs" "$OUTSIDE/notes.md"
ln -s "$WS" "$OUTSIDE/project"
echo 'fn dependency() {}' >"$OUTSIDE/dependency.rs"
ln -s "$OUTSIDE/dependency.rs" "$WS/dependency.md"
ln -s README.md "$WS/alias.rs"
echo 'fn a() {}' >"$WS/src/a.rs"
echo 'fn b() {}' >"$WS/src/tiếng việt.rs"
echo '# hi' >"$WS/README.md"
# Keep this fixture distinct from notes.md on case-insensitive filesystems.
echo '# hi' >"$WS/UPPER.MD"
echo 'fn up() {}' >"$WS/src/UP.RS"
echo 'int x;' >"$WS/src/x.c++"
echo 'int y;' >"$WS/src/y.H++"
echo 'int i;' >"$WS/src/z.inl"
echo 'int z;' >"$WS/src/z.ipp"
echo 'int c;' >"$WS/src/t.tcc"
echo 'int t;' >"$WS/src/t.tpp"
echo 'func p():' >"$WS/src/player.GD"
echo 'def a; end' >"$WS/src/cart.rb"
echo 'Gem::Specification.new' >"$WS/src/shop.GEMSPEC"
echo 'run App' >"$WS/config.RU"
echo 'json.a 1' >"$WS/src/show.jbuilder"
echo 'robe' >"$WS/src/robe.txt"
# Different basenames avoid collisions on case-insensitive filesystems.
echo 'local value = 1' >"$WS/src/module.lua"
echo 'return 2' >"$WS/src/UPPER_SCRIPT.LUA"
echo 'return 3' >"$OUTSIDE/dependency.lua"
echo 'local value: number = 1' >"$WS/src/typed.luau"
# Different basenames avoid collisions on case-insensitive filesystems.
echo '<?php $value = 1;' >"$WS/src/page.php"
echo '<?php return 2;' >"$WS/src/UPPER_HANDLER.PHP"
echo '<?php return 3;' >"$OUTSIDE/dependency.php"
echo '<?php return 4;' >"$WS/src/legacy.phtml"
# Different basenames avoid collisions on case-insensitive filesystems.
echo 'val value = 1' >"$WS/src/main.kt"
echo 'val value = 2' >"$WS/src/build.kts"
echo 'val value = 3' >"$WS/src/UPPER_CLASS.KT"
echo 'val value = 4' >"$WS/src/UPPER_BUILD.KTS"
echo 'val value = 5' >"$OUTSIDE/dependency.kt"
echo 'val value = 6' >"$OUTSIDE/dependency.kts"
# Different basenames avoid collisions on case-insensitive filesystems.
echo 'let value = 1' >"$WS/src/main.swift"
echo 'let value = 2' >"$WS/src/UPPER_VIEW.SWIFT"
echo 'let value = 3' >"$OUTSIDE/dependency.swift"
# Different basenames avoid collisions on case-insensitive filesystems.
echo 'var value = 1;' >"$WS/src/main.dart"
echo 'var value = 2;' >"$WS/src/UPPER_WIDGET.DART"
echo 'var value = 3;' >"$OUTSIDE/dependency.dart"
fail=0

# verdict <mode> <tool> <json tool_input>
verdict() {
  local mode=$1 payload json
  payload=$(jq -n --arg t "$2" --arg c "$WS" --argjson i "$3" '{tool_name: $t, cwd: $c, tool_input: $i}')
  if [ "$mode" = "sh" ]; then
    json=$(bash "$GUARD" <<<"$payload") || {
      printf 'FAIL sh guard crashed on: %s\n' "$3" >&2
      fail=1
      return
    }
  else
    json=$("$BIN" guard <<<"$payload") || {
      printf 'FAIL bin guard crashed on: %s\n' "$3" >&2
      fail=1
      return
    }
  fi
  jq -r '.hookSpecificOutput.permissionDecision // empty' <<<"$json" || {
    printf 'FAIL %s guard printed bad JSON on: %s\n' "$mode" "$3" >&2
    fail=1
  }
}

expect() {
  local want=$1 tool=$2 json=$3 label=$4 got mode
  for mode in sh bin; do
    got=$(verdict "$mode" "$tool" "$json")
    [ -n "$got" ] || got=allow
    if [ "$got" != "$want" ]; then
      printf 'FAIL (%s) %s: want %s, got %s\n' "$mode" "$label" "$want" "$got"
      fail=1
    fi
  done
}

bash_cmd() { expect "$1" Bash "$(jq -n --arg c "$2" '{command: $c}')" "$2"; }

expect deny Read "{\"file_path\": \"$WS/src/main.rs\"}" 'Read whole file'
expect deny Read "{\"file_path\": \"$WS/notes.md\"}" 'Read source through symlink'
expect deny Read "{\"file_path\": \"$WS/alias\"}" 'Read source through symlink chain without extension'
expect deny Read "{\"file_path\": \"$OUTSIDE/notes.md\"}" 'Read outside alias of workspace source'
expect deny Read "{\"file_path\": \"$OUTSIDE/project/src/main.rs\"}" 'Read through workspace directory alias'
expect allow Read "{\"file_path\": \"$WS/notes.md\", \"limit\": 50}" 'Read limited through source alias'
expect allow Read "{\"file_path\": \"$WS/dependency.md\"}" 'Read alias of outside source'
expect deny Read "{\"file_path\": \"$WS/alias.rs\"}" 'Read source extension alias of non-code file'
expect deny Grep '{"pattern": "x", "path": "notes.md"}' 'Grep source alias'
bash_cmd deny "cat $OUTSIDE/notes.md"
bash_cmd deny "grep foo $OUTSIDE/notes.md"
expect allow Read "{\"file_path\": \"$WS/src/main.rs\", \"limit\": 50}" 'Read limited'
expect allow Read '{"file_path": "/etc/x.rs"}' 'Read outside workspace'
expect deny Read "{\"file_path\": \"$WS/src/UP.RS\"}" 'Read upper-case extension'
expect deny Read "{\"file_path\": \"$WS/src/x.c++\"}" 'Read .c++'
expect deny Read "{\"file_path\": \"$WS/src/z.ipp\"}" 'Read .ipp'
expect deny Read "{\"file_path\": \"$WS/src/player.GD\"}" 'Read .gd'
expect deny Grep '{"pattern": "x", "type": "gdscript"}' 'Grep gdscript type'
expect deny Read "{\"file_path\": \"$WS/src/cart.rb\"}" 'Read .rb'
expect deny Read "{\"file_path\": \"$WS/src/shop.GEMSPEC\"}" 'Read .gemspec'
expect deny Read "{\"file_path\": \"$WS/config.RU\"}" 'Read .ru'
expect deny Read "{\"file_path\": \"$WS/src/show.jbuilder\"}" 'Read .jbuilder'
expect deny Grep '{"pattern": "x", "type": "ruby"}' 'Grep ruby type'
expect deny Grep '{"pattern": "x", "glob": "*.rake"}' 'Grep .rake glob'
expect allow Read "{\"file_path\": \"$WS/src/robe.txt\"}" 'Read .txt with letters of rb'
expect deny Read "{\"file_path\": \"$WS/src/module.lua\"}" 'Read .lua'
expect deny Read "{\"file_path\": \"$WS/src/UPPER_SCRIPT.LUA\"}" 'Read upper-case .LUA'
expect allow Read "{\"file_path\": \"$WS/src/module.lua\", \"limit\": 50}" 'Read limited Lua'
expect allow Read "{\"file_path\": \"$OUTSIDE/dependency.lua\"}" 'Read Lua outside workspace'
expect allow Read "{\"file_path\": \"$WS/src/typed.luau\"}" 'Read unsupported .luau'
expect deny Grep '{"pattern": "value", "type": "lua"}' 'Grep Lua type'
expect deny Grep '{"pattern": "value", "glob": "*.lua"}' 'Grep .lua glob'
expect deny Grep '{"pattern": "value", "glob": "*.LUA"}' 'Grep upper-case .LUA glob'
expect deny Grep '{"pattern": "value", "glob": "*.{md,lua}"}' 'Grep Lua in brace glob'
expect allow Grep '{"pattern": "value", "glob": "*.luau"}' 'Grep unsupported .luau glob'
bash_cmd deny 'cat src/module.lua'
bash_cmd deny 'cat src/UPPER_SCRIPT.LUA'
bash_cmd deny 'rg value src/module.lua'
bash_cmd deny 'rg value src/UPPER_SCRIPT.LUA'
bash_cmd deny 'rg --type lua value .'
bash_cmd deny 'rg -tlua value .'
bash_cmd deny 'rg -g "*.lua" value .'
bash_cmd deny 'rg -g "*.LUA" value .'
bash_cmd allow 'head -n 50 src/module.lua'
bash_cmd allow "cat $OUTSIDE/dependency.lua"
bash_cmd allow 'cat src/typed.luau'
bash_cmd allow 'rg -g "*.luau" value .'
expect deny Read "{\"file_path\": \"$WS/src/page.php\"}" 'Read .php'
expect deny Read "{\"file_path\": \"$WS/src/UPPER_HANDLER.PHP\"}" 'Read upper-case .PHP'
expect allow Read "{\"file_path\": \"$WS/src/page.php\", \"limit\": 50}" 'Read limited PHP'
expect allow Read "{\"file_path\": \"$OUTSIDE/dependency.php\"}" 'Read PHP outside workspace'
expect allow Read "{\"file_path\": \"$WS/src/legacy.phtml\"}" 'Read unsupported .phtml'
expect deny Grep '{"pattern": "value", "type": "php"}' 'Grep PHP type'
expect deny Grep '{"pattern": "value", "glob": "*.php"}' 'Grep .php glob'
expect deny Grep '{"pattern": "value", "glob": "*.PHP"}' 'Grep upper-case .PHP glob'
expect deny Grep '{"pattern": "value", "glob": "*.{md,php}"}' 'Grep PHP in brace glob'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE/dependency.php\"}" 'Grep PHP outside workspace'
expect allow Grep '{"pattern": "value", "glob": "*.phtml"}' 'Grep unsupported .phtml glob'
bash_cmd deny 'cat src/page.php'
bash_cmd deny 'cat src/UPPER_HANDLER.PHP'
bash_cmd deny 'rg value src/page.php'
bash_cmd deny 'rg value src/UPPER_HANDLER.PHP'
bash_cmd deny 'rg --type php value .'
bash_cmd deny 'rg -tphp value .'
bash_cmd deny 'rg -g "*.php" value .'
bash_cmd deny 'rg -g "*.PHP" value .'
bash_cmd allow 'head -n 50 src/page.php'
bash_cmd allow "cat $OUTSIDE/dependency.php"
bash_cmd allow "rg value $OUTSIDE/dependency.php"
bash_cmd allow 'cat src/legacy.phtml'
bash_cmd allow 'rg -g "*.phtml" value .'
for ext in kt kts; do
  if [ "$ext" = kt ]; then
    kotlin_file=main.kt
    kotlin_upper=UPPER_CLASS.KT
    kotlin_upper_ext=KT
  else
    kotlin_file=build.kts
    kotlin_upper=UPPER_BUILD.KTS
    kotlin_upper_ext=KTS
  fi
  expect deny Read "{\"file_path\": \"$WS/src/$kotlin_file\"}" "Read .$ext"
  expect deny Read "{\"file_path\": \"$WS/src/$kotlin_upper\"}" "Read upper-case .$kotlin_upper_ext"
  expect allow Read "{\"file_path\": \"$WS/src/$kotlin_file\", \"limit\": 50}" "Read limited Kotlin .$ext"
  expect allow Read "{\"file_path\": \"$OUTSIDE/dependency.$ext\"}" "Read Kotlin .$ext outside workspace"
  expect deny Grep "{\"pattern\": \"value\", \"glob\": \"*.$ext\"}" "Grep .$ext glob"
  expect deny Grep "{\"pattern\": \"value\", \"glob\": \"*.$kotlin_upper_ext\"}" "Grep upper-case .$kotlin_upper_ext glob"
  expect deny Grep "{\"pattern\": \"value\", \"glob\": \"*.{md,$ext}\"}" "Grep Kotlin .$ext in brace glob"
  expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE/dependency.$ext\"}" "Grep Kotlin .$ext outside workspace"
  bash_cmd deny "cat src/$kotlin_file"
  bash_cmd deny "cat src/$kotlin_upper"
  bash_cmd deny "rg value src/$kotlin_file"
  bash_cmd deny "rg value src/$kotlin_upper"
  bash_cmd deny "rg -g '*.$ext' value ."
  bash_cmd deny "rg -g '*.$kotlin_upper_ext' value ."
  bash_cmd allow "head -n 50 src/$kotlin_file"
  bash_cmd allow "cat $OUTSIDE/dependency.$ext"
  bash_cmd allow "rg value $OUTSIDE/dependency.$ext"
done
expect deny Grep '{"pattern": "value", "type": "kotlin"}' 'Grep Kotlin type'
bash_cmd deny 'rg --type kotlin value .'
bash_cmd deny 'rg -tkotlin value .'
expect deny Read "{\"file_path\": \"$WS/src/main.swift\"}" 'Read .swift'
expect deny Read "{\"file_path\": \"$WS/src/UPPER_VIEW.SWIFT\"}" 'Read upper-case .SWIFT'
expect allow Read "{\"file_path\": \"$WS/src/main.swift\", \"limit\": 50}" 'Read limited Swift'
expect allow Read "{\"file_path\": \"$OUTSIDE/dependency.swift\"}" 'Read Swift outside workspace'
expect deny Grep '{"pattern": "value", "glob": "*.swift"}' 'Grep .swift glob'
expect deny Grep '{"pattern": "value", "glob": "*.SWIFT"}' 'Grep upper-case .SWIFT glob'
expect deny Grep '{"pattern": "value", "glob": "*.{md,swift}"}' 'Grep Swift in brace glob'
expect deny Grep "{\"pattern\": \"value\", \"path\": \"$WS/src/main.swift\"}" 'Grep Swift source path'
expect deny Grep '{"pattern": "value", "type": "swift"}' 'Grep Swift type'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE/dependency.swift\"}" 'Grep Swift outside workspace'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE\", \"glob\": \"*.swift\"}" 'Grep Swift glob outside workspace'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE\", \"type\": \"swift\"}" 'Grep Swift type outside workspace'
bash_cmd deny 'cat src/main.swift'
bash_cmd deny 'cat src/UPPER_VIEW.SWIFT'
bash_cmd deny 'rg value src/main.swift'
bash_cmd deny 'rg value src/UPPER_VIEW.SWIFT'
bash_cmd deny 'rg -g "*.swift" value .'
bash_cmd deny 'rg -g "*.SWIFT" value .'
bash_cmd deny 'rg --type swift value .'
bash_cmd deny 'rg -tswift value .'
bash_cmd allow 'head -n 50 src/main.swift'
bash_cmd allow "cat $OUTSIDE/dependency.swift"
bash_cmd allow "rg value $OUTSIDE/dependency.swift"
bash_cmd allow "rg -g '*.swift' value $OUTSIDE"
bash_cmd allow "rg --type swift value $OUTSIDE"
expect deny Read "{\"file_path\": \"$WS/src/main.dart\"}" 'Read .dart'
expect deny Read "{\"file_path\": \"$WS/src/UPPER_WIDGET.DART\"}" 'Read upper-case .DART'
expect allow Read "{\"file_path\": \"$WS/src/main.dart\", \"limit\": 50}" 'Read limited Dart'
expect allow Read "{\"file_path\": \"$OUTSIDE/dependency.dart\"}" 'Read Dart outside workspace'
expect deny Grep '{"pattern": "value", "glob": "*.dart"}' 'Grep .dart glob'
expect deny Grep '{"pattern": "value", "glob": "*.DART"}' 'Grep upper-case .DART glob'
expect deny Grep '{"pattern": "value", "glob": "*.{md,dart}"}' 'Grep Dart in brace glob'
expect deny Grep "{\"pattern\": \"value\", \"path\": \"$WS/src/main.dart\"}" 'Grep Dart source path'
expect deny Grep '{"pattern": "value", "type": "dart"}' 'Grep Dart type'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE/dependency.dart\"}" 'Grep Dart outside workspace'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE\", \"glob\": \"*.dart\"}" 'Grep Dart glob outside workspace'
expect allow Grep "{\"pattern\": \"value\", \"path\": \"$OUTSIDE\", \"type\": \"dart\"}" 'Grep Dart type outside workspace'
bash_cmd deny 'cat src/main.dart'
bash_cmd deny 'cat src/UPPER_WIDGET.DART'
bash_cmd deny 'rg value src/main.dart'
bash_cmd deny 'rg value src/UPPER_WIDGET.DART'
bash_cmd deny 'rg -g "*.dart" value .'
bash_cmd deny 'rg -g "*.DART" value .'
bash_cmd deny 'rg --type dart value .'
bash_cmd deny 'rg -tdart value .'
bash_cmd allow 'head -n 50 src/main.dart'
bash_cmd allow "cat $OUTSIDE/dependency.dart"
bash_cmd allow "rg value $OUTSIDE/dependency.dart"
bash_cmd allow "rg -g '*.dart' value $OUTSIDE"
bash_cmd allow "rg --type dart value $OUTSIDE"
expect allow Read "{\"file_path\": \"$WS/UPPER.MD\"}" 'Read upper-case non-code'
expect deny Grep '{"pattern": "x", "glob": "*.RS"}' 'Grep upper-case glob'
expect deny Grep '{"pattern": "x", "glob": "*.c++"}' 'Grep .c++ glob'
expect deny Grep '{"pattern": "x", "glob": "*.INL"}' 'Grep .INL glob'
expect allow Grep '{"pattern": "x", "glob": "*.MD"}' 'Grep upper-case non-code glob'
bash_cmd deny 'cat src/UP.RS'
bash_cmd deny 'cat src/x.c++'
bash_cmd deny 'head -n 5000 src/y.H++'
bash_cmd deny 'cat src/z.inl'
bash_cmd deny 'sed -n 1,5000p src/t.tcc'
bash_cmd deny 'sed -n 1,5000p src/t.tpp'
bash_cmd allow 'head src/y.H++'
bash_cmd allow 'head src/main.rs'
bash_cmd deny 'grep foo src/UP.RS'
bash_cmd deny 'grep --include=*.c++ -r foo .'
bash_cmd allow 'cat UPPER.MD'
bash_cmd allow 'cat src'

while IFS= read -r c; do [ -n "$c" ] && bash_cmd deny "$c"; done <<'CASES'
grep -rn foo src
git -C . grep .
git --no-pager -C . grep .
rtk grep foo src
cat src/main.rs
time -p cat src/main.rs
time -pv cat src/main.rs
/usr/bin/time -f '%E' -o timing.txt cat src/main.rs
nice -n 5 cat src/main.rs
nice --adjustment=5 cat src/main.rs
sudo -u root cat src/main.rs
sudo -nu root cat src/main.rs
sudo -D src cat main.rs
command -p cat src/main.rs
exec -a reader cat src/main.rs
env -i cat src/main.rs
env - cat src/main.rs
env -u LANG cat src/main.rs
env --unset=LANG cat src/main.rs
env -C src cat main.rs
env -S 'cat src/main.rs'
time -p env -i nice -n5 cat src/main.rs
cat notes.md
cat alias
cat notes.*
cat alias.rs
grep foo notes.md
cat src/main.rs >/tmp/copy
cat src/main.rs>/tmp/copy
cat src/main.rs >>/tmp/copy
cat src/main.rs 1>>/tmp/copy
cat src/main.rs >/dev/stdout
cat src/main.rs > /dev/stdout
cat src/main.rs >/tmp/copy | wc -l
cat src/main.rs > /tmp/copy | head -n 50
cat<src/main.rs>/tmp/copy
cat -n src/main.rs
cat README.md src/main.rs
cat src/*
cat src/*.rs
cat src/*.{rs,py}
cat < src/main.rs
cat src/main.rs 2>/dev/null
cd src && cat main.rs
cd -P src && cat main.rs
cd -P src missing; cat src/main.rs
cd -- src && cat main.rs
cd missing && cat src/main.rs
cd missing; cat src/main.rs
if true; then cat src/main.rs; fi
tac src/main.rs
nl src/main.rs
less src/main.rs
more src/main.rs
bat src/main.rs
rtk read src/main.rs
rtk read -n src/main.rs
rtk read --head-lines 2000 src/main.rs
rtk bypass cat src/main.rs
rtk smart src/main.rs
sed -n 1,400p src/main.rs
sed -n /foo/p src/main.rs
sed s/a/b/ src/main.rs
sed 1,5p src/main.rs
head -n 2000 src/main.rs
head -2000 src/main.rs
head -c 100000 src/main.rs
head -n -5 src/main.rs
tail -n +5 src/main.rs
awk 1 src/main.rs
awk -F: '{print $1}' src/main.rs
cat src/main.rs | grep foo
cat src/main.rs | head -n 2000
cat src/main.rs | less
"cat" "src/main.rs"
/bin/cat src/main.rs
cat "src/tiếng việt.rs"
sed 999q src/main.rs
| cat src/main.rs
| cat src/main.rs |
CASES

while IFS= read -r c; do [ -n "$c" ] && bash_cmd allow "$c"; done <<'CASES'
cat README.md
cat dependency.md
head -n 50 notes.md
cat /etc/hostname
cat src
cat README*
cat nosuch.rs
cat src/main.rs | wc -l
cat src/main.rs | time -p wc -l
time -p cat src/main.rs | head -n 50
env -i cargo test
env --version
time -p cat README.md
command -pv cat src/main.rs
nice -n 5 head -n 50 src/main.rs
cat src/main.rs | rtk wc -l
cat src/main.rs | sha256sum
cat src/main.rs | head -n 50
cat src/main.rs | sed -n 1,50p
cat src/main.rs > /dev/null
cat src/main.rs >/dev/null
cat src/main.rs>/dev/null
cat src/main.rs 1>>/dev/null
cat src/main.rs >/dev/null 2>&1
head -n 50 src/main.rs >/tmp/copy
cat > src/new.rs
cat >> src/main.rs
head src/main.rs
head -n 50 src/main.rs
head -50 src/main.rs
tail -n 50 src/main.rs
sed -n 1,50p src/main.rs
sed -n '10,20p' src/main.rs
sed -n 5p src/main.rs
sed -i s/a/b/ src/main.rs
sed -n 1,400p src/main.rs | wc -l
rtk read --head-lines 50 src/main.rs
rtk read -m 100 src/main.rs
rtk read README.md
read line
smart src/main.rs
ls | head -5
ls | awk '{print $1*2}'
ls | sed s/a*/b/
echo cat src/main.rs
echo src/main.rs | head -1
git log --oneline | head -5
cargo test 2>&1 | tail -20
sed 10q src/main.rs
concat src/main.rs
head-to-head src/main.rs
cargo build src/main.rs
head -n 50 "src/tiếng việt.rs"
CASES

# Heredoc bodies are data: the commands inside must not count.
bash_cmd allow "cat > notes.md <<'END'
cat src/main.rs
grep -rn foo src
END"
bash_cmd deny "cat > notes.md <<END
text
END
cat src/main.rs"
bash_cmd deny "cat > notes.md <<END
dòng tiếng Việt với *
END
cat src/main.rs"
bash_cmd allow "cat <<-END
	cat src/main.rs
	END"
bash_cmd allow "git commit -m \"\$(cat <<'END'
cat src/main.rs
END
)\""

# .. never leaves or re-enters the workspace by spelling alone.
expect allow Read "{\"file_path\": \"$WS/src/../../elsewhere/x.rs\"}" 'Read .. outside'
expect deny Read "{\"file_path\": \"/nowhere/..$WS/src/main.rs\"}" 'Read .. back inside'
bash_cmd allow "cat ../../x.rs"

# OpenCode's shell starts in workdir; the workspace stays cwd.
workdir_cmd() {
  expect "$1" Bash "$(jq -n --arg c "$2" --arg w "$3" '{command: $c, workdir: $w}')" "$2 (workdir $3)"
}
workdir_cmd deny "cat $WS/src/main.rs" /tmp
workdir_cmd deny "cat main.rs" src
workdir_cmd deny "cat main.rs" "$WS/src"
workdir_cmd allow "cat main.rs" /tmp
workdir_cmd allow "cat /etc/x.rs" /

# Both wrappers recommend the batched tools with the client's own names.
for runner in "bash $GUARD" "$BIN guard"; do
  for opencode in 0 1; do
    prefix=mcp__astlens__
    if [ "$opencode" = 1 ]; then prefix=astlens_; fi
    reason=$(jq -n --arg c "$WS" \
      '{tool_name: "Read", cwd: $c, tool_input: {file_path: "src/main.rs"}}' |
      ASTLENS_OPENCODE=$opencode $runner | jq -r '.hookSpecificOutput.permissionDecisionReason // empty')
    # ToolSearch uses qualified names, while its prose may name tools without
    # the provider prefix. Verify names separately from recommendation order.
    if [[ "$reason" != *"${prefix}read_symbols"* || "$reason" != *"${prefix}get_context"* ]]; then
      printf 'FAIL batch read tool names (%s/%s): %s\n' "$runner" "$opencode" "$reason"; fail=1
    fi
    case "$reason" in
      *"read_symbols for known symbols across files;"*"get_context symbol/text/regex"*"config/docs"*"optional task mode"*"max_tokens 2000–4000"*"known small file"*"after 2–3 retrieval calls reassess"*"edit and test when sufficient"*"not a cap"*) ;;
      *) printf 'FAIL batch read hint (%s/%s): %s\n' "$runner" "$opencode" "$reason"; fail=1 ;;
    esac
    reason=$(jq -n --arg c "$WS" \
      '{tool_name: "Grep", cwd: $c, tool_input: {pattern: "main", glob: "*.rs"}}' |
      ASTLENS_OPENCODE=$opencode $runner | jq -r '.hookSpecificOutput.permissionDecisionReason // empty')
    case "$reason" in
      *"${prefix}get_context"*"config/docs"*"search_text for raw matches only"*"Avoid search/read loops"*) ;;
      *) printf 'FAIL context search hint (%s/%s): %s\n' "$runner" "$opencode" "$reason"; fail=1 ;;
    esac
  done
done

# Native Rust Antigravity guard tracks workspace root and enforces PreToolUse without python3.
mkdir -p "$WS/.cache/astlens"
agy_verdict() {
  local tool=$1 args_json=$2
  ASTLENS_CACHE_DIR="$WS/.cache/astlens" jq -n --arg c "$WS" --arg t "$tool" --argjson a "$args_json" \
    '{hookEventName: "PreToolUse", cwd: $c, toolCall: {name: $t, args: $a}}' |
    ASTLENS_CACHE_DIR="$WS/.cache/astlens" "$BIN" guard --client antigravity
}

out=$(agy_verdict read_file "{\"Path\": \"$WS/src/main.rs\"}")
[ "$(jq -r '.decision' <<<"$out")" = "deny" ] || { printf 'FAIL agy whole read: %s\n' "$out"; fail=1; }
case "$(jq -r '.reason' <<<"$out")" in
  *call_mcp_tool*read_symbols*get_context*"optional task mode"*"max_tokens 2000–4000"*"known small file"*"after 2–3 retrieval calls reassess"*"edit and test when sufficient"*"not a cap"*) ;;
  *) printf 'FAIL agy reason: %s\n' "$out"; fail=1 ;;
esac

out=$(agy_verdict read_file "{\"Path\": \"$WS/src/main.rs\", \"StartLine\": 1, \"EndLine\": 50}")
[ "$(jq -r '.decision' <<<"$out")" = "allow" ] || { printf 'FAIL agy bounded read: %s\n' "$out"; fail=1; }

out=$(agy_verdict run_command '{"CommandLine": "cat src/main.rs"}')
[ "$(jq -r '.decision' <<<"$out")" = "deny" ] || { printf 'FAIL agy cat: %s\n' "$out"; fail=1; }

got_root=$(cat "$WS/.cache/astlens/antigravity_root" 2>/dev/null || true)
want_root=$(cd "$WS" && pwd -P)
[ "$got_root" = "$want_root" ] || { printf 'FAIL agy root cache: want %s, got %s\n' "$want_root" "$got_root"; fail=1; }

((fail)) && exit 1
echo 'guard: all cases pass'
