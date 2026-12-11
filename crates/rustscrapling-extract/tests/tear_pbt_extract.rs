//! Layer 2 property-based invariant tests for `rustscrapling-extract` powered by `tear-pbt`.
//!
//! Covers:
//! 1. Arbitrary nested HTML trees (`h1`–`h4`, paragraphs, lists, special characters) never panic
//!    during HTML->Markdown extraction or outline parsing, and produce deterministic output.
//! 2. Multi-section selection (`select_sections`) with parent + descendant selectors never
//!    duplicates child text (#318 invariant).
//! 3. Arbitrary HTML `<table>` structures extract cleanly without panics and preserve row/column
//!    counts (#289 invariant).

use rustscrapling_extract::{
    extract, extract_outline, extract_tables_from_html, filter_markdown_by_query,
    parse_markdown_sections, rank_paragraphs, select_sections, ExtractOptions, TableKind,
};
use tear_pbt::gen::{self, Charset, Gen};

#[derive(Clone, Debug)]
enum HtmlBlock {
    Heading { level: u8, text: String },
    Paragraph(String),
    List { ordered: bool, items: Vec<String> },
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn gen_safe_text() -> Gen<String> {
    let special = gen::constant_from([
        "Alpha & Beta",
        "Price < 100 > 50",
        "Quoted \"text\" and 'single'",
        "Markdown *bold* _italic_ `code` [link](https://example.com)",
        "Pipe | Col | Value #hash ~tilde",
        "日本語テキスト 1,234円 (税込)",
        "Heading — dash – en-dash … ellipsis",
    ])
    .map(str::to_owned);

    gen::frequency([
        (3, gen::ascii_printable().min_len(1).max_len(40)),
        (
            2,
            gen::string()
                .charset(Charset::Unicode)
                .min_len(1)
                .max_len(24),
        ),
        (3, special),
    ])
}

fn gen_html_block() -> Gen<HtmlBlock> {
    let heading = gen::tuple((gen::u8_range(1..=4), gen_safe_text()))
        .map(|(level, text)| HtmlBlock::Heading { level, text });
    let paragraph = gen_safe_text().map(HtmlBlock::Paragraph);
    let list = gen::tuple((gen::bool(), gen::vec(gen_safe_text(), 1..=5)))
        .map(|(ordered, items)| HtmlBlock::List { ordered, items });

    gen::frequency([(3, heading), (4, paragraph), (2, list)])
}

fn render_html_doc(blocks: &[HtmlBlock]) -> String {
    let mut html =
        String::from("<!DOCTYPE html><html><head><title>PBT</title></head><body><main><article>");
    for block in blocks {
        match block {
            HtmlBlock::Heading { level, text } => {
                html.push_str(&format!("<h{level}>{}</h{level}>\n", escape_html(text)));
            }
            HtmlBlock::Paragraph(text) => {
                html.push_str(&format!("<p>{}</p>\n", escape_html(text)));
            }
            HtmlBlock::List { ordered, items } => {
                let tag = if *ordered { "ol" } else { "ul" };
                html.push_str(&format!("<{tag}>"));
                for item in items {
                    html.push_str(&format!("<li>{}</li>", escape_html(item)));
                }
                html.push_str(&format!("</{tag}>\n"));
            }
        }
    }
    html.push_str("</article></main></body></html>");
    html
}

#[test]
fn tear_pbt_html_tree_extract_and_outline_never_panic_and_are_deterministic() {
    tear_pbt::property(gen::vec(gen_html_block(), 1..=16), |_cx, blocks| {
        let html = render_html_doc(&blocks);

        let page1 = extract(&html, ExtractOptions::default())
            .expect("valid HTML5 document must extract without error");
        let page2 =
            extract(&html, ExtractOptions::default()).expect("second extraction must also succeed");

        assert_eq!(
            page1.markdown, page2.markdown,
            "HTML->Markdown extraction must be deterministic"
        );
        assert_eq!(
            page1.text, page2.text,
            "HTML->text extraction must be deterministic"
        );

        let outline1 = extract_outline(&page1.markdown);
        let outline2 = extract_outline(&page2.markdown);
        assert_eq!(
            outline1, outline2,
            "outline extraction must be deterministic"
        );
        assert_eq!(outline1.section_count, outline1.sections.len());
        assert_eq!(outline1.total_chars, page1.markdown.chars().count());

        for (pos, sec) in outline1.sections.iter().enumerate() {
            assert_eq!(
                sec.index,
                pos + 1,
                "section indices must be 1-based contiguous"
            );
            assert!(
                sec.level <= 6,
                "heading level must be 0 (preamble) or 1..=6, got {}",
                sec.level
            );
            assert!(!sec.id.is_empty(), "section slug id must never be empty");
        }
    })
    .failure_dir("none")
    .check();
}

#[derive(Clone, Debug)]
struct NestedSectionSpec {
    parent_count: usize,
    children_per_parent: Vec<usize>,
    add_grandchild: Vec<bool>,
    pick_parent_idx: usize,
    pick_child_offset: usize,
    reverse_order: bool,
}

fn gen_nested_section_spec() -> Gen<NestedSectionSpec> {
    gen::usize_range(1..=4).flat_map(|parent_count| {
        gen::tuple((
            gen::vec(gen::usize_range(1..=3), parent_count..=parent_count),
            gen::vec(gen::bool(), parent_count..=parent_count),
            gen::usize_range(0..=(parent_count - 1)),
            gen::usize_range(0..=5),
            gen::bool(),
        ))
        .map(
            move |(
                children_per_parent,
                add_grandchild,
                pick_parent_idx,
                pick_child_offset,
                reverse_order,
            )| {
                NestedSectionSpec {
                    parent_count,
                    children_per_parent,
                    add_grandchild,
                    pick_parent_idx,
                    pick_child_offset,
                    reverse_order,
                }
            },
        )
    })
}

#[test]
fn tear_pbt_multi_section_parent_and_child_never_duplicates_child_text() {
    tear_pbt::property(gen_nested_section_spec(), |_cx, spec| {
        let mut md = String::new();
        let mut parent_child_pairs: Vec<(String, String, String)> = Vec::new();

        for p in 0..spec.parent_count {
            let parent_slug = format!("parent-section-{p}");
            md.push_str(&format!(
                "# Parent Section {p}\n\nParent body sentinel P{p}_UNIQUE.\n\n"
            ));

            let child_count = spec.children_per_parent[p];
            for c in 0..child_count {
                let child_slug = format!("child-section-{p}-{c}");
                let child_sentinel = format!("CHILD_SENTINEL_{p}_{c}_TOKEN");
                md.push_str(&format!(
                    "## Child Section {p} {c}\n\nChild content {child_sentinel}.\n\n"
                ));
                parent_child_pairs.push((parent_slug.clone(), child_slug.clone(), child_sentinel));

                if spec.add_grandchild[p] && c == 0 {
                    let grand_slug = format!("grandchild-section-{p}-{c}");
                    let grand_sentinel = format!("GRAND_SENTINEL_{p}_{c}_TOKEN");
                    md.push_str(&format!(
                        "### Grandchild Section {p} {c}\n\nGrandchild content {grand_sentinel}.\n\n"
                    ));
                    parent_child_pairs.push((
                        parent_slug.clone(),
                        grand_slug.clone(),
                        grand_sentinel,
                    ));
                }
            }
        }

        let sections = parse_markdown_sections(&md);
        assert!(
            !parent_child_pairs.is_empty(),
            "generator always produces at least one parent/child pair"
        );

        let pair_idx = (spec.pick_parent_idx + spec.pick_child_offset) % parent_child_pairs.len();
        let (parent_id, child_id, child_sentinel) = &parent_child_pairs[pair_idx];

        let query_by_id = if spec.reverse_order {
            format!("{child_id},{parent_id}")
        } else {
            format!("{parent_id},{child_id}")
        };

        let sel = select_sections(&sections, &query_by_id)
            .expect("parent+child id selection must succeed");

        let child_sec = sections
            .iter()
            .find(|s| &s.id == child_id)
            .expect("child section must exist");
        assert!(
            sel.omitted_nested_indices.contains(&child_sec.index),
            "nested child section [{}] must be omitted when parent '{}' is also selected",
            child_sec.index,
            parent_id
        );

        // Pairwise non-overlapping byte spans across all returned sections.
        for i in 0..sel.sections.len() {
            for j in (i + 1)..sel.sections.len() {
                let a = sel.sections[i];
                let b = sel.sections[j];
                assert!(
                    a.end_byte <= b.start_byte || b.end_byte <= a.start_byte,
                    "selected sections must have disjoint byte ranges: {:?} vs {:?}",
                    (a.start_byte, a.end_byte),
                    (b.start_byte, b.end_byte)
                );
            }
        }

        // Combined content must contain the child sentinel exactly once (never duplicated).
        let combined: String = sel
            .sections
            .iter()
            .map(|s| s.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let occurrences = combined.matches(child_sentinel.as_str()).count();
        assert_eq!(
            occurrences, 1,
            "child text sentinel '{child_sentinel}' must appear exactly once, found {occurrences}"
        );

        // Same invariant holds for numeric index selection (e.g. `1,2` / `2,1`).
        let parent_sec = sections
            .iter()
            .find(|s| &s.id == parent_id)
            .expect("parent section must exist");
        let query_by_idx = if spec.reverse_order {
            format!("{},{}", child_sec.index, parent_sec.index)
        } else {
            format!("{},{}", parent_sec.index, child_sec.index)
        };
        let sel_idx = select_sections(&sections, &query_by_idx)
            .expect("parent+child numeric index selection must succeed");
        let combined_idx: String = sel_idx
            .sections
            .iter()
            .map(|s| s.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        assert_eq!(
            combined_idx.matches(child_sentinel.as_str()).count(),
            1,
            "numeric index parent+child selection must never duplicate child text"
        );
    })
    .failure_dir("none")
    .check();
}

#[derive(Clone, Debug)]
struct TableSpec {
    cols: usize,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    use_thead: bool,
}

fn gen_cell_value() -> Gen<String> {
    gen::frequency([
        (2, gen::i32_range(-10_000..=10_000).map(|n| n.to_string())),
        (2, gen::u32_range(1..=999).map(|n| format!("${n}.00"))),
        (1, gen::u8_range(0..=100).map(|n| format!("{n}%"))),
        (2, gen::alphanumeric().min_len(1).max_len(16)),
        (
            1,
            gen::constant_from(["¥1,200", "2026-12-11", "true", "A & B", "項目テスト"])
                .map(str::to_owned),
        ),
    ])
}

fn gen_regular_table() -> Gen<TableSpec> {
    gen::tuple((
        gen::usize_range(1..=6),
        gen::usize_range(1..=8),
        gen::bool(),
    ))
    .flat_map(|(cols, row_count, use_thead)| {
        let headers = gen::vec(gen::alphanumeric().min_len(1).max_len(12), cols..=cols);
        let row = gen::vec(gen_cell_value(), cols..=cols);
        let rows = gen::vec(row, row_count..=row_count);
        gen::tuple((headers, rows)).map(move |(headers, rows)| TableSpec {
            cols,
            headers,
            rows,
            use_thead,
        })
    })
}

#[test]
fn tear_pbt_html_table_extraction_preserves_dimensions_without_panics() {
    tear_pbt::property(gen_regular_table(), |_cx, spec| {
        let mut html = String::from("<!DOCTYPE html><html><body><table>");
        if spec.use_thead {
            html.push_str("<thead><tr>");
            for (idx, h) in spec.headers.iter().enumerate() {
                html.push_str(&format!("<th>H{idx}_{}</th>", escape_html(h)));
            }
            html.push_str("</tr></thead><tbody>");
        } else {
            html.push_str("<tr>");
            for (idx, h) in spec.headers.iter().enumerate() {
                html.push_str(&format!("<th>H{idx}_{}</th>", escape_html(h)));
            }
            html.push_str("</tr>");
        }

        for row in &spec.rows {
            html.push_str("<tr>");
            for cell in row {
                html.push_str(&format!("<td>{}</td>", escape_html(cell)));
            }
            html.push_str("</tr>");
        }
        if spec.use_thead {
            html.push_str("</tbody>");
        }
        html.push_str("</table></body></html>");

        let res = extract_tables_from_html(&html).expect("table extraction must not error");
        assert_eq!(res.total_tables, res.tables.len());
        assert_eq!(res.total_tables, 1, "expected exactly 1 extracted table");
        assert_eq!(res.total_rows, spec.rows.len());

        let table = &res.tables[0];
        assert_eq!(table.kind, TableKind::HtmlTable);
        assert_eq!(
            table.headers.len(),
            spec.cols,
            "header count must match table column count"
        );
        assert_eq!(
            table.columns.len(),
            spec.cols,
            "column metadata count must match table column count"
        );
        assert_eq!(
            table.rows.len(),
            spec.rows.len(),
            "extracted row count must match input body row count"
        );
        assert_eq!(
            table.records.len(),
            spec.rows.len(),
            "JSON record count must match input body row count"
        );
        for (r_idx, row) in table.rows.iter().enumerate() {
            assert_eq!(
                row.len(),
                spec.cols,
                "row {r_idx} width must match column count"
            );
        }
    })
    .failure_dir("none")
    .check();
}

#[derive(Clone, Debug)]
struct SpanCell {
    colspan: u8,
    rowspan: u8,
    is_header: bool,
    text: String,
}

#[test]
fn tear_pbt_irregular_colspan_rowspan_tables_never_panic_and_stay_rectangular() {
    let cell_gen = gen::tuple((
        gen::u8_range(1..=4),
        gen::u8_range(1..=3),
        gen::bool(),
        gen::frequency([
            (1, gen::constant_from([""]).map(str::to_owned)),
            (3, gen_cell_value()),
        ]),
    ))
    .map(|(colspan, rowspan, is_header, text)| SpanCell {
        colspan,
        rowspan,
        is_header,
        text,
    });
    let table_gen = gen::vec(gen::vec(cell_gen, 1..=5), 1..=6);

    tear_pbt::property(table_gen, |_cx, rows| {
        let mut html = String::from("<!DOCTYPE html><html><body><table>");
        for row in &rows {
            html.push_str("<tr>");
            for cell in row {
                let tag = if cell.is_header { "th" } else { "td" };
                html.push_str(&format!(
                    "<{tag} colspan=\"{}\" rowspan=\"{}\">{}</{tag}>",
                    cell.colspan,
                    cell.rowspan,
                    escape_html(&cell.text)
                ));
            }
            html.push_str("</tr>");
        }
        html.push_str("</table></body></html>");

        let res = extract_tables_from_html(&html)
            .expect("irregular colspan/rowspan table must never error");
        assert_eq!(res.total_tables, res.tables.len());
        let sum_rows: usize = res.tables.iter().map(|t| t.rows.len()).sum();
        assert_eq!(res.total_rows, sum_rows);

        for table in &res.tables {
            let width = table.headers.len();
            assert_eq!(table.columns.len(), width);
            for row in &table.rows {
                assert_eq!(
                    row.len(),
                    width,
                    "every normalized row must have uniform width matching headers"
                );
            }
        }
    })
    .failure_dir("none")
    .check();
}

#[test]
fn tear_pbt_rank_paragraphs_repeated_running_headers_never_outrank_substantive_prose() {
    let spec_gen = gen::tuple((
        gen::usize_range(3..=20),
        gen::usize_range(0..=10),
        gen::constant_from([
            "2023",
            "健康づくりのための睡眠ガイド2023",
            "Sleep Guide 2023",
            "厚生労働省",
        ])
        .map(str::to_owned),
    ));

    tear_pbt::property(spec_gen, |_cx, (repeat_count, insert_pos, header)| {
        let mut docs: Vec<String> = vec![header.clone(); repeat_count];
        let pos = insert_pos.min(docs.len());
        let prose = format!(
            "{header} recommends adults get at least 6 hours of sleep and limit time in bed for older adults to under 8 hours for better health."
        );
        docs.insert(pos, prose.clone());

        let ranked1 = rank_paragraphs(&docs, &format!("{header} adults sleep 6 hours"));
        let ranked2 = rank_paragraphs(&docs, &format!("{header} adults sleep 6 hours"));

        assert_eq!(ranked1, ranked2, "BM25 ranking must be deterministic");
        assert_eq!(
            ranked1.len(),
            docs.len(),
            "rank_paragraphs must preserve paragraph count without dropping items"
        );
        assert_eq!(
            ranked1[0].index, pos,
            "substantive prose must outrank repeated running header '{header}' ({repeat_count}x)"
        );
        assert_eq!(ranked1[0].text, prose);
    })
    .failure_dir("none")
    .check();
}

#[test]
fn tear_pbt_query_filter_downweights_key_references_and_japanese_bibliography() {
    let heading_gen = gen::constant_from([
        "## Key References",
        "## Selected References",
        "## Additional References",
        "## 参考文献",
        "## 引用文献",
    ]);

    tear_pbt::property(heading_gen, |_cx, bib_heading| {
        let md = format!(
            "# Melatonin Overview\n\n\
             ## How Melatonin Works\n\n\
             Melatonin is a hormone that regulates the circadian rhythm and sleep-wake cycle in humans when darkness occurs.\n\n\
             {bib_heading}\n\n\
             Smith J et al. Melatonin circadian rhythm regulation and sleep outcomes. Sleep Med. June 12, 2023.\n"
        );
        let filtered = filter_markdown_by_query(&md, "melatonin circadian rhythm sleep");
        let main_pos = filtered
            .markdown
            .find("How Melatonin Works")
            .expect("main explanatory prose section must be selected");
        if let Some(bib_pos) = filtered.markdown.find(bib_heading) {
            assert!(
                main_pos < bib_pos,
                "main prose must precede boilerplate bibliography heading '{bib_heading}'"
            );
        }
    })
    .failure_dir("none")
    .check();
}
