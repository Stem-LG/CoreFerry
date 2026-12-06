#!/bin/sh
# Grants an app a TCC permission by writing the system TCC database as root, with no prompt.
# Needs SIP off (scripts/disable-sip.sh on the host) and root in the guest.
#
# Usage: sudo sh grant.sh <App.app> [service]   (default service: kTCCServiceScreenCapture)
# Other useful services: kTCCServiceAccessibility, kTCCServicePostEvent, kTCCServiceListenEvent.
set -eu
APP=$1
SERVICE=${2:-kTCCServiceScreenCapture}
DB="/Library/Application Support/com.apple.TCC/TCC.db"
ID=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Contents/Info.plist")

# The grant names the app's designated requirement, so it holds for exactly this signed code.
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
codesign -d -r- "$APP" 2>&1 | sed -n 's/^#* *designated => //p' > "$TMP/req.txt"
csreq -r "$TMP/req.txt" -b "$TMP/req.bin"
HEX=$(xxd -p "$TMP/req.bin" | tr -d '\n')

sqlite3 "$DB" "DELETE FROM access WHERE service='$SERVICE' AND client='$ID';
INSERT INTO access (service, client, client_type, auth_value, auth_reason, auth_version, csreq,
    policy_id, indirect_object_identifier_type, indirect_object_identifier, flags, last_modified)
VALUES ('$SERVICE', '$ID', 0, 2, 4, 1, X'$HEX', NULL, 0, 'UNUSED', 0, CAST(strftime('%s','now') AS INTEGER));"
# tccd caches decisions; it restarts on demand.
killall tccd 2>/dev/null || true
echo "granted $SERVICE to $ID"

# Screen capture without the system window picker has a second check: every 30 days replayd asks
# the user to confirm ("... is requesting to bypass the system private window picker"). It keeps
# its answers per app path in the console user's ScreenCaptureApprovals.plist; an entry whose next
# reminder is far off keeps it from asking.
if [ "$SERVICE" = kTCCServiceScreenCapture ]; then
    USER_NAME=$(stat -f %Su /dev/console)
    USER_HOME=$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory | awk '{print $2}')
    APPROVALS="$USER_HOME/Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist"
    URL="file://$(cd "$APP" && pwd)/"
    sudo -u "$USER_NAME" osascript -l JavaScript - "$APPROVALS" "$URL" <<'EOF'
ObjC.import('Foundation')
function run(argv) {
    const [path, url] = argv
    const fm = $.NSFileManager.defaultManager
    fm.createDirectoryAtPathWithIntermediateDirectoriesAttributesError(
        $(path).stringByDeletingLastPathComponent, true, $(), $())
    const all = $.NSMutableDictionary.dictionaryWithContentsOfFile(path) || $.NSMutableDictionary.dictionary
    const now = $.NSDate.date
    const entry = $.NSMutableDictionary.dictionary
    entry.setObjectForKey(now, 'kScreenCaptureApprovalLastAlerted')
    entry.setObjectForKey(now, 'kScreenCaptureApprovalLastUsed')
    entry.setObjectForKey($.NSDate.dateWithTimeIntervalSince1970(32503680000), 'kScreenCapturePrivacyHintDate') // 3000-01-01
    entry.setObjectForKey($.NSNumber.numberWithInt(2592000), 'kScreenCapturePrivacyHintPolicy')
    entry.setObjectForKey($.NSNumber.numberWithInt(0), 'kScreenCaptureAlertableUsageCount')
    all.setObjectForKey(entry, url)
    if (!all.writeToFileAtomically(path, true)) throw new Error('could not write ' + path)
}
EOF
    killall replayd 2>/dev/null || true
    echo "approved picker bypass for $URL"
fi
