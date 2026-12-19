#!/usr/bin/env bash
# Deploys image digests to a hoster stack through its deploy webhook (ADR-0042), authenticated
# with a GitHub Actions OIDC token for hoster's audience (ADR-0047). Run by action.yml, which
# passes every input as an environment variable:
#
#   DEPLOY_URL       hoster's admin URL; a trailing `/` or `/hooks/deploy` is dropped
#   DEPLOY_AUDIENCE  the token's `aud`; defaults to DEPLOY_URL without the path
#   DEPLOY_STACK     the stack's name
#   DEPLOY_IMAGES    one `service=digest` per line
#   DEPLOY_TAG       informational; defaults to the tag name on a tag push, else the short SHA
#   DEPLOY_WAIT      `true` to follow the deployment until it is over (ADR-0070); default `false`
#   DEPLOY_TIMEOUT   how long to follow it: seconds, or with an `s`, `m` or `h` unit; default `10m`
#
# and DEPLOY_RETRY_DELAY and DEPLOY_POLL_INTERVAL (seconds, default 5), which only
# actions/deploy/test.sh sets.
#
# 200 and 202 succeed; 502, 503 and transport failures are retried with a fresh token (the token
# is single-use, and a repeated deploy of the same digests is a no-op, ADR-0029); anything else
# fails the step with hoster's reason. With DEPLOY_WAIT, an accepted deployment is then polled
# with the same token (a read does not use it up) until it is terminal: it must go live. A live
# deployment that kept services the operator stopped stopped (`skipped`, ADR-0077 §3) succeeds
# with a notice naming them; a hoster that predates `skipped` reads as one that skipped none.
set -euo pipefail

fail() {
  echo "::error title=hoster deploy::$*"
  exit 1
}

# The answer's `error`, else the start of its body.
reason_of() {
  local reason
  reason=$(jq -r '.error // empty' "$1" 2>/dev/null || true)
  [ -n "$reason" ] || reason=$(head -c 500 "$1")
  printf '%s' "$reason"
}

# Sets `token` to a fresh OIDC token for hoster's audience, masked in the log.
mint_token() {
  token=$(curl -fsS --max-time 30 -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
    "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=$encoded_audience" | jq -r '.value // empty') ||
    fail "could not request an OIDC token from GitHub"
  [ -n "$token" ] || fail "GitHub returned no OIDC token"
  echo "::add-mask::$token"
}

# --- Inputs -------------------------------------------------------------------------------------

[ -n "${ACTIONS_ID_TOKEN_REQUEST_URL:-}" ] && [ -n "${ACTIONS_ID_TOKEN_REQUEST_TOKEN:-}" ] ||
  fail "no OIDC token can be requested: give the job \`permissions: id-token: write\` (pull requests from forks never get one)"

base=${DEPLOY_URL:-}
base=${base%/}
base=${base%/hooks/deploy}
base=${base%/}
case $base in
  https://?*) ;;
  # Plain HTTP would send the token in the clear; only a local test server may use it.
  http://127.0.0.1:* | http://localhost:*) ;;
  *) fail "url must be hoster's https:// admin URL, got \`${DEPLOY_URL:-}\`" ;;
esac
audience=${DEPLOY_AUDIENCE:-$base}

stack=${DEPLOY_STACK:-}
[ -n "$stack" ] || fail "stack is empty"

images='{}'
while IFS= read -r line || [ -n "$line" ]; do
  [[ $line =~ ^[[:space:]]*$ ]] && continue
  if [[ $line =~ ^[[:space:]]*([^=[:space:]]+)[[:space:]]*=[[:space:]]*$ ]]; then
    fail "images: no digest for \`${BASH_REMATCH[1]}\`; does the step id in \`steps.<id>.outputs.digest\` exist?"
  fi
  [[ $line =~ ^[[:space:]]*([^=[:space:]]+)[[:space:]]*=[[:space:]]*([^[:space:]]+)[[:space:]]*$ ]] ||
    fail "images: expected \`service=digest\`, got \`$line\`"
  service=${BASH_REMATCH[1]}
  digest=${BASH_REMATCH[2]}
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] ||
    fail "images: \`$service\` needs a digest (sha256:…), not \`$digest\`; hoster deploys by digest, never by tag"
  jq -e --arg s "$service" 'has($s)' <<<"$images" >/dev/null &&
    fail "images: \`$service\` is listed twice"
  images=$(jq -c --arg s "$service" --arg d "$digest" '. + {($s): $d}' <<<"$images")
