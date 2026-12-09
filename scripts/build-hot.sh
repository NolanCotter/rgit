#!/usr/bin/env bash
# Build the size-optimized hot binary and its compatibility binary.
#
# Cargo cannot apply -no-pie only to final binary links through a profile-wide
# rustflag without also breaking proc-macro shared-library links. `cargo rustc`
# scopes that flag to the final rgit link. The small binary does not use
# exception unwinding (panic=abort), so the unused unwind tables are removed
# after link; that is part of the measured artifact size, not a post-hoc
# compression trick.

set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
crate_dir=$(dirname "$script_dir")
cd "$crate_dir"

cargo=${CARGO:-}
if [[ -z $cargo ]]; then
  if [[ -x $HOME/.cargo/bin/cargo ]]; then
    cargo=$HOME/.cargo/bin/cargo
  else
    cargo=cargo
  fi
fi

"$cargo" build --release --bin rgit-full
"$cargo" rustc --release --bin rgit -- -C opt-level=z -C link-arg=-no-pie

binary=$crate_dir/target/release/rgit
remove=()
for section in .eh_frame .eh_frame_hdr .gcc_except_table; do
  if readelf -S "$binary" 2>/dev/null | grep -qF "$section"; then
    remove+=(--remove-section "$section")
  fi
done
if ((${#remove[@]})); then
  objcopy "${remove[@]}" "$binary"
fi

printf 'rgit: %s bytes\n' "$(stat -c %s "$binary")"
printf 'rgit-full: %s bytes\n' "$(stat -c %s "$crate_dir/target/release/rgit-full")"
printf '/usr/bin/git: %s bytes\n' "$(stat -c %s /usr/bin/git 2>/dev/null || echo unknown)"
