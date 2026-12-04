#!/bin/sh
# Installs triage into the Herdr app: the mod, a layout that shows it where the
# Agents list is, and a key to reach it. Run it from a checkout, or straight from
# GitHub:
#
#   curl -fsSL https://raw.githubusercontent.com/aryan-binazir/herdr-triage/main/herdr-app/install.sh | sh
#
# HERDR_TRIAGE_REF picks the branch or tag to fetch (default: main), HERDR_TRIAGE_KEY
# the key (default: alt-a; empty: none). It needs no Rust: the MCP server is the only
# part that does (see the README).
set -eu

home=${HERDR_APP_HOME:-$HOME/.config/herdr-app}
ref=${HERDR_TRIAGE_REF:-main}
key=${HERDR_TRIAGE_KEY-alt-a}
mod=$home/mods/triage

[ -d "$home" ] || { echo "install.sh: no Herdr app folder at $home: start the app once first" >&2; exit 1; }
here=$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)
fresh=$(mktemp -d)
trap 'rm -rf "$fresh"' EXIT
# One install at a time. This folder is the lock and the one place this run stages in;
# `before` is where the installed mod waits while the new one goes in.
work=$home/triage.install
before=$home/triage.before
if ! mkdir "$work" 2>/dev/null; then
  echo "install.sh: another install is running, or one was killed: if none is, remove $work and run this again" >&2
  exit 1
fi
trap 'rm -rf "$fresh" "$work"' EXIT
trap 'exit 130' HUP INT TERM
# A run that was cut short left the installed mod set aside: it goes back first.
if [ -e "$before" ] && [ ! -e "$mod" ] && [ ! -L "$mod" ]; then mkdir -p "$home/mods"; mv "$before" "$mod"; fi

if [ -f "$here/mods/triage/main.js" ]; then
  cp -R "$here/mods/triage" "$fresh/triage"
else
  mkdir "$fresh/src"
  curl -fsSL "https://github.com/aryan-binazir/herdr-triage/archive/$ref.tar.gz" \
    | tar -xz -C "$fresh/src" --strip-components=1
  [ ! -d "$fresh/src/herdr-app/mods/triage" ] || mv "$fresh/src/herdr-app/mods/triage" "$fresh/triage"
fi
[ -f "$fresh/triage/main.js" ] || { echo "install.sh: could not fetch the mod" >&2; exit 1; }
# The app's own checker reads the new copy where it is, before anything installed is touched.
if command -v herdr-app >/dev/null && ! herdr-app check "$fresh/triage" >/dev/null 2>&1; then
  echo "install.sh: the app cannot load this copy of the mod, so nothing was changed" >&2
  exit 1
fi

if [ -L "$mod" ]; then
  echo "install.sh: $mod is a link, left as it is"
elif [ -e "$before" ]; then
  echo "install.sh: $before holds a mod an earlier run set aside, and one is installed too: move or delete $before, then run this again" >&2
  exit 1
else
  # Staged in the app's folder first, so the swap is two renames, and nothing is deleted
  # but what this run made.
  mkdir -p "$home/mods"
  cp -R "$fresh/triage" "$work/new"
  had=
  [ ! -e "$mod" ] || { mv "$mod" "$before"; had=1; }
  if ! mv "$work/new" "$mod"; then
    if [ -z "$had" ]; then
      echo "install.sh: could not put the mod at $mod" >&2
    elif mv "$before" "$mod"; then
      echo "install.sh: could not put the mod at $mod; what was there is back" >&2
    else
      echo "install.sh: could not put the mod at $mod; the one that was there is at $before" >&2
    fi
    exit 1
  fi
  [ -z "$had" ] || rm -rf "$before"
  echo "install.sh: mod installed at $mod"
fi

show="install.sh: to show it, put {\"mod\": \"triage\"} where your layout has its agents block, and bind a key to \"triage.focus\" in $home/keys.json"
command -v jq >/dev/null || { echo "$show (jq would let this script do it)"; exit 0; }
shown=$(herdr-app status 2>/dev/null | jq -r '.layout // empty') || shown=
[ -n "$shown" ] || { echo "install.sh: the Herdr app is not open; open it and run this again to finish"; exit 0; }

# The layout: a copy of the shown one, with the mod in place of its Agents list. A layout
# that already has the copy's name is used only if it shows the mod: it may be yours.
agents='.. | objects | select(.id? == "agents" and .type? == "block")'
copy=$shown-triage
file=$home/layouts/$copy.json
if grep -qs '"mod": *"triage"' "$home/layouts/$shown.json"; then
  echo "install.sh: layout $shown already shows it"
elif grep -qs '"mod": *"triage"' "$file"; then
  herdr-app do layout.switch "{\"name\":\"$copy\"}" >/dev/null
  echo "install.sh: layout $copy shows it"
elif [ -e "$file" ] || ! jq -e "[$agents] | length == 1" "$home/layouts/$shown.json" >/dev/null 2>&1; then
  echo "$show"
else
  herdr-app do layout.clone "{\"name\":\"$shown\",\"as\":\"$copy\"}" >/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$file" ] && break; sleep 0.3; done
  jq "($agents | .content) = {\"mod\": \"triage\"}" "$file" > "$fresh/layout"
  cat "$fresh/layout" > "$file"
  herdr-app do layout.switch "{\"name\":\"$copy\"}" >/dev/null
  echo "install.sh: layout $copy shows it (ctrl-shift-l switches layouts; $shown is as it was)"
fi

# The key, unless one is already set or this one is taken. Written in place: the file may be a link.
keys=$home/keys.json
if [ -z "$key" ]; then
  :
elif jq -e '[.. | strings | select(. == "triage.focus")] | length > 0' "$keys" >/dev/null 2>&1; then
  echo "install.sh: a key for triage.focus is already set"
elif jq -e --arg key "$key" '.global | has($key) | not' "$keys" >/dev/null 2>&1; then
  jq --arg key "$key" '.global[$key] = "triage.focus"' "$keys" > "$fresh/keys"
  cat "$fresh/keys" > "$keys"
  echo "install.sh: $key focuses the list (change it in $keys)"
else
  echo "install.sh: $key is taken; bind a key to \"triage.focus\" in $keys"
fi
