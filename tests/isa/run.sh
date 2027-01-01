#!/bin/sh
# Compare every instruction with QEMU. Needs riscv64-linux-gnu-gcc and qemu-riscv64-static.
set -e
cd "$(dirname "$0")/../.."
d=target/isa; mkdir -p $d
python3 tests/isa/gen.py $d/cases
riscv64-linux-gnu-gcc -O1 -static -march=rv64gc -I$d -o $d/isa tests/isa/main.c $d/cases.S
qemu-riscv64-static -cpu max,vlen=256,rvv_ta_all_1s=off,rvv_ma_all_1s=off $d/isa > $d/qemu.txt &
WASMOS_PUT=/isa=$d/isa ${WASMOS:-./target/release/wasmos run image} /isa > $d/wasmos.txt
wait
if diff $d/qemu.txt $d/wasmos.txt > $d/diff.txt; then echo "$(wc -l < $d/qemu.txt) instruction cases match QEMU"; else
  grep '^>' $d/diff.txt | head -${SHOW:-60}; echo "$(grep -c '^>' $d/diff.txt) of $(wc -l < $d/qemu.txt) differ"; exit 1; fi
