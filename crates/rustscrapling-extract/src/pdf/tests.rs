use super::*;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::Write;

fn flate_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn utf16be_hex(s: &str) -> String {
    let mut hex = String::from("FEFF");
    for unit in s.encode_utf16() {
        hex.push_str(&format!("{unit:04X}"));
    }
    hex
}

fn build_pdf(objects: &[(u32, Vec<u8>)], trailer_entries: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = BTreeMap::new();
    for (id, body) in objects {
        offsets.insert(*id, out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let max_id = objects.iter().map(|(id, _)| *id).max().unwrap_or(0);
    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max_id + 1).as_bytes());
    for id in 1..=max_id {
        let off = offsets.get(&id).copied().unwrap_or(0);
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} {trailer_entries} >>\nstartxref\n{xref_pos}\n%%EOF\n",
            max_id + 1
        )
        .as_bytes(),
    );
    out
}

fn stream_obj(dict_extra: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< /Length {} {dict_extra} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

#[test]
fn extracts_english_flate_pdf_text_and_metadata() {
    let p1 = flate_compress(b"BT /F1 12 Tf 72 720 Td (Hello RustScrapling PDF!) Tj ET");
    let p2 = flate_compress(b"BT /F1 12 Tf 72 720 Td [(Second) -250 (Page) -250 (Body)] TJ ET");
    let pdf = build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>"
                    .to_vec(),
            ),
            (
                5,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ),
            (6, stream_obj("/Filter /FlateDecode", &p1)),
            (7, stream_obj("/Filter /FlateDecode", &p2)),
            (
                8,
                b"<< /Title (Annual Report 2026) /Author (Jane Doe) >>".to_vec(),
            ),
        ],
        "/Root 1 0 R /Info 8 0 R",
    );

    assert!(is_pdf(Some("application/pdf"), &pdf));
    assert!(is_pdf(Some("application/octet-stream"), &pdf));

    let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
    assert_eq!(
        extracted.metadata.title.as_deref(),
        Some("Annual Report 2026")
    );
    assert_eq!(extracted.metadata.author.as_deref(), Some("Jane Doe"));
    assert_eq!(extracted.metadata.page_count, 2);
    assert!(extracted.text.contains("Hello RustScrapling PDF!"));
    assert!(extracted.text.contains("Second Page Body"));
    assert!(extracted.markdown.starts_with("# Annual Report 2026\n\n"));
}

#[test]
fn tokenize_cmap_skips_dictionary_close_and_terminates() {
    let cmap = "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
1 beginbfchar\n<0001> <0041>\nendbfchar\n>";
    let tokens = tokenize_cmap(cmap);
    assert!(tokens.len() < 32, "{tokens:?}");
    assert!(tokens.iter().all(|t| !t.is_empty()));
    assert_eq!(
        ToUnicodeCMap::parse(cmap.as_bytes()).decode(&[0x00, 0x01]),
        "A"
    );
}

#[test]
fn extracts_japanese_utf16be_metadata_and_tounicode_cmap_text() {
    let cmap = b"\
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0001> <00FF>
endcodespacerange
3 beginbfchar
<0001> <65E5>
<0002> <672C>
<0003> <8A9E>
endbfchar
1 beginbfrange
<0010> <0012> <3042>
endbfrange
endcmap
end
end
";
    let content = b"BT /F1 12 Tf 72 720 Td <000100020003> Tj T* <001000110012> Tj ET";
    let title_hex = utf16be_hex("日本語レポート");
    let author_hex = utf16be_hex("山田太郎");
    let info = format!("<< /Title <{title_hex}> /Author <{author_hex}> >>").into_bytes();

    let pdf = build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 5 0 R >>"
                    .to_vec(),
            ),
            (5, stream_obj("/Filter /FlateDecode", &flate_compress(cmap))),
            (6, stream_obj("", content)),
            (7, info),
        ],
        "/Root 1 0 R /Info 7 0 R",
    );

    let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
    assert_eq!(extracted.metadata.title.as_deref(), Some("日本語レポート"));
    assert_eq!(extracted.metadata.author.as_deref(), Some("山田太郎"));
    assert_eq!(extracted.metadata.page_count, 1);
    assert!(extracted.text.contains("日本語"), "got: {}", extracted.text);
    // 0x3042 = あ, 0x3043 = ぃ, 0x3044 = い
    assert!(extracted.text.contains("あぃい"), "got: {}", extracted.text);
}

#[test]
fn returns_typed_error_for_encrypted_pdf() {
    let pdf = build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R >>".to_vec()),
            (
                4,
                b"<< /Filter /Standard /V 2 /R 3 /O <AABB> /U <CCDD> /P -4 >>".to_vec(),
            ),
        ],
        "/Root 1 0 R /Encrypt 4 0 R",
    );

    let err = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap_err();
    assert_eq!(err, PdfError::Encrypted);
}

#[test]
fn returns_typed_error_for_image_only_pdf() {
    let content = b"q 612 0 0 792 0 0 cm /Im0 Do Q";
    let pdf = build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                stream_obj(
                    "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB",
                    &[255, 0, 0],
                ),
            ),
            (5, stream_obj("", content)),
        ],
        "/Root 1 0 R",
    );

    let err = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap_err();
    assert_eq!(err, PdfError::ImageOnly { page_count: 1 });
}

#[test]
fn enforces_pdf_size_cap() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.resize(2048, b' ');
    let err = extract_pdf(
        &pdf,
        PdfExtractOptions {
            max_bytes: 1024,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(
        err,
        PdfError::TooLarge {
            size: 2048,
            max_bytes: 1024,
        }
    );
}
