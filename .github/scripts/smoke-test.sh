#!/usr/bin/env bash
# Runs a finished release build in an empty folder, on the system it was built
# for, and checks that it behaves as designed.
#
# Usage: smoke-test.sh <path to the app>
#
# It sends an obviously fake token to Discord. Discord rejects it, which proves
# that DNS, encrypted connections, and certificate checks work on this system.
set -euo pipefail

app_source=$1
folder=$(mktemp -d)
cp "$app_source" "$folder/"
app="$folder/$(basename "$app_source")"
cd "$folder"

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) system=windows ;;
  Darwin) system=macos ;;
  *) system=linux ;;
esac
echo "Testing $app on $system"

fail() {
  echo "FAILED: $*" >&2
  exit 1
}

# expect <exit code> <text the output must contain> [arguments...]
expect() {
  local code=$1 text=$2
  shift 2
  local output status=0
  # No terminal input, so the first-time setup never waits for answers.
  output=$("$app" "$@" 2>&1 </dev/null) || status=$?
  printf '$ onelastdua %s\n%s\n\n' "$*" "$output"
  [[ $status -eq $code ]] || fail "'onelastdua $*' exited with $status, expected $code"
  [[ $output == *"$text"* ]] || fail "'onelastdua $*' did not print: $text"
}

expect 0 "autostart on" help
expect 1 "Unknown command." start
# `stop` stops every running copy, so only check it on throwaway CI machines.
if [[ ${CI:-} == true ]]; then
  expect 0 "OneLastDua is not running." stop
fi
expect 1 "copy config.example.toml to config.toml"

printf 'discord_token = "MTAw.fake-token.for-tests-only"\n' >config.toml
expect 1 "Discord rejected the bot token."
[[ -f onelastdua.db ]] || fail "the database was not created"
[[ -f onelastdua.lock && ! -s onelastdua.lock ]] || fail "the lock file is missing or not empty"

if [[ $system != windows ]]; then
  mode=$(ls -l onelastdua.db | cut -c1-10)
  [[ $mode == "-rw-------" ]] || fail "the database is readable by others ($mode)"
fi

# Autostart writes a real startup entry, so it only runs on throwaway CI machines.
if [[ ${CI:-} == true ]]; then
  # `stop` must also turn autostart off, so a stopped bot stays stopped after login.
  case $system in
    macos)
      agent="$HOME/Library/LaunchAgents/onelastdua.plist"
      expect 0 "Autostart is on." autostart on
      plutil -lint "$agent" || fail "the launchd agent is not a valid plist"
      # Only the end of the path is compared: macOS may report /var as /private/var.
      grep -qF "$(basename "$folder")/onelastdua</string>" "$agent" \
        || fail "the launchd agent does not point to the app"
      expect 0 "Autostart is now off." stop
      [[ ! -e $agent ]] || fail "the launchd agent was not removed"
      ;;
    windows)
      run_key='HKCU\Software\Microsoft\Windows\CurrentVersion\Run'
      expect 0 "Autostart is on." autostart on
      # Git Bash would otherwise rewrite "/v" into a file path.
      MSYS_NO_PATHCONV=1 reg query "$run_key" /v OneLastDua | grep -qi "onelastdua.exe" \
        || fail "the Run registry entry is missing"
      expect 0 "Autostart is now off." stop
      if MSYS_NO_PATHCONV=1 reg query "$run_key" /v OneLastDua >/dev/null 2>&1; then
        fail "the Run registry entry was not removed"
      fi
      ;;
    linux)
      if systemctl --user show-environment >/dev/null 2>&1; then
        unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/onelastdua.service"
        expect 0 "Autostart is on." autostart on
        systemd-analyze --user verify "$unit" || fail "the systemd unit is not valid"
        systemctl --user is-enabled onelastdua.service || fail "the service is not enabled"
        expect 0 "Autostart is now off." stop
        [[ ! -e $unit ]] || fail "the systemd unit was not removed"
      else
        echo "Skipped autostart: no systemd user session on this machine."
      fi
      ;;
  esac
fi

echo "All smoke tests passed on $system."
