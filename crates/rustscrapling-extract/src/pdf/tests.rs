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
    let tokens: Vec<&str> = cmap_tokens(cmap).collect();
    assert!(tokens.len() < 32, "{tokens:?}");
    assert!(tokens.iter().all(|t| !t.is_empty()));
    assert_eq!(
        ToUnicodeCMap::parse(cmap.as_bytes(), &mut |_| Ok(()))
            .unwrap()
            .decode(&[0x00, 0x01], usize::MAX)
            .as_deref(),
        Some("A")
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

fn one_page_pdf(page_resources: &str, content: &[u8], extra: Vec<(u32, Vec<u8>)>) -> Vec<u8> {
    let mut objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
        (
            3,
            format!("<< /Type /Page /Parent 2 0 R /Resources {page_resources} /Contents 4 0 R >>")
                .into_bytes(),
        ),
        (4, stream_obj("", content)),
    ];
    objects.extend(extra);
    build_pdf(&objects, "/Root 1 0 R")
}

fn is_too_large(result: &Result<ExtractedPdf, PdfError>) -> bool {
    matches!(result, Err(PdfError::TooLarge { .. }))
}

#[test]
fn bfrange_repeating_a_long_destination_stops_at_the_budget() {
    let dst = "0041".repeat(1024);
    let cmap = format!("begincmap 1 beginbfrange <0000> <FFFF> <{dst}> endbfrange endcmap");
    let pdf = one_page_pdf(
        "<< /Font << /F1 5 0 R >> >>",
        b"BT /F1 12 Tf <0001> Tj ET",
        vec![
            (
                5,
                b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>"
                    .to_vec(),
            ),
            (6, stream_obj("", cmap.as_bytes())),
        ],
    );

    let result = extract_pdf(&pdf, PdfExtractOptions::default());
    assert!(is_too_large(&result), "got: {result:?}");
}

#[test]
fn form_xobject_that_invokes_itself_repeatedly_ends_within_the_budget() {
    let form = format!("BT /F1 12 Tf (AAAAAAAAAA) Tj ET {}", "/X0 Do ".repeat(12));
    let pdf = one_page_pdf(
        "<< /Font << /F1 5 0 R >> /XObject << /X0 6 0 R >> >>",
        b"/X0 Do",
        vec![
            (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
            (
                6,
                stream_obj(
                    "/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /Font << /F1 5 0 R >> /XObject << /X0 6 0 R >> >>",
                    form.as_bytes(),
                ),
            ),
        ],
    );

    match extract_pdf(&pdf, PdfExtractOptions::default()) {
        Ok(extracted) => assert!(extracted.text.len() <= MAX_EXPANSION_BYTES),
        Err(err) => assert!(matches!(err, PdfError::TooLarge { .. }), "got: {err:?}"),
    }
}

#[test]
fn contents_listing_one_stream_many_times_stops_at_the_budget() {
    let refs = "7 0 R ".repeat(64);
    let mut text = b"BT (".to_vec();
    text.resize(1024 * 1024, b'B');
    text.extend_from_slice(b") Tj ET");
    let pdf = build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                format!("<< /Type /Page /Parent 2 0 R /Contents [{refs}] >>").into_bytes(),
            ),
            (7, stream_obj("", &text)),
        ],
        "/Root 1 0 R",
    );

    let result = extract_pdf(&pdf, PdfExtractOptions::default());
    assert!(is_too_large(&result), "got: {result:?}");
}

