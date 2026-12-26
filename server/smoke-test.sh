#!/usr/bin/env bash
# Starts an image as a user would and downloads a file with it: smoke-test.sh <image>
set -euo pipefail

image=$1 name=prism-smoke-$$
dir=$(mktemp -d)
clean_up() {
  local code=$?
  [ "$code" = 0 ] || docker logs "$name" 2>&1 || true
  docker rm -fv "$name" "$name-web" > /dev/null 2>&1 || true
  docker network rm "$name" > /dev/null 2>&1 || true
  rm -rf "$dir"
}
trap clean_up EXIT

docker network create "$name" > /dev/null
# Something to download: 20 MB, served inside the test's own network.
docker run -d --name "$name-web" --network "$name" --network-alias web python:3-alpine \
  sh -c 'mkdir /w && cd /w && head -c 20000000 /dev/urandom > file.bin && sha256sum file.bin > sum && exec python -m http.server 80' > /dev/null
docker run -d --name "$name" --network "$name" -p 127.0.0.1::8080 -e PRISM_PASSWORD=smoke "$image" > /dev/null
base=http://$(docker port "$name" 8080)

for _ in {1..30}; do
  [ "$(curl -s "$base/health")" = ok ] && break
  sleep 1
done
invoke() { curl -sS --fail-with-body -H "Authorization: Bearer smoke" -H "Content-Type: application/json" -d "$2" "$base/api/invoke/$1"; }
expect() { [ "$2" = "$3" ] || { echo "$1: $2 instead of $3"; exit 1; }; }

expect "without the password" "$(curl -s -o /dev/null -w '%{http_code}' "$base/api/server")" 401
expect "the interface" "$(curl -s -H "Authorization: Bearer smoke" "$base/app" | grep -c /bridge.js)" 1
expect "health check" "$(docker exec "$name" prism-server health && echo ok)" ok
invoke list_networks '{}' | grep '"device"' > /dev/null

invoke batch_from_text '{"text":"http://web/file.bin"}' > "$dir/batch"
id=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$dir/batch")
invoke confirm_batch "{\"decision\":{\"id\":\"$id\",\"urls\":[\"http://web/file.bin\"],\"mode\":{\"type\":\"now\"}}}" > /dev/null
for _ in {1..30}; do
  invoke bootstrap '{}' > "$dir/state"
  state=$(python3 -c 'import json,sys; i=json.load(open(sys.argv[1]))["items"][0]; print(i["id"], i["status"], i.get("error"))' "$dir/state")
  [[ $state == *completed* ]] && break
  sleep 1
done
[[ $state == *completed* ]] || { echo "the download: $state"; exit 1; }

curl -sS -H "Authorization: Bearer smoke" "$base/api/item/${state%% *}/file" -o "$dir/file.bin"
expect "the file" "$(sha256sum "$dir/file.bin" | cut -d' ' -f1)" "$(docker exec "$name-web" cut -d' ' -f1 /w/sum)"
expect "its owner" "$(docker exec "$name" sh -c 'stat -c %u:%g $(find /downloads -name file.bin)')" 1000:1000

# It stops by itself when asked to, and still has the list after a restart.
docker stop -t 20 "$name" > /dev/null
expect "exit code" "$(docker inspect -f '{{.State.ExitCode}}' "$name")" 0
docker start "$name" > /dev/null
base=http://$(docker port "$name" 8080)
for _ in {1..30}; do
  [ "$(curl -s "$base/health")" = ok ] && break
  sleep 1
done
invoke bootstrap '{}' | grep file.bin > /dev/null
echo "$image works"