done <<<"${DEPLOY_IMAGES:-}"
[ "$images" != '{}' ] || fail "images is empty; give one \`service=digest\` per line"

tag=${DEPLOY_TAG:-}
if [ -z "$tag" ]; then
  if [ "${GITHUB_REF_TYPE:-}" = tag ]; then
    tag=${GITHUB_REF_NAME:-}
  else
    sha=${GITHUB_SHA:-}
    tag=${sha:0:7}
  fi
fi

wait=${DEPLOY_WAIT:-false}
case $wait in
  true | false) ;;
  *) fail "wait must be \`true\` or \`false\`, got \`$wait\`" ;;
esac
timeout=${DEPLOY_TIMEOUT:-10m}
[[ $timeout =~ ^([0-9]+)([smh]?)$ ]] ||
  fail "timeout must be a number of seconds, or with a unit like \`90s\`, \`10m\` or \`1h\`; got \`$timeout\`"
case ${BASH_REMATCH[2]} in
  h) timeout_secs=$((10#${BASH_REMATCH[1]} * 3600)) ;;
  m) timeout_secs=$((10#${BASH_REMATCH[1]} * 60)) ;;
  *) timeout_secs=$((10#${BASH_REMATCH[1]})) ;;
esac
[ "$timeout_secs" -gt 0 ] || fail "timeout must be longer than zero"

body=$(jq -nc --arg s "$stack" --argjson i "$images" --arg t "$tag" \
  '{stack: $s, images: $i} + (if $t == "" then {} else {tag: $t} end)')
echo "Deploying to $base: $body"

# --- Request ------------------------------------------------------------------------------------

response=$(mktemp "${RUNNER_TEMP:-/tmp}/hoster-deploy.XXXXXX")
trap 'rm -f "$response"' EXIT
encoded_audience=$(jq -rn --arg a "$audience" '$a | @uri')
attempts=3
delay=${DEPLOY_RETRY_DELAY:-5}

for attempt in $(seq 1 "$attempts"); do
  mint_token

  : >"$response"
  status=$(curl -sS --max-time 60 -o "$response" -w '%{http_code}' -X POST "$base/hooks/deploy" \
    -H 'Content-Type: application/json' \
    -H "Authorization: Bearer $token" \
    --data "$body") || status=000
  reason=$(reason_of "$response")

  case $status in
    200 | 202) break ;;
    000 | 502 | 503)
      [ "$attempt" -lt "$attempts" ] ||
        fail "hoster did not take the deploy after $attempts attempts (last: ${status/#000/no answer}${reason:+: $reason})"
      echo "::warning title=hoster deploy::attempt $attempt: ${status/#000/no answer}${reason:+: $reason}; retrying with a new token"
      sleep $((delay * attempt))
      ;;
    401) fail "hoster refused the token (401): $reason. Is \`audience\` hoster's (\`[webhook] audience\` in hoster.toml, else https://<admin_host>)? The exact reason is in hoster's log." ;;
    403) fail "hoster refused the deploy (403): $reason. Check the stack's [deploy] rule (repository_id, refs, environment) against this job; the attempt is listed on the stack's page." ;;
    *) fail "hoster refused the deploy ($status): $reason" ;;
  esac
done

# --- Result -------------------------------------------------------------------------------------

echo "hoster answered $status: $(cat "$response")"
result=$(jq -r '.result // empty' "$response")
id=$(jq -r '.deployment_id // empty' "$response")
state=$(jq -r '.state // empty' "$response")
[ -n "$result" ] && [ -n "$id" ] || fail "unexpected answer from hoster ($status): $(head -c 500 "$response")"
url="$base/stacks/$stack/deployments/$id"
[ "$result" = noop ] && state=Noop

if [ -n "${GITHUB_OUTPUT:-}" ]; then
  {
    echo "result=$result"
    echo "deployment-id=$id"
    echo "deployment-url=$url"
  } >>"$GITHUB_OUTPUT"
fi

# The services a live deployment kept stopped, comma-separated; set once it is over.
kept=