#[test]
fn font_inherited_by_many_pages_is_decoded_once() {
    let entries: String = (0..8000u32)
        .map(|i| format!("<{i:04X}> <{:04X}>\n", 0x3042 + i % 80))
        .collect();
    let cmap = format!("begincmap 8000 beginbfchar\n{entries}endbfchar endcmap");
    let compressed = flate_compress(cmap.as_bytes());
    let pages = 200u32;
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 100 + i)).collect();
    let mut objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (
            2,
            format!(
                "<< /Type /Pages /Resources << /Font << /F1 5 0 R >> >> /Kids [{kids}] /Count {pages} >>"
            )
            .into_bytes(),
        ),
        (4, stream_obj("", b"BT /F1 12 Tf <0000> Tj ET")),
        (
            5,
            b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>".to_vec(),
        ),
        (6, stream_obj("/Filter /FlateDecode", &compressed)),
    ];
    objects.extend((0..pages).map(|i| {
        (
            100 + i,
            b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
        )
    }));
    let pdf = build_pdf(&objects, "/Root 1 0 R");
    assert!(cmap.len() * pages as usize > DEFAULT_MAX_DECOMPRESSED_BYTES);

    let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
    assert_eq!(extracted.metadata.page_count, pages as usize);
    assert_eq!(extracted.pages[pages as usize - 1], "\u{3042}");
}

#[test]
fn object_stream_entries_sharing_an_offset_parse_it_once() {
    let n = 5000u32;
    let header: String = (0..n).map(|i| format!("{} 0 ", 100 + i)).collect();
    let body = format!("[{}]", "1 ".repeat(100_000));
    let decoded = format!("{header}{body}");
    let objstm = stream_obj(
        &format!(
            "/Type /ObjStm /N {n} /First {} /Filter /FlateDecode",
            header.len()
        ),
        &flate_compress(decoded.as_bytes()),
    );
    let pdf = build_pdf(
        &[(1, b"<< /Type /Catalog >>".to_vec()), (9, objstm)],
        "/Root 1 0 R",
    );

    let doc = PdfDoc::parse(&pdf, PdfExtractOptions::default()).unwrap();
    let unpacked = (100..100 + n)
        .filter(|id| doc.objects.contains_key(id))
        .count();
    assert_eq!(unpacked, 1);
}

#[test]
fn form_whose_stream_overflows_the_budget_is_not_inflated_again() {
    let mut zeros = b"BT (".to_vec();
    zeros.resize(2 * 1024 * 1024, b'0');
    let form = stream_obj(
        "/Type /XObject /Subtype /Form /Filter /FlateDecode",
        &flate_compress(&zeros),
    );
    let content = format!("BT (Hi) Tj ET {}", "/X0 Do ".repeat(100_000));
    let pdf = one_page_pdf(
        "<< /XObject << /X0 6 0 R >> >>",
        content.as_bytes(),
        vec![(6, form)],
    );
    let options = PdfExtractOptions {
        max_decompressed_bytes: 1024 * 1024,
        ..Default::default()
    };

    let extracted = extract_pdf(&pdf, options).unwrap();
    assert_eq!(extracted.text, "Hi");
}

#[test]
fn one_code_mapped_to_long_text_stops_before_building_it() {
    let dst = "0041".repeat(16 * 1024);
    let cmap = format!("begincmap 1 beginbfchar <0001> <{dst}> endbfchar endcmap");
    let content = format!("BT /F1 12 Tf <{}> Tj ET", "0001".repeat(8 * 1024));
    let pdf = one_page_pdf(
        "<< /Font << /F1 5 0 R >> >>",
        content.as_bytes(),
        vec![
            (
                5,
                b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>"
                    .to_vec(),
            ),
            (6, stream_obj("", cmap.as_bytes())),
        ],
    );

    let result = extract_pdf(&pdf, PdfExtractOptions::default());
    assert!(is_too_large(&result), "got: {result:?}");
}

#[test]
fn contents_array_shared_by_every_page_stops_at_the_budget() {
    let pages = 300u32;
    let refs = "8 0 R ".repeat(100_000);
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 100 + i)).collect();
    let mut objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (
            2,
            format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into_bytes(),
        ),
        (7, format!("[{refs}]").into_bytes()),
        (8, stream_obj("", b"")),
    ];
    objects.extend((0..pages).map(|i| {
        (
            100 + i,
            b"<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>".to_vec(),
        )
    }));
    let pdf = build_pdf(&objects, "/Root 1 0 R");

    let result = extract_pdf(&pdf, PdfExtractOptions::default());
    assert!(is_too_large(&result), "got: {result:?}");
}

