#!/usr/bin/env bash
# Tải thêm các model ngôn ngữ khác (Nhật, Hàn, Trung, Pháp, Đức...) từ dkaraush/tinyasr
set -euo pipefail

MODELS_DIR="$(cd "$(dirname "$0")/.." && pwd)/models"
mkdir -p "$MODELS_DIR"

if [ $# -eq 0 ]; then
  echo "Cách dùng: $0 <mã-model> [mã-model-2 ...]"
  echo "Ví dụ:     $0 ja zh ko fr-de"
  exit 1
fi

BASE_URL="https://raw.githubusercontent.com/dkaraush/tinyasr/main/models"
for m in "$@"; do
  fname="${m%.tzf.gz}.tzf.gz"
  echo "Đang tải $fname -> $MODELS_DIR/$fname ..."
  curl -fL "$BASE_URL/$fname" -o "$MODELS_DIR/$fname"
done
echo "Hoàn tất!"
