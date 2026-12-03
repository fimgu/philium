# Prepares a fresh macOS VM once, to become Philium's golden image for throwaway test machines.
# Runs as the VM's auto-login user through `tart exec`. Safe to run again. Never runs on the host.
set -euo pipefail
export PATH="/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:$PATH"
uid=$(id -u)

# The GUI session (auto-login) must be up: the per-user privacy database belongs to it.
for _ in $(seq 1 180); do
  if pgrep -xu "$uid" Finder >/dev/null && pgrep -xu "$uid" tccd >/dev/null; then break; fi
  sleep 1
done
pgrep -xu "$uid" Finder >/dev/null || { echo "The image did not log its user in; Philium needs an auto-login image" >&2; exit 3; }

command -v node >/dev/null || brew install node
command -v git >/dev/null || brew install git
node=$(realpath "$(command -v node)")
clients=("$node" /usr/bin/osascript)
if agent=$(command -v tart-guest-agent); then clients+=("$(realpath "$agent")"); fi

# The runner starts in the GUI session (an Interactive LaunchAgent): only there can it open windows
# that take keyboard focus. The plist stays outside LaunchAgents so the golden image never starts a
# runner without a token; each clone writes its own token, then loads it.
mkdir -p "$HOME/phl" "$HOME/Library/LaunchAgents"
cat > "$HOME/phl/app.philium.runner.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>app.philium.runner</string>
<key>ProgramArguments</key><array><string>$node</string><string>$HOME/phl/runner.mjs</string><string>serve</string></array>
<key>EnvironmentVariables</key><dict><key>PATH</key><string>$PATH</string></dict>
<key>WorkingDirectory</key><string>$HOME/phl</string>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
<key>ProcessType</key><string>Interactive</string>
<key>StandardOutPath</key><string>$HOME/phl/runner.log</string><key>StandardErrorPath</key><string>$HOME/phl/runner.log</string>
</dict></plist>
PLIST

# Privacy grants inside this throwaway VM, so the runner can drive the GUI, read the accessibility
# tree and take screenshots without a person clicking Allow. Both the system database and the
# session's own database (wherever this macOS keeps it: ask the session's tccd) get the rows.
userdb=$(sudo lsof -a -u "$uid" -c tccd -Fn 2>/dev/null | sed -n 's#^n\(/.*/com\.apple\.TCC/TCC\.db\)$#\1#p' | grep -v '^/Library/' | head -1 || true)
[ -n "$userdb" ] || userdb="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
for db in "/Library/Application Support/com.apple.TCC/TCC.db" "$userdb"; do
  for c in "${clients[@]}"; do
    sudo sqlite3 "$db" "INSERT OR REPLACE INTO access(service,client_type,client,auth_value,auth_reason,auth_version,indirect_object_identifier_type,indirect_object_identifier) VALUES
      ('kTCCServiceAppleEvents',1,'$c',2,0,1,0,'com.apple.systemevents'),
      ('kTCCServiceAccessibility',1,'$c',2,0,1,NULL,'UNUSED'),
      ('kTCCServiceScreenCapture',1,'$c',2,0,1,NULL,'UNUSED'),
      ('kTCCServicePostEvent',1,'$c',2,0,1,NULL,'UNUSED');"
  done
done

# Recent macOS also asks again about screen recording from time to time; pre-answer it.
approvals="$HOME/Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist"
mkdir -p "$(dirname "$approvals")"
[ -f "$approvals" ] || plutil -create xml1 "$approvals"
far=$(( $(date +%Y) + 70 ))-01-01T00:00:00Z
for c in "${clients[@]}" /usr/sbin/screencapture; do
  k=$(printf '%s' "$c" | sed 's/\./\\./g')
  plutil -remove "$k" "$approvals" 2>/dev/null || true
  plutil -insert "$k" -dictionary "$approvals"
  for d in kScreenCaptureApprovalLastAlerted kScreenCaptureApprovalLastUsed kScreenCapturePrivacyHintDate; do
    plutil -insert "$k.$d" -date "$far" "$approvals"
  done
  plutil -insert "$k.kScreenCapturePrivacyHintPolicy" -integer 2592000 "$approvals"
  plutil -insert "$k.kScreenCaptureAlertableUsageCount" -integer 0 "$approvals"
done

# Typed text must arrive exactly as sent.
for k in NSAutomaticSpellingCorrectionEnabled NSAutomaticCapitalizationEnabled NSAutomaticPeriodSubstitutionEnabled \
         NSAutomaticQuoteSubstitutionEnabled NSAutomaticDashSubstitutionEnabled NSAutomaticTextCompletionEnabled; do
  defaults write NSGlobalDomain "$k" -bool false
done
# Never sleep or lock while an agent is testing.
sudo pmset -a sleep 0 displaysleep 0 disksleep 0 >/dev/null 2>&1 || true
defaults -currentHost write com.apple.screensaver idleTime -int 0

echo PHILIUM_SETUP_OK