#[test]
fn differences_keep_only_single_byte_codes() {
    let pdf = one_page_pdf(
        "<< >>",
        b"",
        vec![(
            5,
            b"<< /Type /Font /Encoding << /Differences [65 /bullet 70000 /space /space] >> >>"
                .to_vec(),
        )],
    );
    let doc = PdfDoc::parse(&pdf, PdfExtractOptions::default()).unwrap();
    let font = doc.objects[&5].as_dict().unwrap();

    let decoder = doc.build_font_decoder(font).unwrap();
    assert_eq!(decoder.differences.len(), 1);
    assert_eq!(decoder.differences[&65], "\u{2022}");
}

#[test]
fn nested_content_arrays_share_one_item_cap() {
    let inner = format!("[{}]", "1 ".repeat(1000));
    let stream = format!("[{}] TJ", inner.repeat(100));
    let first = content_tokens(stream.as_bytes()).next().unwrap();

    fn count(token: &ContentToken) -> usize {
        match token {
            ContentToken::Array(items) => items.len() + items.iter().map(count).sum::<usize>(),
            _ => 0,
        }
    }
    assert!(count(&first) <= MAX_ARRAY_ITEMS, "{}", count(&first));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

const ID0: &[u8] = b"0123456789abcdef";

/// One page showing "Hello encrypted" with the title "Encrypted title",
/// encrypted as `/Encrypt` (object 9) describes, with `key_for(num)`
/// keying object `num`.
fn encrypted_pdf(
    cipher: crypt::Cipher,
    encrypt: String,
    key_for: impl Fn(u32) -> Vec<u8>,
) -> Vec<u8> {
    let seal = |num: u32, data: &[u8]| crypt::tests::encrypt(cipher, &key_for(num), [5; 16], data);
    let content = seal(4, b"BT /F1 12 Tf (Hello encrypted) Tj ET");
    let title = seal(6, b"Encrypted title");
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
            ),
            (4, stream_obj("", &content)),
            (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
            (6, format!("<< /Title <{}> >>", hex(&title)).into_bytes()),
            (9, encrypt.into_bytes()),
        ],
        &format!(
            "/Root 1 0 R /Info 6 0 R /Encrypt 9 0 R /ID [<{0}> <{0}>]",
            hex(ID0)
        ),
    )
}

fn revision4_pdf(cipher: crypt::Cipher, user: Option<Vec<u8>>) -> Vec<u8> {
    let owner = [0x11u8; 32];
    let handler = crypt::StandardHandler {
        revision: 4,
        key_bits: 128,
        owner: &owner,
        user: &[],
        user_key: None,
        permissions: -1324,
        id0: ID0,
        encrypt_metadata: true,
    };
    let file_key = crypt::tests::key_r4(&handler);
    let user = user.unwrap_or_else(|| crypt::tests::user_entry_r4(&file_key, ID0));
    let method = match cipher {
        crypt::Cipher::Rc4 => "V2",
        crypt::Cipher::Aes => "AESV2",
    };
    let encrypt = format!(
        "<< /Filter /Standard /V 4 /R 4 /Length 128 /CF << /StdCF << /AuthEvent /DocOpen /CFM /{method} /Length 16 >> >> /StmF /StdCF /StrF /StdCF /O <{}> /U <{}> /P -1324 >>",
        hex(&owner),
        hex(&user)
    );
    encrypted_pdf(cipher, encrypt, |num| {
        crypt::object_key(&file_key, 4, cipher, num, 0)
    })
}

#[test]
fn reads_rc4_and_aes128_pdfs_that_open_without_a_password() {
    for cipher in [crypt::Cipher::Rc4, crypt::Cipher::Aes] {
        let extracted = extract_pdf(&revision4_pdf(cipher, None), PdfExtractOptions::default())
            .unwrap_or_else(|err| panic!("{cipher:?}: {err}"));
        assert_eq!(extracted.text, "Hello encrypted", "{cipher:?}");
        assert_eq!(extracted.metadata.title.as_deref(), Some("Encrypted title"));
    }
}

