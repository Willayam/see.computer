#!/bin/sh
# Replay five takes on an installed debug build. Usage: cloud-phone.sh <device id> <wav>
set -eu
set +x

if [ "$#" -ne 2 ]; then
  echo "Usage: cloud-phone.sh <device id> <wav>" >&2
  exit 2
fi

device="$1"
wav="$2"
cloud_key="${SEE_COMPUTER_CLOUD_KEY:?Set SEE_COMPUTER_CLOUD_KEY before running this script}"
unset SEE_COMPUTER_CLOUD_KEY
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT

xcrun devicectl device copy to --device "$device" --domain-type appDataContainer \
  --domain-identifier computer.see.ios --source "$wav" --destination Documents/bench.wav >/dev/null
run_id="$(uuidgen)"
DEVICECTL_CHILD_SEE_COMPUTER_CLOUD_KEY="$cloud_key" \
  xcrun devicectl device process launch --device "$device" --terminate-existing computer.see.ios \
  -- -seeCloudBench "-seeCloudBenchID=$run_id" >/dev/null
unset cloud_key

attempts=0
while [ "$attempts" -lt 150 ]; do
  sleep 2
  attempts=$((attempts + 1))
  rm -f "$out/incoming"
  if xcrun devicectl device copy from --device "$device" --domain-type appDataContainer \
    --domain-identifier computer.see.ios --source Documents/cloud-bench.jsonl \
    --destination "$out/incoming" >/dev/null 2>&1 &&
    jq -es --arg id "$run_id" '.[0].id == $id' "$out/incoming" >/dev/null; then
    mv "$out/incoming" "$out/results"
    if jq -es 'any(.[]; .event == "missing-audio" or .event == "engine-failed")' "$out/results" >/dev/null; then
      cat "$out/results" >&2
      exit 1
    fi
    if jq -es '[.[] | select(.event == "run")] | length == 5' "$out/results" >/dev/null; then
      jq -c 'select(.event == "run")' "$out/results"
      exit 0
    fi
  fi
done

echo "Timed out waiting for five replay runs." >&2
if [ -f "$out/results" ]; then cat "$out/results" >&2; fi
exit 1
