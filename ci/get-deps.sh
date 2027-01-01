#!/bin/sh
# Clone what the Cargo.toml files look for: e200-rs beside this project, and
# xcp-tools-rs and lldb-gui-rs beside the folder of this project. Every workflow
# gets them from here. E200_RS_REF, XCP_TOOLS_REF and LLDB_GUI_REF choose
# another branch or tag.
set -eu
cd "$(dirname "$0")/.."

# main has no lockstep core yet, which src/chip.rs needs.
ref=${E200_RS_REF:-feat/lockstep}
git clone --quiet --depth 1 --branch "$ref" https://github.com/dapperfu/e200-rs ../e200-rs
echo "e200-rs $ref $(git -C ../e200-rs rev-parse HEAD)"

# The XCP pane.
ref=${XCP_TOOLS_REF:-web-client}
git clone --quiet --depth 1 --branch "$ref" https://github.com/dapperfu/xcp-tools-rs ../../xcp-tools-rs
echo "xcp-tools-rs $ref $(git -C ../../xcp-tools-rs rev-parse HEAD)"

# The Debugger pane. Its repository is named llvm-gui-rs.
ref=${LLDB_GUI_REF:-main}
git clone --quiet --depth 1 --branch "$ref" https://github.com/dapperfu/llvm-gui-rs ../../lldb-gui-rs
echo "lldb-gui-rs $ref $(git -C ../../lldb-gui-rs rev-parse HEAD)"