#[test]
fn reads_aes256_pdf_that_opens_without_a_password() {
    let file_key = [0x42u8; 32];
    let (user, user_key) = crypt::tests::user_entries_r6(&file_key);
    let encrypt = format!(
        "<< /Filter /Standard /V 5 /R 6 /Length 256 /CF << /StdCF << /AuthEvent /DocOpen /CFM /AESV3 /Length 32 >> >> /StmF /StdCF /StrF /StdCF /O <{0}> /OE <{1}> /U <{2}> /UE <{3}> /P -1324 /Perms <{1}> >>",
        hex(&[0x22; 48]),
        hex(&[0x33; 32]),
        hex(&user),
        hex(&user_key)
    );
    let pdf = encrypted_pdf(crypt::Cipher::Aes, encrypt, |_| file_key.to_vec());

    let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
    assert_eq!(extracted.text, "Hello encrypted");
    assert_eq!(extracted.metadata.title.as_deref(), Some("Encrypted title"));
}

#[test]
fn pdf_that_needs_a_user_password_stays_encrypted() {
    let pdf = revision4_pdf(crypt::Cipher::Aes, Some(vec![0x5A; 32]));
    let err = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap_err();
    assert_eq!(err, PdfError::Encrypted);
}

#[test]
fn extracts_pdf_table_with_column_alignment_and_merges_multipage_repeating_header() {
    // Page 1: heading + 3-column table (header + 2 data rows)
    let p1 = flate_compress(
        b"BT /F1 12 Tf \
          1 0 0 1 72 760 Tm (Quarterly Revenue Summary) Tj \
          1 0 0 1 72 720 Tm (Quarter) Tj \
          1 0 0 1 200 720 Tm (Revenue) Tj \
          1 0 0 1 320 720 Tm (Growth) Tj \
          1 0 0 1 72 700 Tm (2025-Q1) Tj \
          1 0 0 1 200 700 Tm ($1,200) Tj \
          1 0 0 1 320 700 Tm (10.5%) Tj \
          1 0 0 1 72 680 Tm (2025-Q2) Tj \
          1 0 0 1 200 680 Tm ($1,350) Tj \
          1 0 0 1 320 680 Tm (12.5%) Tj \
          ET",
    );
    // Page 2: repeating header + 2 continuation data rows
    let p2 = flate_compress(
        b"BT /F1 12 Tf \
          1 0 0 1 72 720 Tm (Quarter) Tj \
          1 0 0 1 200 720 Tm (Revenue) Tj \
          1 0 0 1 320 720 Tm (Growth) Tj \
          1 0 0 1 72 700 Tm (2025-Q3) Tj \
          1 0 0 1 200 700 Tm ($1,500) Tj \
          1 0 0 1 320 700 Tm (11.1%) Tj \
          1 0 0 1 72 680 Tm (2025-Q4) Tj \
          1 0 0 1 200 680 Tm ($1,650) Tj \
          1 0 0 1 320 680 Tm (10.0%) Tj \
          ET",
    );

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
        ],
        "/Root 1 0 R",
    );

    let result = extract_tables_from_pdf(&pdf, PdfExtractOptions::default()).unwrap();
    assert_eq!(
        result.total_tables, 1,
        "multipage table should merge into 1"
    );
    assert_eq!(
        result.total_rows, 4,
        "repeating header should not duplicate"
    );

    let table = &result.tables[0];
    assert_eq!(table.kind, TableKind::PdfTable);
    assert_eq!(table.heading.as_deref(), Some("Quarterly Revenue Summary"));
    assert_eq!(table.page, Some(1));
    assert_eq!(table.page_end, Some(2));
    assert_eq!(table.headers, vec!["Quarter", "Revenue", "Growth"]);
    assert_eq!(table.rows[0], vec!["2025-Q1", "$1,200", "10.5%"]);
    assert_eq!(table.rows[3], vec!["2025-Q4", "$1,650", "10.0%"]);
    assert_eq!(table.columns[1].inferred_type, ColumnType::Currency);
    assert_eq!(table.columns[1].unit.as_deref(), Some("USD"));
    assert_eq!(table.columns[2].inferred_type, ColumnType::Percent);
}
