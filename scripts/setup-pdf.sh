#!/bin/sh
# Provision once on machines that index documents. Retrieval needs only the index.
set -eu
root="$HOME/.local/share/infigraph-pdf"
mkdir -p "$root"
if [ ! -x "$root/venv/bin/python" ]; then
    uv venv --python 3.12 "$root/venv"
fi
uv pip install --python "$root/venv/bin/python" --torch-backend cpu \
    docling==2.159.1 rapidocr==3.10.1 onnxruntime==1.32.0
"$root/venv/bin/docling-tools" models download layout tableformer rapidocr --output-dir "$root/models"
test -s "$root/models/RapidOcr/PP-OCRv6_rec_small.onnx"
"$root/venv/bin/python" -I -c 'import rapidocr, onnxruntime; from docling.document_converter import DocumentConverter'
echo 'Ready. The next incremental document index uses Docling. Install LibreOffice Writer for RTF.'
