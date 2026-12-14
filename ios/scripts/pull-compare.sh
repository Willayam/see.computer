#!/bin/sh
# Copy the private transcription comparison log from a connected iPhone.
# Usage: pull-compare.sh [destination] [device id]
set -eu

destination="${1:-./compare-iphone.jsonl}"
device="${2:-$(xcrun devicectl list devices --hide-default-columns --columns Identifier --filter "hardwareProperties.reality == 'physical' AND hardwareProperties.deviceType == 'iPhone'" --hide-headers 2>/dev/null | head -1 | awk '{print $1}')}"

if [ -z "$device" ]; then
  echo "No iPhone found. Connect it, unlock it, and try again." >&2
  exit 1
fi

xcrun devicectl device copy from --device "$device" \
  --domain-type appDataContainer --domain-identifier computer.see.ios \
  --source "Library/Application Support/compare.jsonl" --destination "$destination"
echo "$destination: $(wc -l < "$destination" | tr -d ' ') comparisons"
