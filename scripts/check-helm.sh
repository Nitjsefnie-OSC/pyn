#!/usr/bin/env bash
# Lints the chart and renders it with every values file in deploy/helm/pyn/ci, then validates the manifests against the
# Kubernetes schemas with kubeconform. Needs helm and kubeconform on PATH.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
chart="$root/deploy/helm/pyn"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

"$root/scripts/check-helm-versions.sh"
helm lint "$chart" --strict

for values in "$chart"/ci/*.yaml; do
  name=$(basename "$values" .yaml)
  helm lint "$chart" --strict -f "$values" >/dev/null
  helm template "$name" "$chart" -f "$values" --namespace pyn >"$out/$name.yaml"
  echo "rendered $name"
done

# The blue and green releases must not share an object, and the router must own the stable ones.
helm template pyn-blue "$chart" -f "$chart/ci/slot-blue.yaml" >"$out/own-blue.yaml"
helm template pyn-green "$chart" -f "$chart/ci/slot-green.yaml" >"$out/own-green.yaml"
helm template pyn "$chart" -f "$chart/ci/router.yaml" >"$out/own-router.yaml"
names() { grep -E '^(kind|  name):' "$1" | paste - - | sort; }
for pair in "blue green" "blue router" "green router"; do
  set -- $pair
  shared=$(comm -12 <(names "$out/own-$1.yaml") <(names "$out/own-$2.yaml"))
  [ -z "$shared" ] || { echo "releases $1 and $2 render the same object:" >&2; echo "$shared" >&2; exit 1; }
done
grep -q '^kind: Ingress' "$out/own-router.yaml" || { echo "the router release renders no Ingress" >&2; exit 1; }
if grep -q '^kind: Ingress' "$out/own-blue.yaml" "$out/own-green.yaml"; then
  echo "a slot release renders an Ingress" >&2
  exit 1
fi

# An ingress needs the trusted proxy list; [] counts, and without an ingress none is set.
for mode in standalone router slot; do
  args=(--set ingress.enabled=true --set ingress.host=pyn.example.com --set "mode=$mode")
  [ "$mode" != slot ] || args+=(--set slot=blue)
  if helm template pyn "$chart" "${args[@]}" >/dev/null 2>"$out/err"; then
    echo "mode $mode renders an ingress install without config.trustedProxyAddresses" >&2
    exit 1
  fi
  grep -q 'config.trustedProxyAddresses is required' "$out/err" || { cat "$out/err" >&2; exit 1; }
done
if grep -q PYN_TRUSTED_PROXY_ADDRESSES "$out/defaults.yaml" "$out/no-proxy.yaml"; then
  echo "an unset or empty trusted proxy list renders PYN_TRUSTED_PROXY_ADDRESSES" >&2
  exit 1
fi
grep -A1 'name: PYN_TRUSTED_PROXY_ADDRESSES' "$out/external-state.yaml" | grep -q '10.42.0.0/16' || {
  echo "the trusted proxy list does not reach the server" >&2
  exit 1
}

# A failed start-up or liveness probe restarts the server, which fixes no database or bucket outage: only readiness asks /readyz.
asks() {
  grep -A1 "^ *$2:$" <<<"$server" | grep -q "path: $3," || { echo "$1: the server's $2 does not ask $3" >&2; exit 1; }
}
for values in "$chart"/ci/*.yaml; do
  name=$(basename "$values" .yaml)
  server=$(sed -nE '/^kind: (Deployment|Rollout)$/,/^---$/p' "$out/$name.yaml" | sed -n '/^  name: .*-server$/,/^---$/p')
  if [ -z "$server" ]; then
    grep -q '^mode: router$' "$values" || { echo "$name: the render has no server workload" >&2; exit 1; }
    continue
  fi
  asks "$name" startupProbe /healthz
  asks "$name" livenessProbe /healthz
  asks "$name" readinessProbe /readyz
done

# With the canary off the chart renders what it did before the option existed, whatever its other values say.
# The goldens drop release-dependent lines; after an intended change run with UPDATE_GOLDEN=1.
stable_lines() { sed -E '/^ *(helm\.sh\/chart|app\.kubernetes\.io\/version):/d; s/^( *image: "ghcr\.io\/avalon-initiative\/pyn-(core|web)):[^"]*"/\1"/'; }
golden="$root/scripts/helm-golden"
off=(--set server.canary.enabled=false --set server.canary.scaleDownDelaySeconds=99 --set 'server.canary.steps[0].smokeCheck=true')
for name in defaults hpa; do
  stable_lines <"$out/$name.yaml" >"$out/$name.stable"
  [ -z "${UPDATE_GOLDEN:-}" ] || cp "$out/$name.stable" "$golden/$name.yaml"
  diff -u "$golden/$name.yaml" "$out/$name.stable" || { echo "the $name render changed with the canary off" >&2; exit 1; }
done
for values in "$chart"/ci/*.yaml; do
  name=$(basename "$values" .yaml)
  [ "$name" != canary ] || continue
  diff -u "$out/$name.yaml" <(helm template "$name" "$chart" -f "$values" --namespace pyn "${off[@]}") || {
    echo "$name: canary settings change the render while the canary is off" >&2
    exit 1
  }
  if grep -Eq 'argoproj\.io|traefik\.io/v1alpha1|TraefikService' "$out/$name.yaml"; then
    echo "$name renders canary objects with the canary off" >&2
    exit 1
  fi
done

canary="$out/canary.yaml"
for kind in Rollout TraefikService AnalysisTemplate HorizontalPodAutoscaler PodDisruptionBudget; do
  grep -q "^kind: $kind$" "$canary" || { echo "the canary render has no $kind" >&2; exit 1; }
done
! grep -q '^kind: Deployment$' "$canary" || { echo "the canary render keeps a Deployment" >&2; exit 1; }
grep -A3 'scaleTargetRef:' "$canary" | grep -q 'kind: Rollout' || { echo "the autoscaler does not target the Rollout" >&2; exit 1; }
for name in canary-pyn-server canary-pyn-server-stable canary-pyn-server-canary canary-pyn-server-weighted; do
  grep -q "^  name: $name$" "$canary" || { echo "the canary render has no object named $name" >&2; exit 1; }
done
! grep -Eq '^ +weight: [0-9]+$' <(sed -n '/^kind: TraefikService$/,/^---$/p' "$canary") || {
  echo "the TraefikService declares weights, which the controller owns" >&2
  exit 1
}

# Metrics are off by default; on, they get a port, annotations and a policy, and no Service points at them.
for want in PYN_METRICS_LISTEN 'kind: NetworkPolicy' 'prometheus.io/port'; do
  ! grep -q -- "$want" "$out/defaults.yaml" || { echo "defaults: unexpected '$want'" >&2; exit 1; }
done
for want in 'value: "0.0.0.0:9100"' 'containerPort: 9100' 'kind: NetworkPolicy' 'port: metrics' \
  "prometheus.io/port: \"9100\"" 'example.com/team: vcs'; do
  grep -q -- "$want" "$out/metrics.yaml" || { echo "metrics: expected '$want'" >&2; exit 1; }
done
grep -q 'app.kubernetes.io/name: vmagent' "$out/metrics.yaml" || { echo "metrics: no default scraper" >&2; exit 1; }
grep -q 'app: prometheus' "$out/metrics-scraper.yaml" || { echo "metrics: the scraper labels are not used" >&2; exit 1; }
! grep -q 'vmagent' "$out/metrics-scraper.yaml" || { echo "metrics: the default scraper is merged in" >&2; exit 1; }
! grep -q 'targetPort: metrics' "$out/metrics.yaml" || { echo "a Service points at the metrics port" >&2; exit 1; }

# A private authority for an https web.apiUrl reaches the web pod, and only it.
helm template pyn "$chart" --set-json 'web.extraVolumes=[{"name":"api-ca","configMap":{"name":"pyn-api-ca"}}]' \
  --set-json 'web.extraVolumeMounts=[{"name":"api-ca","mountPath":"/etc/pyn/ca","readOnly":true}]' \
  --show-only templates/web-deployment.yaml >"$out/web-ca.yaml"
grep -q 'mountPath: /etc/pyn/ca' "$out/web-ca.yaml" && grep -q 'name: pyn-api-ca' "$out/web-ca.yaml" || {
  echo "web.extraVolumes or web.extraVolumeMounts do not reach the web pod" >&2
  exit 1
}

# Internal TLS: a hook Job makes the Secret by default; an existing Secret, cert-manager or the opt-out replace it.
has() { grep -q -- "$2" "$out/$1.yaml" || { echo "$1: expected '$2'" >&2; exit 1; }; }
lacks() { ! grep -q -- "$2" "$out/$1.yaml" || { echo "$1: unexpected '$2'" >&2; exit 1; }; }
for want in 'kind: Job' 'helm.sh/hook: pre-install,pre-upgrade' 'name: PYN_TLS_ADDR' 'containerPort: 7879' 'port: 7879' \
  'https://defaults-pyn-server.pyn.svc.cluster.local:7879' 'name: PYN_API_CA_FILE' 'secretName: defaults-pyn-internal-tls'; do
  has defaults "$want"
done
lacks defaults 'scheme: HTTPS'
for want in 'kind: Job' 'PYN_TLS_ADDR' 'name: PYN_API_CA_FILE'; do lacks internal-tls-off "$want"; done
lacks internal-tls-off '7879'
has internal-tls-existing 'secretName: pyn-internal-tls-own'
lacks internal-tls-existing 'kind: Job'
has internal-tls-cert-manager 'kind: Certificate'
has internal-tls-cert-manager 'name: pyn-ca'
lacks internal-tls-cert-manager 'kind: Job'
has internal-tls-web 'nginx.ingress.kubernetes.io/backend-protocol: HTTPS'
has internal-tls-web 'nginx.ingress.kubernetes.io/proxy-ssl-verify: "on"'
has internal-tls-web 'containerPort: 8443'
has internal-tls-web 'number: 8443'
has internal-tls-web 'appProtocol: https'
has internal-tls-web 'name: PYN_TLS_KEY_FILE'
helm template pyn "$chart" -f "$chart/ci/internal-tls-web.yaml" --set ingress.controller=traefik >"$out/web-traefik.yaml"
has web-traefik 'kind: ServersTransport'
has web-traefik 'traefik.ingress.kubernetes.io/service.serversscheme: https'
helm template pyn "$chart" --show-only templates/internal-tls.yaml --set-json 'internalTls.extraNames=["pyn-api.example.com","10.0.0.5"]' >"$out/names.yaml"
has names 'DNS:pyn-api.example.com,IP:10.0.0.5'
has names 'resourceNames: \["pyn-internal-tls"\]'
for mode in slot router; do
  args=(--set "mode=$mode" --set internalTls.generate.renewDays=7)
  [ "$mode" != slot ] || args+=(--set slot=blue)
  helm template pyn "$chart" "${args[@]}" >"$out/mode-$mode.yaml"
done
has mode-slot 'kind: Job'
lacks mode-router 'kind: Job'
has mode-router 'port: 7879'
internal_rejects() {
  local want=$1
  shift
  if helm template pyn "$chart" "$@" >/dev/null 2>"$out/err"; then
    echo "rendered although it should fail: $*" >&2
    exit 1
  fi
  grep -q "$want" "$out/err" || { cat "$out/err" >&2; exit 1; }
}
internal_rejects 'needs internalTls.existingSecret' --set mode=router --set internalTls.webListener=true
internal_rejects 'alternatives' --set internalTls.certManager.enabled=true --set internalTls.certManager.issuerRef.name=x --set internalTls.existingSecret=y
internal_rejects 'issuerRef.name is required' --set internalTls.certManager.enabled=true
internal_rejects 'cannot be combined with ingress.api' -f "$chart/ci/internal-tls-web.yaml" --set ingress.api.enabled=true

rejects() {
  local want=$1
  shift
  if helm template pyn "$chart" --set server.canary.enabled=true "$@" >/dev/null 2>"$out/err"; then
    echo "rendered although it should fail: $*" >&2
    exit 1
  fi
  grep -q "$want" "$out/err" || { cat "$out/err" >&2; exit 1; }
}
rejects 'needs mode standalone' --set mode=slot --set slot=blue
rejects 'needs mode standalone' --set mode=router
rejects 'cannot be used with ingress.enabled' --set ingress.enabled=true --set ingress.host=pyn.example.com --set 'config.trustedProxyAddresses={10.42.0.0/16}'
rejects 'cannot start with smokeCheck' --set-json 'server.canary.steps=[{"smokeCheck":true}]'
rejects 'canary' --set-json 'server.canary.steps=[]'
rejects 'abortScaleDownDelaySeconds' --set server.canary.abortScaleDownDelaySeconds=0
rejects 'canary' --set-json 'server.canary.steps=[{"setHeaderRoute":{}}]'

kubeconform -strict -summary -ignore-missing-schemas -kubernetes-version 1.30.0 "$out"/*.yaml
