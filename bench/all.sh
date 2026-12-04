#!/usr/bin/env bash
# Runs the full matrix, one stack at a time.
set -u
cd "$(dirname "$0")/.."
for t in direct gateway gateway-cache; do bench/run.sh $t json 200; done
for t in direct gateway; do bench/run.sh $t stream 200; done
for t in direct gateway; do CONCS="50 200" bench/run.sh $t json 0; done
for t in litellm; do bench/run.sh $t json 200; bench/run.sh $t stream 200; CONCS="50 200" bench/run.sh $t json 0; done
echo ALLDONE
