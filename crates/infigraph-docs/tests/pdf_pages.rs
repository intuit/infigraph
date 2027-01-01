use infigraph_docs::{
    chunk::{chunk_document, ChunkStrategy},
    extract::{DocFormat, ExtractedDoc},
};

#[test]
fn pdf_keeps_page_gaps_offsets_and_unique_chunk_ids() {
    let doc = ExtractedDoc {
        file: "a.pdf".into(),
        content_hash: "hash".into(),
        format: DocFormat::Pdf,
        text: "Café\x0c\x0cSeven".into(),
        page_count: Some(3),
        title: None,
    };
    for strategy in [
        ChunkStrategy::HeadingBounded,
        ChunkStrategy::FixedToken {
            size: 10,
            overlap: 0,
        },
    ] {
        let chunks = chunk_document(&doc, &doc.file, &doc.content_hash, strategy);
        assert_eq!(chunks.len(), 2);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.page, Some(1 + 2 * i));
            assert_eq!(c.id, format!("a.pdf::chunk_{i}"));
            assert_eq!(c.index, i);
            assert_eq!(c.text, doc.text[c.start_offset..c.end_offset]);
        }
    }
}
