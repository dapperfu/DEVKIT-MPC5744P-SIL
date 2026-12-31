#!/bin/sh
# Clone e200-rs beside this project, where the Cargo.toml files look for it.
# Every workflow gets it from here. E200_RS_REF chooses another branch or tag.
set -eu
cd "$(dirname "$0")/.."

# main has no lockstep core yet, which src/chip.rs needs.
ref=${E200_RS_REF:-feat/lockstep}
git clone --quiet --depth 1 --branch "$ref" https://github.com/dapperfu/e200-rs ../e200-rs
echo "e200-rs $ref $(git -C ../e200-rs rev-parse HEAD)"
