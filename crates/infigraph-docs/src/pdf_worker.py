"""Private JSON-lines worker launched with isolated Python by the document indexer."""
import json
import os
from pathlib import Path
import sys
from functools import cache

# Keep third-party logging out of the protocol stream.
reply = os.fdopen(os.dup(1), "w", encoding="utf-8")
os.dup2(2, 1)
os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1")
models = Path(os.environ["INFIGRAPH_PDF_MODELS"])


@cache
def ocr():
    from rapidocr import RapidOCR

    root = models / "RapidOcr"
    files = {
        "Det.model_path": "PP-OCRv6_det_small.onnx",
        "Rec.model_path": "PP-OCRv6_rec_small.onnx",
        "Rec.rec_keys_path": "ppocrv6_dict.txt",
        "Cls.model_path": "ch_ppocr_mobile_v2.0_cls_mobile.onnx",
    }
    return RapidOCR(params={key: str((root / name).resolve(strict=True))
                            for key, name in files.items()})


def recognize(path, number):
    import numpy as np
    import pypdfium2 as pdf

    with pdf.PdfDocument(path) as document:
        page = document[number - 1]
        if not any(page.get_objects(filter=[pdf.raw.FPDF_PAGEOBJ_IMAGE])):
            return ""
        scale = min(3, 3200 / max(page.get_size()))
        image = page.render(scale=scale).to_pil().convert("RGB")
        result = ocr()(np.asarray(image)[:, :, ::-1].copy())
        return "\n".join(result.txts or [])


@cache
def converter():
    from docling.document_converter import DocumentConverter, PdfFormatOption
    from docling.datamodel.base_models import InputFormat
    from docling.datamodel.pipeline_options import PdfPipelineOptions, RapidOcrOptions
    from docling.datamodel.accelerator_options import AcceleratorOptions, AcceleratorDevice

    options = PdfPipelineOptions(
        artifacts_path=models, enable_remote_services=False,
        do_ocr=True, do_table_structure=True, ocr_options=RapidOcrOptions(lang=["en"]),
        accelerator_options=AcceleratorOptions(device=AcceleratorDevice.CPU, num_threads=4),
    )
    return DocumentConverter(allowed_formats=[InputFormat.PDF], format_options={
        InputFormat.PDF: PdfFormatOption(pipeline_options=options)
    })


def structured(path, number, tables_only):
    from docling_core.types.doc import TableItem, TextItem

    doc = converter().convert(path, page_range=(number, number)).document
    parts = []
    found = False
    for item, _ in doc.iterate_items():
        if isinstance(item, TableItem):
            grid = item.data.grid
            if not grid:
                continue
            found = True
            headers = [cell.text if cell.column_header else "" for cell in grid[0]]
            for row in grid:
                parts.append(" | ".join(
                    f"{heading}: {cell.text}" if heading and not cell.column_header else cell.text
                    for heading, cell in zip(headers, row)
                ))
        elif isinstance(item, TextItem):
            parts.append(item.text)
    return "\n\n".join(parts) if found or not tables_only else ""


@cache
def document_converter():
    from docling.document_converter import DocumentConverter
    from docling.datamodel.base_models import InputFormat as F

    return DocumentConverter(allowed_formats=[
        F.MD, F.DOCX, F.PPTX, F.XLSX, F.HTML, F.ASCIIDOC, F.RTF, F.EPUB
    ])


def document_text(path):
    from docling.datamodel.base_models import ConversionStatus, InputFormat
    from docling_core.types.io import DocumentStream
    from io import BytesIO

    source = Path(path)
    data = source.read_bytes()
    literal = source.suffix in {".rst", ".org", ".txt", ".xml", ".xsl", ".xsd", ".svg", ".plist"}
    if literal:
        # Preserve literal markup and whitespace in formats without a general reader.
        import html
        body = html.escape(data.decode("utf-8-sig"))
        result = document_converter().convert_string(
            f"<html><body><pre>{body}</pre></body></html>", format=InputFormat.HTML
        )
    else:
        result = document_converter().convert(DocumentStream(name=source.name, stream=BytesIO(data)))
    if result.status != ConversionStatus.SUCCESS:
        raise ValueError(f"incomplete conversion: {result.status}")
    text = "\n".join(item.text for item in result.document.texts) if literal else result.document.export_to_markdown(
        escape_underscores=False, escape_html=False, image_placeholder=""
    )
    if not text.strip() and data.strip():
        raise ValueError("empty document conversion")
    return text


for line in sys.stdin:
    try:
        path, number, mode = json.loads(line)
        if mode == "pdf-info":
            from docling.datamodel.document import InputDocument
            from docling.datamodel.base_models import InputFormat
            from docling.backend.pypdfium2_backend import PyPdfiumDocumentBackend

            pdf = InputDocument(Path(path), InputFormat.PDF, PyPdfiumDocumentBackend)
            if pdf._backend is not None:
                pdf._backend.unload()
            if not pdf.valid or not pdf.page_count:
                raise ValueError("invalid PDF")
            text = str(pdf.page_count)
        elif mode == "document":
            text = document_text(path)
        elif mode == "ocr":
            text = recognize(path, number)
        else:
            text = structured(path, number, mode == "table")
        response = {"text": text.replace("\f", "\n")}
    except Exception as error:
        response = {"error": str(error)[:500]}
    print(json.dumps(response, ensure_ascii=False), file=reply, flush=True)
