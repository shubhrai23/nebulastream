#!/usr/bin/env bash

# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at

#    https://www.apache.org/licenses/LICENSE-2.0

# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

set -Eeuo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
quick_start_doc="$script_dir/../content/reference/GetStarted.md"

work_dir="$(mktemp -d)"
worker_name="quick-start-worker-${RANDOM}"
compose_project="quick-start-${RANDOM}"
compose_file="$work_dir/compose.yaml"

cleanup() {
  docker rm -f "$worker_name" >/dev/null 2>&1 || true
  docker compose --project-name "$compose_project" --file "$compose_file" down --volumes --remove-orphans >/dev/null 2>&1 || true
  rm -rf "$work_dir"
}
trap cleanup EXIT

mkdir -p "$work_dir/output"

extract_yaml_block() {
  local name="$1"
  local output="$2"
  local start_marker="<!-- quick-start-${name}:start -->"
  local end_marker="<!-- quick-start-${name}:end -->"

  if ! awk -v start_marker="$start_marker" -v end_marker="$end_marker" '
    $0 == start_marker { capture = 1; next }
    capture && $0 == end_marker { complete = 1; exit }
    capture && $0 != "```yaml" && $0 != "```" { print }
    END { if (!complete) exit 1 }
  ' "$quick_start_doc" >"$output"; then
    echo "Could not extract the $name YAML example from $quick_start_doc." >&2
    return 1
  fi

  if [[ ! -s "$output" ]]; then
    echo "The extracted $name YAML example is empty." >&2
    return 1
  fi
}

extract_yaml_block topology "$work_dir/topology.yaml"
extract_yaml_block compose "$compose_file"

wait_for_output() {
  local results_file="$1"

  for _ in {1..30}; do
    if [[ -f "$results_file" ]] && grep -q '^10$' "$results_file"; then
      return 0
    fi
    sleep 1
  done

  echo "Quick Start did not produce the expected CSV output." >&2
  [[ -f "$results_file" ]] && cat "$results_file" >&2
  return 1
}

echo "Checking the Docker run flow..."
docker run -d --rm \
  --name "$worker_name" \
  -v "$work_dir/output:/output" \
  nebulastream/nes-worker \
  --grpc=0.0.0.0:8080

registered=false
for _ in {1..30}; do
  if docker run --rm \
    --network "container:$worker_name" \
    -v "$work_dir/topology.yaml:/catalog/topology.yaml:ro" \
    nebulastream/nes-cli \
    -t /catalog/topology.yaml start; then
    registered=true
    break
  fi
  sleep 1
done
[[ "$registered" == true ]] || { echo "Could not register the Docker run query." >&2; exit 1; }

wait_for_output "$work_dir/output/results.csv"
docker rm -f "$worker_name" >/dev/null

echo "Checking the Docker Compose flow..."
sed 's/localhost/worker/g' "$work_dir/topology.yaml" >"$work_dir/compose-topology.yaml"

rm -f "$work_dir/output/results.csv"
docker compose --project-name "$compose_project" --file "$compose_file" up -d

registered=false
for _ in {1..30}; do
  if docker compose --project-name "$compose_project" --file "$compose_file" exec -T nes-cli \
    nes-cli -t /catalog/compose-topology.yaml start; then
    registered=true
    break
  fi
  sleep 1
done
[[ "$registered" == true ]] || { echo "Could not register the Docker Compose query." >&2; exit 1; }

wait_for_output "$work_dir/output/results.csv"
echo "Quick Start commands completed successfully."
