#!/usr/bin/env bash
# Guard: no NEW X-* custom-header usage sites (AGENTS.md §五 protocol red line:
# PBX's own protocol must not introduce X-* headers on the wire).
#
# Baseline = NAME|MAX_COUNT for every X-* string literal currently in the tree
# (src/crates/tests). Every entry is classified in docs/x-header-inventory.md:
#   A = PBX-own SIP protocol header (removal planned, C-series)
#   B = PBX-own HTTP API header (Authorization migration)
#   C = external contract (read/relay/configured name — DEC-3 exemption class)
#   D = test fixture / doc sample (non-protocol)
#   E = third-party SDK / outbound client
#   F = private JSON key (webhook sip_headers)
#
# Failures:
#   - a NEW X-* name appears anywhere;
#   - an existing name's occurrence count GROWS (new usage site).
# Shrinking counts are progress — trim the baseline (and the inventory row)
# in the same commit that removes the usage.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SCOPES=(src crates tests)

# name|max_occurrences — regenerated 2026-12-14 (C3: D-class test fixtures renamed
# to Vendor-*; remaining entries = PBX-own protocol (A/B, removal planned),
# external-contract machinery samples (C, the X-/P- prefix relay itself),
# third-party (E) and doc samples. See docs/x-header-inventory.md)
BASELINE=(
  "X-Account|9"
  "X-Agent|2"
  "X-Agent-Token|2"
  "X-Aid|3"
  "X-Amz-Signature|2"
  "X-Auth-Token|31"
  "X-Business-Type|10"
  "X-Call-Session-Id|18"
  "X-CALL-SESSION-ID|1"
  "X-Carrier-Ref|12"
  "X-CC-|1"
  "X-CC-Presence|2"
  "X-Context|2"
  "X-Correlation-Id|6"
  "X-CRM-|1"
  "X-CRM-Customer-Id|1"
  "X-CRM-Ticket|1"
  "X-CRM-Ticket-Id|1"
  "X-Custom|4"
  # X-RustPBX-Dispatch-UserData: the 0.5.1 line's dispatch user_data carrier,
  # appears only as a mixed-version fixture simulating a pre-split old peer
  # (our line carries user_data on RFC 3326 Reason; header scheduled to die
  # with the 0.5.1 line).
  "X-RustPBX-Dispatch-UserData|1"
  "X-Customer-Id|1"
  "X-Duplicate|1"
  "X-E2E-Scenario-ID|2"
  "X-Enrich|1"
  "X-Forwarded-For|3"
  "X-GSession-ID|17"
  "X-Hold-Music|2"
  "X-Ignored|1"
  "X-Inert-Copied-Header|1"
  "X-Loc|1"
  "X-Other|1"
  "X-Other-Correlation|2"
  "X-Referred-From|2"
  "X-Referred-Id|9"
  "X-Referred-To|2"
  "X-Restsend-Presence-Result|2"
  "X-Route-Metadata|10"
  "X-Route-Tag|2"
  "X-RustPBX-Reentry-Root|1"
  "X-RustPBX-SessionID|6"
  "X-Smart2Agent|19"
  "X-SmartBridgeType|5"
  "X-SmartParams|6"
  "X-SMARTPARAMS|1"
  "X-taskid|4"
  "X-Tenant|2"
  "X-Test|3"
  "X-Test-Control|2"
  "X-Ticket-Id|1"
  "X-Token|3"
  "X-Trace-Context|6"
  "X-Trace-Id|2"
  "X-Unchanged-Context|2"
  "X-User-Data|4"
  "X-VIP|2"
)






declare -A allowed
for entry in "${BASELINE[@]}"; do
  name="${entry%%|*}"
  count="${entry##*|}"
  allowed["$name"]="$count"
done

declare -A current
current_names=""
for scope in "${SCOPES[@]}"; do
  [[ -d "$scope" ]] || continue
  while IFS= read -r line; do
    name="${line%% *}"
    count="${line##* }"
    if [[ -z "${current[$name]+x}" ]]; then
      current["$name"]=0
      current_names+="$name"$'\n'
    fi
    current["$name"]=$(( current["$name"] + count ))
  done < <(grep -rhoE --include='*.rs' '"(header\.)?X-[A-Za-z0-9_-]+"' "$scope" | sed 's/^"//; s/"$//; s/^header\.//' | sort | uniq -c | awk '{print $2" "$1}')
done

violations=0
# 1) every current name must be baselined
while IFS= read -r name; do
  [[ -z "$name" ]] && continue
  if [[ -z "${allowed[$name]+x}" ]]; then
    echo "VIOLATION  new X-* header not in baseline: $name (current=${current[$name]})"
    violations=$((violations + 1))
  fi
done <<< "$current_names"

# 2) baselined names must not grow
for entry in "${BASELINE[@]}"; do
  name="${entry%%|*}"
  max="${entry##*|}"
  now="${current[$name]:-0}"
  if [[ "$now" -gt "$max" ]]; then
    echo "VIOLATION  usage sites grew for $name: baseline=$max current=$now"
    violations=$((violations + 1))
  elif [[ "$now" -lt "$max" ]]; then
    echo "PROGRESS   $name: baseline=$max current=$now (trim the baseline in this commit)"
  fi
done

if [[ "$violations" -gt 0 ]]; then
  echo ""
  echo "PBX-own protocol must not add X-* headers (AGENTS.md §五). Classify the new"
  echo "header in docs/x-header-inventory.md first; baseline an entry only with a"
  echo "removal plan (A/B → C-series card, C → DEC-3 exemption, D → fixture)."
  exit 1
fi
echo "OK: no new X-* header usage sites outside the baseline"
