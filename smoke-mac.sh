mkdir -p shots; bad=0
D=$(find app -name '*.dmg' | head -1); echo "$D"; hdiutil attach -nobrowse -mountpoint /tmp/dmg "$D" | tail -1
A=$(ls -d /tmp/dmg/*.app); cp -R "$A" /Applications/; hdiutil detach /tmp/dmg >/dev/null; A="/Applications/$(basename "$A")"
codesign -dv "$A" 2>&1 | grep -E 'Signature|TeamIdentifier|Authority'; codesign --verify --deep --strict "$A" 2>&1 | tail -2; spctl -a -vv "$A" 2>&1 | head -3
/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$A/Contents/Info.plist"; file "$A"/Contents/MacOS/*
ours() { ps -axo pid=,comm= | grep -E "Saint Hyper Agent.app" | grep -v grep; }
for round in 1 2; do
  open -a "$A" --stdout "$PWD/shots/out$round.log" --stderr "$PWD/shots/err$round.log"; sleep 35; screencapture -x "shots/start$round.png"
  echo "ROUND $round"; ours
  P=$(pgrep -f 'saint-server' | head -1)
  port=$(lsof -nP -a -p "$P" -iTCP -sTCP:LISTEN 2>/dev/null | awk 'NR==2{print $9}' | sed 's/.*://')
  if [ -n "$port" ]; then curl -s -m 10 -o /dev/null -w "  server on $port: %{http_code} %{size_download} bytes\n" "http://127.0.0.1:$port/"; else echo "BAD: no server"; bad=1; fi
  osascript -e 'tell application "Saint Hyper Agent" to quit' 2>&1 | head -2; sleep 12; screencapture -x "shots/closed$round.png"
  echo "  after quit:"; ours; if [ -n "$(ours)" ]; then pkill -TERM -f 'MacOS/saint-desktop'; sleep 8; echo "  after TERM:"; ours; [ -n "$(ours)" ] && bad=1; pkill -9 -f 'Saint Hyper Agent.app'; fi
done
ls ~/.saint/userdata; echo "bad=$bad"; exit $bad
