#!/bin/bash
# Run the same tasks in Docker and in the hypervisor, and print both times.
# Usage: scripts/compare.sh HYPERVISOR [ARG...]
# e.g. scripts/compare.sh target/release/wasmos-hypervisor --code code.wasm --cache cache
# Docker runs the native Ubuntu image with the same version.
set -euo pipefail
(($#)) || { sed -n '2,5s/^# //p' "$0"; exit 1; }
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cat > "$dir/tasks.sh" <<'E'
t() { local n=$1 a=${EPOCHREALTIME/[.,]/} b; shift; "$@" > /dev/null 2>&1 || echo "$n failed" >&2; b=${EPOCHREALTIME/[.,]/}; echo "$n $((b - a))"; }
write() { for i in {1..300}; do mkdir -p d$((i % 20)); for j in {1..30}; do echo "fn item_${i}_$j() { let value = $((i * j)); }"; done > d$((i % 20))/f$i.rs; done; }
replace() { sed -i 's/value/amount/g' d1/*.rs d2/*.rs d3/*.rs; }
search() { grep -rn item_77_ .; grep -rl amount . | wc -l; }
list() { find . -name '*.rs' -type f | sort | head -50 | xargs wc -l; }
pack() { tar -czf /tmp/p.tgz .; }
unpack() { mkdir x; tar -xzf /tmp/p.tgz -C x; }
perl_() { cat d*/*.rs | perl -ne '$c{$1}++ if /= (\d+)/; END { print "$_ $c{$_}\n" for sort { $a <=> $b } keys %c }'; }
awk_() { cat d*/*.rs | awk '{s[$6]++} END {for (k in s) n++; print n}'; }
packages() { dpkg -l | wc -l; }
start() { for i in {1..50}; do /usr/bin/env true; done; }
mkdir -p /tmp/p; cd /tmp/p
for round in first again; do
  rm -rf ./*
  for task in write replace search list pack unpack perl_ awk_ packages start; do t "$round ${task%_}" $task; done
done
E
ms() { local a; a=$(date +%s%N); "$@" > /dev/null; echo $((($(date +%s%N) - a) / 1000000)); }
image=ubuntu:26.04
docker image inspect $image > /dev/null 2>&1 || docker pull -q $image > /dev/null
docker run --rm -v "$dir:/w:ro" $image bash /w/tasks.sh > "$dir/docker"
"$@" run --put "/tasks.sh=$dir/tasks.sh" /bin/bash /tasks.sh > "$dir/wasmos"
echo "docker run echo: $(ms docker run --rm $image echo) ms"
"$@" bench 30 | sed -n 's/^new VM and echo */new VM and echo: /p'
paste -d' ' "$dir/docker" "$dir/wasmos" | awk '
  BEGIN { printf "%-16s %9s %9s\n", "", "docker", "wasmos" }
  { printf "%-5s %-10s %6.1f ms %6.1f ms %5.1fx\n", $1, $2, $3 / 1000, $6 / 1000, $6 / $3; a[$1] += $3; b[$1] += $6 }
  END { for (k in a) printf "%-5s %-10s %6.1f ms %6.1f ms %5.1fx\n", k, "total", a[k] / 1000, b[k] / 1000, b[k] / a[k] }'
