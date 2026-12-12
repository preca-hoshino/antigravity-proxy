#!/usr/bin/env bash
# Remote updates only. Initial install and credentials belong to the operator.
set -euo pipefail
umask 077
[[ $(hostname -s) == ARTS-JP-HND-01 ]]
cd /docker/antigravity-proxy
[[ $(pwd -P) == /docker/antigravity-proxy && -d data && ! -L data ]]
[[ -f compose.yaml && -f .env && ! -L .env ]]
exec 9>.deploy.lock
flock -n 9
name=antigravity-proxy
# The dedicated SSH key is restricted to this installed, root-owned file.
if [[ -n ${SSH_CONNECTION:-} ]]; then
  [[ ${SSH_ORIGINAL_COMMAND:-} =~ ^deploy\ (v[0-9]+[.][0-9]+[.][0-9]+-b[0-9]+-[a-f0-9]{6})\ ([a-f0-9]{40})$ ]] || exit 1
  set -- "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
fi
tag=$1
sha=$2
[[ $tag =~ ^v[0-9]+[.][0-9]+[.][0-9]+-b[0-9]+-[a-f0-9]{6}$ && $sha =~ ^[0-9a-f]{40}$ ]]
compose() { AG_TAG="$1" docker compose -p "$name" -f compose.yaml "${@:2}"; }
health() {
  [[ $(docker port "$name" 8317/tcp) == 0.0.0.0:8317 ]] &&
  [[ $(curl -fsS --max-time 4 http://127.0.0.1:8317/healthz) == ok ]]
}
health
[[ $(docker inspect -f '{{ index .Config.Labels "com.docker.compose.project.working_dir" }}' "$name") == "$PWD" ]]
[[ $(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/data"}}{{.Source}}{{end}}{{end}}' "$name") == "$PWD/data" ]]
previous=$(grep '^AG_TAG=' .env | cut -d= -f2)
[[ $previous =~ ^v[0-9]+[.][0-9]+[.][0-9]+-b[0-9]+-[a-f0-9]{6}$ ]]
repo=ghcr.io/preca-hoshino/antigravity-proxy
[[ $(compose "$tag" config --images) == "$repo:$tag" ]]
[[ $(docker inspect -f '{{.Image}}' "$name") == $(docker image inspect -f '{{.Id}}' "$repo:$previous") ]]
[[ $previous != "$tag" ]] || exit 0
compose "$tag" pull "$name"
[[ $(docker image inspect -f '{{ index .Config.Labels "org.opencontainers.image.revision" }}' "$repo:$tag") == "$sha" ]]
# Preflight with ephemeral data, no credentials or production network.
docker run --rm --network none --read-only --tmpfs /data:uid=65532,gid=65532 --tmpfs /tmp \
  --cap-drop ALL --security-opt no-new-privileges --entrypoint agy "$repo:$tag" acp --help >/dev/null
activate() {
  compose "$1" up -d --no-deps --pull never --wait --wait-timeout 90 "$name" && health
}
tmp=$(mktemp .env.deploy.XXXXXX)
trap 'rm -f "$tmp"' EXIT
sed "s/^AG_TAG=.*/AG_TAG=$tag/" .env > "$tmp"
if activate "$tag" && mv "$tmp" .env; then
  echo "Active: $tag"
else
  echo "Update failed; restoring $previous" >&2
  activate "$previous" || echo 'Rollback failed: manual intervention required' >&2
  exit 1
fi