# finish CODE SUMMARY: the `state` output and the job summary, then exit with CODE.
finish() {
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "state=$state" >>"$GITHUB_OUTPUT"
  fi
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
      echo "### hoster: \`$stack\` $2"
      echo
      if [ -n "$kept" ]; then
        echo "Kept stopped, deployed without being started: $kept. Start them in hoster to run them."
        echo
      fi
      echo "| Service | Digest |"
      echo "|---|---|"
      jq -r 'to_entries[] | "| `\(.key)` | `\(.value)` |"' <<<"$images"
    } >>"$GITHUB_STEP_SUMMARY"
  fi
  exit "$1"
}

link="[$id]($url)"
if [ "$result" = noop ]; then
  echo "Stack $stack already runs these digests: $url"
  finish 0 "already runs these digests (deployment $link)"
fi
echo "Stack $stack: deployment $id accepted${state:+ ($state)}: $url"
[ "$wait" = true ] || finish 0 "deployment $link accepted${state:+ ($state)}"

# --- Waiting (ADR-0070) -------------------------------------------------------------------------

echo "Following deployment $id for up to $timeout"
status_url="$base/hooks/deploy/$stack/deployments/$id"
interval=${DEPLOY_POLL_INTERVAL:-5}
deadline=$((SECONDS + timeout_secs))
reason=
skipped=
reminted=0

while :; do
  : >"$response"
  code=$(curl -sS --max-time 30 -o "$response" -w '%{http_code}' "$status_url" \
    -H "Authorization: Bearer $token") || code=000
  case $code in
    200)
      reminted=0
      now=$(jq -r '.state // empty' "$response")
      if [ -n "$now" ] && [ "$now" != "$state" ]; then
        state=$now
        echo "deployment $id: $state"
      fi
      if [ "$(jq -r '.terminal' "$response")" = true ]; then
        reason=$(jq -r '.reason // empty' "$response")
        # Absent from an older hoster's answer: nothing skipped.
        skipped=$(jq -r '(.skipped // []) | if type == "array" then map(tostring) | join(", ") else "" end' "$response")
        break
      fi
      ;;
    401)
      # The token expired while the rollout ran; a new one reads too.
      reminted=$((reminted + 1))
      [ "$reminted" -le 3 ] || {
        echo "::error title=hoster deploy::hoster kept refusing the token (401) while following deployment $id: $(reason_of "$response")"
        finish 1 "deployment $link accepted, but could not be followed (401)"
      }
      mint_token
      continue
      ;;
    000 | 502 | 503)
      echo "::warning title=hoster deploy::following deployment $id: ${code/#000/no answer}; retrying"
      ;;
    404)
      if [ "$(jq -r '.error // empty' "$response" 2>/dev/null || true)" = "no such deployment" ]; then
        message="hoster does not show deployment $id to this workflow run (404)"
      else
        message="hoster has no deployment status endpoint (404): \`wait\` needs a hoster at least as new as this action's release"
      fi
      echo "::error title=hoster deploy::$message"
      finish 1 "deployment $link accepted, but could not be followed"
      ;;
    *)
      echo "::error title=hoster deploy::hoster refused to show deployment $id ($code): $(reason_of "$response")"
      finish 1 "deployment $link accepted, but could not be followed ($code)"
      ;;
  esac
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "::error title=hoster deploy::deployment $id did not finish within $timeout (last state: ${state:-unknown}); it keeps running in hoster: $url"
    finish 1 "deployment $link did not finish within $timeout (${state:-unknown})"
  fi
  sleep "$interval"
done

# A live deployment deployed the services the operator stopped without starting them.
notice_kept() {
  [ -n "$skipped" ] || return 0
  kept=$skipped
  echo "::notice title=hoster deploy::deployment $id kept stopped services stopped: $skipped (deployed, not started; start them in hoster to run them)"
}

case $state in
  Live | Noop)
    notice_kept
    echo "Stack $stack: deployment $id is live: $url"
    finish 0 "deployment $link is live"
    ;;
  LiveWithWarnings)
    notice_kept
    echo "::warning title=hoster deploy::deployment $id went live with warnings${reason:+: $reason}; see $url"
    finish 0 "deployment $link is live, with warnings"
    ;;
  *)
    echo "::error title=hoster deploy::deployment $id ended $state${reason:+: $reason}; see $url"
    finish 1 "deployment $link ended **$state**${reason:+: $reason}"
    ;;
esac
