#!/usr/bin/env bash
# The Linux archive's compiler for both cc and the HDF5 toolchain file.
set -euo pipefail

IFS=$'\x1f' read -r -a maps <<< "$CAM_RECORDER_PREFIX_MAPS"
exec "$CAM_RECORDER_CC" "$@" "${maps[@]}"
