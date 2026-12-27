#!/usr/bin/env bash
# Download the embedding models thinktank v2 uses from Hugging Face, at pinned
# revisions, and check every file against its known hash before keeping it.
#
#   rust/scripts/fetch-models.sh           all-MiniLM-L6-v2 (about 90 MB, needed)
#   rust/scripts/fetch-models.sh --leaf    also MongoDB/mdbr-leaf-ir (about 92 MB, optional)
#
# Files go to $THINKTANK_MODELS, or ~/.thinktank/models. On Windows, run it in
# Git Bash with THINKTANK_MODELS="$LOCALAPPDATA/thinktank/models".
# A model folder that already exists is left alone (the Node edition fills the
# MiniLM one, so v1 users can skip this).
set -euo pipefail

MODELS="${THINKTANK_MODELS:-$HOME/.thinktank/models}"
: "${MODELS:?}"

sha256() {
  if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | cut -d' ' -f1; else sha256sum "$1" | cut -d' ' -f1; fi
}

# Small files are plain git blobs on Hugging Face: check their git object id.
gitoid() {
  local n
  n=$(wc -c <"$1" | tr -d ' ')
  if command -v shasum >/dev/null 2>&1; then
    { printf 'blob %s\0' "$n"; cat "$1"; } | shasum -a 1 | cut -d' ' -f1
  else
    { printf 'blob %s\0' "$n"; cat "$1"; } | sha1sum | cut -d' ' -f1
  fi
}

# fetch_model <repo> <revision> <folder> then triples of: <file> <sha256|git> <hash>
fetch_model() {
  local repo=$1 rev=$2 dest=$3
  shift 3
  if [ -e "$dest" ]; then
    echo "already there, left alone: $dest"
    return
  fi
  local tmp="$dest.partial"
  if [ -e "$tmp" ]; then
    echo "a partial download is in the way, remove it and run again: $tmp"
    exit 1
  fi
  mkdir -p "$tmp"
  while [ $# -gt 0 ]; do
    local file=$1 kind=$2 want=$3 got
    shift 3
    mkdir -p "$tmp/$(dirname "$file")"
    curl -fsSL --retry 3 --max-time 900 -o "$tmp/$file" "https://huggingface.co/$repo/resolve/$rev/$file"
    if [ "$kind" = sha256 ]; then got=$(sha256 "$tmp/$file"); else got=$(gitoid "$tmp/$file"); fi
    if [ "$got" != "$want" ]; then
      echo "hash mismatch for $repo $file: got $got, want $want. Nothing was installed."
      exit 1
    fi
    echo "ok  $repo  $file"
  done
  mv "$tmp" "$dest"
  echo "installed $dest"
}

fetch_model Xenova/all-MiniLM-L6-v2 751bff37182d3f1213fa05d7196b954e230abad9 "$MODELS/Xenova/all-MiniLM-L6-v2" \
  config.json git 72147e4ff4426ebedbfa2146c4a0999def51a313 \
  tokenizer.json git c17ed520ed8438736732a54957a69306b8822215 \
  tokenizer_config.json git 37fca74771bc76a8e01178ce3a6055a0995f8093 \
  onnx/model.onnx sha256 759c3cd2b7fe7e93933ad23c4c9181b7396442a2ed746ec7c1d46192c469c46e

if [ "${1:-}" = "--leaf" ]; then
  fetch_model MongoDB/mdbr-leaf-ir 4262131b32c3182bd06e67e92ae69d7bd66e0c5c "$MODELS/MongoDB/mdbr-leaf-ir" \
    config.json git 08afa2c540f4a754231326cfb298a9216ae4dfe1 \
    tokenizer.json git c17ed520ed8438736732a54957a69306b8822215 \
    tokenizer_config.json git 92eb83d68f9462fe824a6d02d7db1c7b9fb6a5f1 \
    config_sentence_transformers.json git b867a6e164512addc6670c7e7684085788d9b969 \
    1_Pooling/config.json git cca9464763ad6c4a9b6c9a5ea7d292efe136d8f5 \
    2_Dense/config.json git 3c97bbb2bd4353c0b93b48f9ca6332a799e4a9e5 \
    2_Dense/model.safetensors sha256 b3e7c0e1ef65e39a5ef1ca3bc5e4aef5feafb6e204bd161503145ed062f12c69 \
    model.safetensors sha256 82691b5531ec8323546aa2246f8a5de073aff3bd0d7d98bec0619d2e51ee1297
fi
