//! Structured extraction of HTML tables (`<table>` with `colspan`/`rowspan`,
//! multi-row headers, nested tables), definition lists (`<dl>`), key-value
//! lists (`<ul>`/`<ol>`), and normalized tabular output (JSON / CSV / Markdown
//! Table) with Japanese number/currency/era-date type inference (#289).

use std::collections::HashMap;

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::sanitize;

const MAX_SPAN: usize = 128;

/// Origin kind of an extracted table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableKind {
    HtmlTable,
    DefinitionList,
    KeyValueList,
    PdfTable,
}

/// Inferred semantic type of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    String,
    Integer,
    Float,
    Currency,
    Percent,
    Date,
    Boolean,
}

/// Per-column metadata including inferred data type and optional unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    pub inferred_type: ColumnType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub non_empty_count: usize,
}

/// A single normalized table with headers, typed column metadata, raw string
/// rows, and typed JSON row objects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractedTable {
    pub index: usize,
    pub kind: TableKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_table_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_end: Option<usize>,
    pub headers: Vec<String>,
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<String>>,
    pub records: Vec<Map<String, Value>>,
}

/// Collection of extracted tables with summary counts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TableExtractionResult {
    pub tables: Vec<ExtractedTable>,
    pub total_tables: usize,
    pub total_rows: usize,
}

impl TableExtractionResult {
    pub fn from_tables(mut tables: Vec<ExtractedTable>) -> Self {
        for (i, table) in tables.iter_mut().enumerate() {
            table.index = i + 1;
        }
        let total_tables = tables.len();
        let total_rows = tables.iter().map(|t| t.rows.len()).sum();
        Self {
            tables,
            total_tables,
            total_rows,
        }
    }
}

/// Extract normalized tables (`<table>`, `<dl>`, key-value `<ul>`/`<ol>`) from
/// raw HTML.
pub fn extract_tables_from_html(html: &str) -> Result<TableExtractionResult, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    Ok(extract_tables_from_dom(&dom))
}

/// Extract normalized tables from a parsed DOM.
pub fn extract_tables_from_dom(dom: &Dom) -> TableExtractionResult {
    let excluded = sanitize::Exclusions::new(dom);
    let mut tables = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut table_node_to_index: HashMap<NodeId, usize> = HashMap::new();

    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if !node.is_element() || sanitize::has_excluded_ancestor(dom, &excluded, id, dom.root) {
            continue;
        }
        match node.tag.as_ref() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let text = collapse_whitespace(&sanitize::visible_text(dom, &excluded, id));
                if !text.is_empty() {
                    current_heading = Some(text);
                }
            }
            "table" => {
                let parent_table_index = find_ancestor_table(dom, id)
                    .and_then(|anc| table_node_to_index.get(&anc).copied());
                let next_index = tables.len() + 1;
                if let Some(table) = extract_html_table(
                    dom,
                    &excluded,
                    id,
                    next_index,
                    current_heading.clone(),
                    parent_table_index,
                ) {
                    table_node_to_index.insert(id, table.index);
                    tables.push(table);
                }
            }
            "dl" => {
                // Skip `<dl>` inside a table cell to avoid duplicating table data.
                if find_ancestor_table(dom, id).is_some() {
                    continue;
                }
                let next_index = tables.len() + 1;
                if let Some(table) =
                    extract_definition_list(dom, &excluded, id, next_index, current_heading.clone())
                {
                    tables.push(table);
                }
            }
            "ul" | "ol" => {
                if find_ancestor_table(dom, id).is_some() || has_ancestor_tag(dom, id, "li") {
                    continue;
                }
                let next_index = tables.len() + 1;
                if let Some(table) =
                    extract_kv_list(dom, &excluded, id, next_index, current_heading.clone())
                {
                    tables.push(table);
                }
            }
            _ => {}
        }
    }

    TableExtractionResult::from_tables(tables)
}

fn find_ancestor_table(dom: &Dom, id: NodeId) -> Option<NodeId> {
    let mut cur = dom.parent(id);
    while let Some(a) = cur {
        if dom.node(a).tag == "table" {
            return Some(a);
        }
        cur = dom.parent(a);
    }
    None
}

fn has_ancestor_tag(dom: &Dom, id: NodeId, tag: &str) -> bool {
    let mut cur = dom.parent(id);
    while let Some(a) = cur {
        if dom.node(a).tag == tag {
            return true;
        }
        cur = dom.parent(a);
    }
    false
}

#[derive(Clone, Debug)]
struct GridCell {
    text: String,
    is_header: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowSection {
    Head,
    Body,
    Foot,
}

fn extract_html_table(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    table_id: NodeId,
    index: usize,
    heading: Option<String>,
    parent_table_index: Option<usize>,
) -> Option<ExtractedTable> {
    let caption = extract_table_caption(dom, excluded, table_id);

    // Collect direct rows in logical section order: thead -> tbody/direct tr -> tfoot.
    let mut head_rows: Vec<NodeId> = Vec::new();
    let mut body_rows: Vec<NodeId> = Vec::new();
    let mut foot_rows: Vec<NodeId> = Vec::new();

    for &child in dom.children(table_id) {
        if excluded.contains(child) || !dom.node(child).is_element() {
            continue;
        }
        match dom.node(child).tag.as_ref() {
            "thead" => collect_direct_tr_children(dom, excluded, child, &mut head_rows),
            "tbody" => collect_direct_tr_children(dom, excluded, child, &mut body_rows),
            "tfoot" => collect_direct_tr_children(dom, excluded, child, &mut foot_rows),
            "tr" => body_rows.push(child),
            _ => {}
        }
    }

    let ordered_rows: Vec<(RowSection, NodeId)> = head_rows
        .into_iter()
        .map(|r| (RowSection::Head, r))
        .chain(body_rows.into_iter().map(|r| (RowSection::Body, r)))
        .chain(foot_rows.into_iter().map(|r| (RowSection::Foot, r)))
        .collect();

    if ordered_rows.is_empty() {
        return None;
    }

    // Expand colspan & rowspan onto a 2D grid.
    let mut grid: Vec<Vec<Option<GridCell>>> = Vec::new();
    let mut row_sections: Vec<RowSection> = Vec::new();

    for (row_idx, (section, tr_id)) in ordered_rows.iter().enumerate() {
        while grid.len() <= row_idx {
            grid.push(Vec::new());
            row_sections.push(*section);
        }
        row_sections[row_idx] = *section;

        let mut col_idx = 0usize;
        for &cell_id in dom.children(*tr_id) {
            if excluded.contains(cell_id) || !dom.node(cell_id).is_element() {
                continue;
            }
            let tag = dom.node(cell_id).tag.as_ref();
            if tag != "td" && tag != "th" {
                continue;
            }
            let is_header = tag == "th" || *section == RowSection::Head;
            let colspan = parse_span(dom.attr(cell_id, "colspan"), 1);
            let rowspan = parse_rowspan(dom.attr(cell_id, "rowspan"), ordered_rows.len() - row_idx);
            let text = cell_text_without_nested_tables(dom, excluded, cell_id);

            // Advance past occupied slots from previous rowspans.
            while col_idx < grid[row_idx].len() && grid[row_idx][col_idx].is_some() {
                col_idx += 1;
            }

            let entry = GridCell { text, is_header };
            for r_off in 0..rowspan {
                let target_r = row_idx + r_off;
                while grid.len() <= target_r {
                    grid.push(Vec::new());
                    row_sections.push(*section);
                }
                let needed_cols = col_idx + colspan;
                if grid[target_r].len() < needed_cols {
                    grid[target_r].resize(needed_cols, None);
                }
                for c_off in 0..colspan {
                    if grid[target_r][col_idx + c_off].is_none() {
                        grid[target_r][col_idx + c_off] = Some(entry.clone());
                    }
                }
            }
            col_idx += colspan;
        }
    }

    let num_cols = grid.iter().map(Vec::len).max().unwrap_or(0);
    if num_cols == 0 {
        return None;
    }

    // Pad all rows to `num_cols` and drop completely empty rows.
    let mut normalized_grid: Vec<(RowSection, Vec<GridCell>)> = Vec::new();
    for (section, mut row) in row_sections.into_iter().zip(grid) {
        row.resize(num_cols, None);
        let cells: Vec<GridCell> = row
            .into_iter()
            .map(|c| {
                c.unwrap_or(GridCell {
                    text: String::new(),
                    is_header: false,
                })
            })
            .collect();
        if cells.iter().any(|c| !c.text.is_empty()) {
            normalized_grid.push((section, cells));
        }
    }

    if normalized_grid.is_empty() {
        return None;
    }
    // Skip single-cell layout wrappers.
    if num_cols == 1 && normalized_grid.len() <= 1 {
        return None;
    }

    // Determine header row count:
    // 1. All rows from `<thead>`.
    // 2. Otherwise, leading rows where a majority of non-empty cells are `<th>`.
    let thead_count = normalized_grid
        .iter()
        .take_while(|(sec, _)| *sec == RowSection::Head)
        .count();

    let header_row_count = if thead_count > 0 && thead_count < normalized_grid.len() {
        thead_count
    } else if thead_count == normalized_grid.len() {
        // Table only had `<thead>` rows; treat first row as header if >=2 rows.
        usize::from(normalized_grid.len() >= 2)
    } else {
        let leading_th = normalized_grid
            .iter()
            .take_while(|(_, cells)| {
                let non_empty = cells.iter().filter(|c| !c.text.is_empty()).count();
                let th_non_empty = cells
                    .iter()
                    .filter(|c| c.is_header && !c.text.is_empty())
                    .count();
                non_empty > 0 && th_non_empty * 2 >= non_empty
            })
            .count();
        if leading_th > 0 && leading_th < normalized_grid.len() {
            leading_th
        } else if leading_th == normalized_grid.len() && normalized_grid.len() >= 2 {
            1
        } else {
            0
        }
    };

    let (raw_headers, data_rows): (Vec<String>, Vec<Vec<String>>) = if header_row_count > 0 {
        let headers = merge_multi_row_headers(
            &normalized_grid[..header_row_count]
                .iter()
                .map(|(_, cells)| cells.iter().map(|c| c.text.as_str()).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            num_cols,
        );
        let rows = normalized_grid[header_row_count..]
            .iter()
            .map(|(_, cells)| cells.iter().map(|c| c.text.clone()).collect())
            .collect();
        (headers, rows)
    } else {
        let all_rows: Vec<Vec<String>> = normalized_grid
            .into_iter()
            .map(|(_, cells)| cells.into_iter().map(|c| c.text).collect())
            .collect();
        split_inferred_headers(all_rows, num_cols)
    };

    if data_rows.is_empty() && raw_headers.iter().all(|h| h.is_empty()) {
        return None;
    }

    Some(build_extracted_table(
        index,
        TableKind::HtmlTable,
        heading,
        caption,
        parent_table_index,
        None,
        None,
        raw_headers,
        data_rows,
    ))
}

fn collect_direct_tr_children(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    container_id: NodeId,
    out: &mut Vec<NodeId>,
) {
    for &child in dom.children(container_id) {
        if !excluded.contains(child) && dom.node(child).is_element() && dom.node(child).tag == "tr"
        {
            out.push(child);
        }
    }
}

fn parse_span(attr: Option<&str>, default: usize) -> usize {
    attr.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
        .min(MAX_SPAN)
}

fn parse_rowspan(attr: Option<&str>, remaining_rows: usize) -> usize {
    match attr.and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(0) => remaining_rows.clamp(1, MAX_SPAN),
        Some(n) => n.min(MAX_SPAN),
        None => 1,
    }
}

fn extract_table_caption(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    table_id: NodeId,
) -> Option<String> {
    for &child in dom.children(table_id) {
        if !excluded.contains(child)
            && dom.node(child).is_element()
            && dom.node(child).tag == "caption"
        {
            let text = collapse_whitespace(&sanitize::visible_text(dom, excluded, child));
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    if let Some(parent) = dom.parent(table_id) {
        if dom.node(parent).tag == "figure" {
            for &sibling in dom.children(parent) {
                if !excluded.contains(sibling)
                    && dom.node(sibling).is_element()
                    && dom.node(sibling).tag == "figcaption"
                {
                    let text = collapse_whitespace(&sanitize::visible_text(dom, excluded, sibling));
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

/// Collect visible text inside a table cell while skipping any nested `<table>`
/// subtrees (which are extracted as separate tables).
fn cell_text_without_nested_tables(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    cell_id: NodeId,
) -> String {
    let mut out = String::new();
    collect_cell_text_rec(dom, excluded, cell_id, cell_id, &mut out);
    collapse_whitespace(&out)
}

fn collect_cell_text_rec(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    node_id: NodeId,
    root_cell: NodeId,
    out: &mut String,
) {
    if node_id != root_cell && excluded.contains(node_id) {
        return;
    }
    let node = dom.node(node_id);
    if node_id != root_cell && node.is_element() && node.tag == "table" {
        return;
    }
    match node.kind {
        NodeKind::Text => {
            out.push_str(&node.data);
        }
        NodeKind::Element => {
            if node.tag == "br" {
                out.push(' ');
                return;
            }
            let is_block = matches!(node.tag.as_ref(), "p" | "div" | "li" | "dt" | "dd");
            if is_block && !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            for &child in dom.children(node_id) {
                collect_cell_text_rec(dom, excluded, child, root_cell, out);
            }
            if is_block && !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        }
        _ => {}
    }
}

fn extract_definition_list(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    dl_id: NodeId,
    index: usize,
    heading: Option<String>,
) -> Option<ExtractedTable> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut current_dt: Option<String> = None;
    let mut current_dds: Vec<String> = Vec::new();

    let flush = |dt: &mut Option<String>, dds: &mut Vec<String>, out: &mut Vec<Vec<String>>| {
        if let Some(term) = dt.take() {
            let desc = dds.join("; ");
            dds.clear();
            if !term.is_empty() || !desc.is_empty() {
                out.push(vec![term, desc]);
            }
        }
    };

    // Handle both direct `<dt>`/`<dd>` and HTML5 `<div>`-wrapped `<dt>`/`<dd>` groups.
    let mut items: Vec<NodeId> = Vec::new();
    for &child in dom.children(dl_id) {
        if excluded.contains(child) || !dom.node(child).is_element() {
            continue;
        }
        match dom.node(child).tag.as_ref() {
            "dt" | "dd" => items.push(child),
            "div" => {
                for &grand in dom.children(child) {
                    if !excluded.contains(grand)
                        && dom.node(grand).is_element()
                        && matches!(dom.node(grand).tag.as_ref(), "dt" | "dd")
                    {
                        items.push(grand);
                    }
                }
            }
            _ => {}
        }
    }

    for item in items {
        let text = collapse_whitespace(&sanitize::visible_text(dom, excluded, item));
        match dom.node(item).tag.as_ref() {
            "dt" => {
                flush(&mut current_dt, &mut current_dds, &mut rows);
                current_dt = Some(text);
            }
            "dd" if !text.is_empty() => {
                current_dds.push(text);
            }
            _ => {}
        }
    }
    flush(&mut current_dt, &mut current_dds, &mut rows);

    if rows.is_empty() {
        return None;
    }

    Some(build_extracted_table(
        index,
        TableKind::DefinitionList,
        heading,
        None,
        None,
        None,
        None,
        vec!["key".to_owned(), "value".to_owned()],
        rows,
    ))
}

fn extract_kv_list(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    list_id: NodeId,
    index: usize,
    heading: Option<String>,
) -> Option<ExtractedTable> {
    let mut li_texts = Vec::new();
    for &child in dom.children(list_id) {
        if excluded.contains(child) || !dom.node(child).is_element() || dom.node(child).tag != "li"
        {
            continue;
        }
        // Skip lists containing nested lists or tables.
        let has_nested_structure = dom.descendants_or_self(child).into_iter().any(|desc| {
            desc != child
                && dom.node(desc).is_element()
                && matches!(dom.node(desc).tag.as_ref(), "ul" | "ol" | "table" | "dl")
        });
        if has_nested_structure {
            return None;
        }
        let text = collapse_whitespace(&sanitize::visible_text(dom, excluded, child));
        if !text.is_empty() {
            li_texts.push(text);
        }
    }

    if li_texts.len() < 3 {
        return None;
    }

    let mut pairs: Vec<Vec<String>> = Vec::new();
    for item in &li_texts {
        if let Some((k, v)) = split_kv_pair(item) {
            pairs.push(vec![k, v]);
        }
    }

    // Require at least 70% of list items (and >= 3) to match key: value structure.
    if pairs.len() < 3 || pairs.len() * 10 < li_texts.len() * 7 {
        return None;
    }

    Some(build_extracted_table(
        index,
        TableKind::KeyValueList,
        heading,
        None,
        None,
        None,
        None,
        vec!["key".to_owned(), "value".to_owned()],
        pairs,
    ))
}

fn split_kv_pair(text: &str) -> Option<(String, String)> {
    // Find first full-width `：` or half-width `:` not part of `http://` or `https://`.
    for (byte_idx, ch) in text.char_indices() {
        if ch == '：' || ch == ':' {
            if ch == ':' && text[byte_idx..].starts_with("://") {
                continue;
            }
            let key = text[..byte_idx].trim();
            let val = text[byte_idx + ch.len_utf8()..].trim();
            let key_chars = key.chars().count();
            if (1..=40).contains(&key_chars) && !val.is_empty() {
                return Some((key.to_owned(), val.to_owned()));
            }
            return None;
        }
    }
    None
}

/// Merge multi-row header cells vertically, deduplicating identical spans.
pub(crate) fn merge_multi_row_headers(header_rows: &[Vec<&str>], num_cols: usize) -> Vec<String> {
    let mut merged = Vec::with_capacity(num_cols);
    for col in 0..num_cols {
        let mut parts: Vec<&str> = Vec::new();
        for row in header_rows {
            let cell = row.get(col).copied().unwrap_or("").trim();
            if cell.is_empty() {
                continue;
            }
            if parts.last().copied() != Some(cell) {
                parts.push(cell);
            }
        }
        merged.push(parts.join(" / "));
    }
    merged
}

/// Heuristic header detection for tables without `<thead>`/`<th>` (also used
/// for PDF tables).
pub(crate) fn split_inferred_headers(
    mut rows: Vec<Vec<String>>,
    num_cols: usize,
) -> (Vec<String>, Vec<Vec<String>>) {
    if rows.len() >= 2 {
        let first = &rows[0];
        let first_all_string_like = first.iter().all(|cell| {
            let trimmed = cell.trim();
            trimmed.is_empty()
                || matches!(
                    infer_cell_type(trimmed).map(|(t, _)| t),
                    None | Some(ColumnType::String)
                )
        });
        let first_non_empty = first.iter().filter(|c| !c.trim().is_empty()).count();
        let body_has_typed = rows[1..].iter().any(|r| {
            r.iter().any(|cell| {
                matches!(
                    infer_cell_type(cell).map(|(t, _)| t),
                    Some(
                        ColumnType::Integer
                            | ColumnType::Float
                            | ColumnType::Currency
                            | ColumnType::Percent
                            | ColumnType::Date
                            | ColumnType::Boolean
                    )
                )
            })
        });
        if first_all_string_like && first_non_empty * 2 >= num_cols && body_has_typed {
            let headers = rows.remove(0);
            return (headers, rows);
        }
    }
    let generated = (1..=num_cols).map(|i| format!("col_{i}")).collect();
    (generated, rows)
}

/// Build an [`ExtractedTable`] with deduplicated header names, inferred column
/// metadata, and typed JSON row objects.
#[allow(clippy::too_many_arguments)]
pub fn build_extracted_table(
    index: usize,
    kind: TableKind,
    heading: Option<String>,
    caption: Option<String>,
    parent_table_index: Option<usize>,
    page: Option<usize>,
    page_end: Option<usize>,
    raw_headers: Vec<String>,
    mut rows: Vec<Vec<String>>,
) -> ExtractedTable {
    let num_cols = raw_headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));

    let headers = normalize_header_names(raw_headers, num_cols);
    for row in &mut rows {
        row.resize(num_cols, String::new());
    }

    let columns: Vec<ColumnMeta> = (0..num_cols)
        .map(|col_idx| {
            let col_values: Vec<&str> = rows
                .iter()
                .map(|r| r.get(col_idx).map(String::as_str).unwrap_or(""))
                .collect();
            infer_column_meta(&headers[col_idx], &col_values)
        })
        .collect();

    let records: Vec<Map<String, Value>> = rows
        .iter()
        .map(|row| {
            let mut obj = Map::with_capacity(num_cols);
            for (col_idx, header) in headers.iter().enumerate() {
                let raw_cell = row.get(col_idx).map(String::as_str).unwrap_or("").trim();
                let val = cell_to_json_value(raw_cell, columns[col_idx].inferred_type);
                obj.insert(header.clone(), val);
            }
            obj
        })
        .collect();

    ExtractedTable {
        index,
        kind,
        heading,
        caption,
        parent_table_index,
        page,
        page_end,
        headers,
        columns,
        rows,
        records,
    }
}

fn normalize_header_names(raw: Vec<String>, num_cols: usize) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(num_cols);
    for col in 0..num_cols {
        let base = raw
            .get(col)
            .map(|s| collapse_whitespace(s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("col_{}", col + 1));
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            out.push(base);
        } else {
            out.push(format!("{base}_{}", *count));
        }
    }
    out
}

fn cell_to_json_value(raw: &str, col_type: ColumnType) -> Value {
    if raw.is_empty() {
        return Value::Null;
    }
    match col_type {
        ColumnType::Integer => parse_jp_i64(raw)
            .map(|n| Value::Number(Number::from(n)))
            .unwrap_or_else(|| Value::String(raw.to_owned())),
        ColumnType::Float => parse_jp_f64(raw)
            .and_then(Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(raw.to_owned())),
        ColumnType::Boolean => parse_bool_cell(raw)
            .map(Value::Bool)
            .unwrap_or_else(|| Value::String(raw.to_owned())),
        ColumnType::Currency | ColumnType::Percent | ColumnType::Date | ColumnType::String => {
            Value::String(raw.to_owned())
        }
    }
}

/// Normalize Japanese full-width digits, punctuation, and sign markers into
/// ASCII equivalents for deterministic numeric/date/currency parsing.
pub fn normalize_jp_ascii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '０'..='９' => out.push(char::from(b'0' + (ch as u32 - '０' as u32) as u8)),
            'Ａ'..='Ｚ' => out.push(char::from(b'A' + (ch as u32 - 'Ａ' as u32) as u8)),
            'ａ'..='ｚ' => out.push(char::from(b'a' + (ch as u32 - 'ａ' as u32) as u8)),
            '．' => out.push('.'),
            '，' => out.push(','),
            '－' | '−' | '―' | '‐' => out.push('-'),
            '＋' => out.push('+'),
            '％' => out.push('%'),
            '￥' => out.push('¥'),
            '（' => out.push('('),
            '）' => out.push(')'),
            '：' => out.push(':'),
            '／' => out.push('/'),
            '　' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn parse_jp_i64(raw: &str) -> Option<i64> {
    let norm = normalize_jp_ascii(raw);
    let s = norm.trim();
    let (neg, rest) = strip_sign_prefix(s);
    let compact = rest.replace(',', "");
    if compact.is_empty() || !compact.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let val: i64 = compact.parse().ok()?;
    Some(if neg { -val } else { val })
}

fn parse_jp_f64(raw: &str) -> Option<f64> {
    let norm = normalize_jp_ascii(raw);
    let s = norm.trim();
    let (neg, rest) = strip_sign_prefix(s);
    let compact = rest.replace(',', "");
    if compact.is_empty() {
        return None;
    }
    let dot_count = compact.chars().filter(|&c| c == '.').count();
    if dot_count > 1 {
        return None;
    }
    if !compact.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    if !compact.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let val: f64 = compact.parse().ok()?;
    if !val.is_finite() {
        return None;
    }
    Some(if neg { -val } else { val })
}

fn strip_sign_prefix(s: &str) -> (bool, &str) {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix('-') {
        (true, rest.trim_start())
    } else if let Some(rest) = trimmed.strip_prefix('▲') {
        (true, rest.trim_start())
    } else if let Some(rest) = trimmed.strip_prefix('△') {
        (true, rest.trim_start())
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (false, rest.trim_start())
    } else {
        (false, trimmed)
    }
}

fn parse_bool_cell(raw: &str) -> Option<bool> {
    let norm = normalize_jp_ascii(raw).trim().to_ascii_lowercase();
    match norm.as_str() {
        "true" | "yes" | "○" | "◯" | "〇" | "あり" | "有" | "対応" => Some(true),
        "false" | "no" | "×" | "✕" | "✗" | "なし" | "無" | "非対応" => Some(false),
        _ => None,
    }
}

/// Infer the semantic type (and optional unit) of a single cell value.
pub fn infer_cell_type(raw: &str) -> Option<(ColumnType, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "-" | "—" | "–" | "N/A" | "n/a" | "―" | "－")
    {
        return None;
    }

    if parse_bool_cell(trimmed).is_some() {
        return Some((ColumnType::Boolean, None));
    }

    let norm = normalize_jp_ascii(trimmed);
    let s = norm.trim();

    // Percent: e.g., `12.5%`, `▲3.2％`, `+0.5%`
    if let Some(num_part) = s.strip_suffix('%') {
        if parse_jp_f64(num_part).is_some() {
            return Some((ColumnType::Percent, Some("%".to_owned())));
        }
    }

    // Currency with prefix or suffix (JPY, USD, EUR, GBP, 円/千円/万円/百万円/億円/兆円)
    if let Some(unit) = detect_currency(s) {
        return Some((ColumnType::Currency, Some(unit)));
    }

    // Dates (ISO, slash/dot YYYY/MM/DD, Japanese YYYY年M月D日, Era 令和/平成/昭和/大正/明治)
    if is_date_like(s) {
        return Some((ColumnType::Date, None));
    }

    // Pure integer / float
    if parse_jp_i64(s).is_some() {
        return Some((ColumnType::Integer, None));
    }
    if parse_jp_f64(s).is_some() {
        return Some((ColumnType::Float, None));
    }

    Some((ColumnType::String, None))
}

fn detect_currency(s: &str) -> Option<String> {
    const PREFIXES: &[(&str, &str)] = &[
        ("JPY", "JPY"),
        ("USD", "USD"),
        ("EUR", "EUR"),
        ("GBP", "GBP"),
        ("¥", "JPY"),
        ("$", "USD"),
        ("€", "EUR"),
        ("£", "GBP"),
    ];
    const SUFFIXES: &[(&str, &str)] = &[
        ("百万円", "百万円"),
        ("千円", "千円"),
        ("万円", "万円"),
        ("億円", "億円"),
        ("兆円", "兆円"),
        ("円", "円"),
        ("JPY", "JPY"),
        ("USD", "USD"),
        ("EUR", "EUR"),
        ("GBP", "GBP"),
    ];

    let (_, unsigned) = strip_sign_prefix(s);
    for &(prefix, unit) in PREFIXES {
        if let Some(rest) = unsigned.strip_prefix(prefix) {
            let candidate = rest.trim();
            if parse_jp_f64(candidate).is_some() {
                return Some(unit.to_owned());
            }
        }
    }
    for &(suffix, unit) in SUFFIXES {
        if let Some(rest) = unsigned.strip_suffix(suffix) {
            let candidate = rest.trim();
            // Handle combined `¥12,000円` or `12,000円`
            let candidate = candidate.strip_prefix('¥').unwrap_or(candidate).trim();
            if parse_jp_f64(candidate).is_some() {
                return Some(unit.to_owned());
            }
        }
    }
    None
}

fn is_date_like(s: &str) -> bool {
    // 1. Japanese era dates: 令和6年4月1日, 令和元年5月1日, 平成30年, etc.
    for era in ["令和", "平成", "昭和", "大正", "明治"] {
        if let Some(rest) = s.strip_prefix(era) {
            if let Some(after_year) = rest.strip_prefix("元年").or_else(|| {
                let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if (1..=2).contains(&digits_len) {
                    rest[digits_len..].strip_prefix('年')
                } else {
                    None
                }
            }) {
                if after_year.is_empty() {
                    return true;
                }
                return is_jp_month_day_suffix(after_year);
            }
        }
    }

    // 2. Short era dates: R6.4.1, H31/3/31, S64-1-7
    if let Some(first) = s.chars().next() {
        if matches!(first, 'R' | 'H' | 'S' | 'T' | 'M') && s.len() >= 4 {
            let rest = &s[1..];
            let sep = if rest.contains('.') {
                '.'
            } else if rest.contains('/') {
                '/'
            } else if rest.contains('-') {
                '-'
            } else {
                '\0'
            };
            if sep != '\0' {
                let parts: Vec<&str> = rest.split(sep).collect();
                if (2..=3).contains(&parts.len())
                    && parts.iter().all(|p| {
                        (1..=2).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit())
                    })
                {
                    return true;
                }
            }
        }
    }

    // 3. Japanese Gregorian dates: 2026年12月11日, 2026年3月
    if let Some(y_pos) = s.find('年') {
        let year = &s[..y_pos];
        if year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()) {
            let after_year = &s[y_pos + '年'.len_utf8()..];
            if after_year.is_empty() || is_jp_month_day_suffix(after_year) {
                return true;
            }
        }
    }

    // 4. ISO / slash / dot dates: YYYY-MM-DD, YYYY/MM/DD, YYYY.MM.DD, YYYY-MM
    for sep in ['-', '/', '.'] {
        let parts: Vec<&str> = s.split(sep).collect();
        if parts.len() == 3
            && parts[0].len() == 4
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && (1..=2).contains(&parts[1].len())
            && parts[1].chars().all(|c| c.is_ascii_digit())
            && (1..=2).contains(&parts[2].len())
            && parts[2].chars().all(|c| c.is_ascii_digit())
        {
            let m: u32 = parts[1].parse().unwrap_or(0);
            let d: u32 = parts[2].parse().unwrap_or(0);
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                return true;
            }
        } else if parts.len() == 2
            && parts[0].len() == 4
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && parts[1].len() == 2
            && parts[1].chars().all(|c| c.is_ascii_digit())
        {
            let m: u32 = parts[1].parse().unwrap_or(0);
            if (1..=12).contains(&m) {
                return true;
            }
        }
    }

    false
}

fn is_jp_month_day_suffix(s: &str) -> bool {
    let Some(m_pos) = s.find('月') else {
        return false;
    };
    let month = &s[..m_pos];
    if !(1..=2).contains(&month.len()) || !month.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let m: u32 = month.parse().unwrap_or(0);
    if !(1..=12).contains(&m) {
        return false;
    }
    let rest = &s[m_pos + '月'.len_utf8()..];
    if rest.is_empty() {
        return true;
    }
    if let Some(day) = rest.strip_suffix('日') {
        if (1..=2).contains(&day.len()) && day.chars().all(|c| c.is_ascii_digit()) {
            let d: u32 = day.parse().unwrap_or(0);
            return (1..=31).contains(&d);
        }
    }
    false
}

fn extract_unit_from_header(header: &str) -> Option<String> {
    let norm = normalize_jp_ascii(header);
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let (Some(start), Some(end)) = (norm.rfind(open), norm.rfind(close)) {
            if start < end {
                let inner = norm[start + 1..end].trim();
                let chars = inner.chars().count();
                if (1..=16).contains(&chars) && !inner.contains(' ') {
                    return Some(inner.to_owned());
                }
            }
        }
    }
    None
}

/// Infer [`ColumnMeta`] across all values in a column.
pub fn infer_column_meta(header: &str, values: &[&str]) -> ColumnMeta {
    let mut non_empty_count = 0usize;
    let mut counts: HashMap<ColumnType, usize> = HashMap::new();
    let mut unit_counts: HashMap<String, usize> = HashMap::new();

    for &val in values {
        if !val.trim().is_empty() {
            non_empty_count += 1;
        }
        if let Some((ty, unit)) = infer_cell_type(val) {
            *counts.entry(ty).or_insert(0) += 1;
            if let Some(u) = unit {
                *unit_counts.entry(u).or_insert(0) += 1;
            }
        }
    }

    let typed_total: usize = counts.values().sum();
    let inferred_type = if typed_total == 0 {
        ColumnType::String
    } else {
        let int_c = counts.get(&ColumnType::Integer).copied().unwrap_or(0);
        let float_c = counts.get(&ColumnType::Float).copied().unwrap_or(0);
        let numeric_c = int_c + float_c;
        if numeric_c * 10 >= typed_total * 8 {
            if float_c > 0 {
                ColumnType::Float
            } else {
                ColumnType::Integer
            }
        } else {
            let best = counts
                .iter()
                .filter(|(k, _)| **k != ColumnType::String)
                .max_by_key(|(_, v)| *v);
            match best {
                Some((&ty, &cnt)) if cnt * 10 >= typed_total * 8 => ty,
                _ => ColumnType::String,
            }
        }
    };

    let cell_unit = unit_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(u, _)| u);
    let unit = cell_unit.or_else(|| extract_unit_from_header(header));

    ColumnMeta {
        name: header.to_owned(),
        inferred_type,
        unit,
        non_empty_count,
    }
}

/// Render extracted tables as clean GFM Markdown tables with optional headings
/// and captions.
pub fn render_tables_markdown(tables: &[ExtractedTable]) -> String {
    if tables.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::with_capacity(tables.len());
    for table in tables {
        let mut out = String::new();
        let title = table
            .caption
            .as_deref()
            .or(table.heading.as_deref())
            .unwrap_or("");
        if !title.is_empty() {
            if let Some(p) = table.page {
                if let Some(pe) = table.page_end.filter(|&e| e > p) {
                    out.push_str(&format!(
                        "### Table {} (p.{p}-{pe}): {title}\n\n",
                        table.index
                    ));
                } else {
                    out.push_str(&format!("### Table {} (p.{p}): {title}\n\n", table.index));
                }
            } else {
                out.push_str(&format!("### Table {}: {title}\n\n", table.index));
            }
        } else if tables.len() > 1 {
            out.push_str(&format!("### Table {}\n\n", table.index));
        }

        out.push('|');
        for h in &table.headers {
            out.push(' ');
            out.push_str(&escape_md_cell(h));
            out.push_str(" |");
        }
        out.push('\n');

        out.push('|');
        for _ in &table.headers {
            out.push_str(" --- |");
        }
        out.push('\n');

        for row in &table.rows {
            out.push('|');
            for cell in row {
                out.push(' ');
                out.push_str(&escape_md_cell(cell));
                out.push_str(" |");
            }
            out.push('\n');
        }
        blocks.push(out.trim_end().to_owned());
    }
    blocks.join("\n\n")
}

fn escape_md_cell(cell: &str) -> String {
    cell.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// Render extracted tables as RFC 4180 CSV. Multiple tables are separated by a
/// blank line.
pub fn render_tables_csv(tables: &[ExtractedTable]) -> String {
    if tables.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::with_capacity(tables.len());
    for table in tables {
        let mut lines = Vec::with_capacity(table.rows.len() + 1);
        lines.push(format_csv_row(&table.headers));
        for row in &table.rows {
            lines.push(format_csv_row(row));
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

fn format_csv_row(cells: &[String]) -> String {
    cells
        .iter()
        .map(|cell| {
            if cell.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", cell.replace('"', "\"\""))
            } else {
                cell.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Render extracted tables as JSON Lines (one JSON object per table).
pub fn render_tables_jsonl(tables: &[ExtractedTable]) -> String {
    tables
        .iter()
        .filter_map(|t| serde_json::to_string(t).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render extracted tables as clean semantic HTML `<table>` elements.
pub fn render_tables_html(tables: &[ExtractedTable]) -> String {
    let mut out = String::new();
    for table in tables {
        out.push_str("<table>");
        if let Some(cap) = table.caption.as_deref().or(table.heading.as_deref()) {
            out.push_str(&format!("<caption>{}</caption>", escape_html_text(cap)));
        }
        out.push_str("<thead><tr>");
        for h in &table.headers {
            out.push_str(&format!("<th>{}</th>", escape_html_text(h)));
        }
        out.push_str("</tr></thead><tbody>");
        for row in &table.rows {
            out.push_str("<tr>");
            for cell in row {
                out.push_str(&format!("<td>{}</td>", escape_html_text(cell)));
            }
            out.push_str("</tr>");
        }
        out.push_str("</tbody></table>");
    }
    out
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(crate) fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_table_expands_colspan_rowspan_and_multi_row_headers() {
        let html = r#"
        <html><body><main>
          <h2>料金プラン比較</h2>
          <table>
            <caption>2026年度プラン一覧</caption>
            <thead>
              <tr>
                <th rowspan="2">プラン</th>
                <th colspan="2">料金（円）</th>
              </tr>
              <tr>
                <th>月額</th>
                <th>年額</th>
              </tr>
            </thead>
            <tbody>
              <tr>
                <td rowspan="2">Standard</td>
                <td>¥1,980</td>
                <td>¥19,800</td>
              </tr>
              <tr>
                <td>¥2,480</td>
                <td>¥24,800</td>
              </tr>
            </tbody>
          </table>
        </main></body></html>
        "#;

        let result = extract_tables_from_html(html).expect("extract tables");
        assert_eq!(result.total_tables, 1);
        assert_eq!(result.total_rows, 2);
        let t = &result.tables[0];
        assert_eq!(t.kind, TableKind::HtmlTable);
        assert_eq!(t.heading.as_deref(), Some("料金プラン比較"));
        assert_eq!(t.caption.as_deref(), Some("2026年度プラン一覧"));
        assert_eq!(
            t.headers,
            vec!["プラン", "料金（円） / 月額", "料金（円） / 年額"]
        );
        assert_eq!(t.rows[0], vec!["Standard", "¥1,980", "¥19,800"]);
        assert_eq!(t.rows[1], vec!["Standard", "¥2,480", "¥24,800"]);
        assert_eq!(t.columns[1].inferred_type, ColumnType::Currency);
        assert_eq!(t.columns[1].unit.as_deref(), Some("JPY"));

        let csv = render_tables_csv(&result.tables);
        assert!(csv.contains("プラン,料金（円） / 月額,料金（円） / 年額"));
        assert!(csv.contains("\"¥1,980\""));

        let md = render_tables_markdown(&result.tables);
        assert!(md.contains("### Table 1: 2026年度プラン一覧"));
        assert!(md.contains("| プラン | 料金（円） / 月額 | 料金（円） / 年額 |"));
    }

    #[test]
    fn nested_table_is_extracted_separately_without_polluting_parent_cell() {
        let html = r#"
        <html><body>
          <table>
            <thead><tr><th>項目</th><th>詳細</th></tr></thead>
            <tbody>
              <tr>
                <td>プランA</td>
                <td>
                  基本情報
                  <table>
                    <thead><tr><th>機能</th><th>対応</th></tr></thead>
                    <tbody>
                      <tr><td>SSO</td><td>○</td></tr>
                      <tr><td>監査ログ</td><td>×</td></tr>
                    </tbody>
                  </table>
                </td>
              </tr>
            </tbody>
          </table>
        </body></html>
        "#;

        let result = extract_tables_from_html(html).expect("extract nested");
        assert_eq!(result.total_tables, 2);
        let parent = &result.tables[0];
        let child = &result.tables[1];
        assert_eq!(parent.parent_table_index, None);
        assert_eq!(parent.rows[0], vec!["プランA", "基本情報"]);
        assert_eq!(child.parent_table_index, Some(1));
        assert_eq!(child.headers, vec!["機能", "対応"]);
        assert_eq!(child.columns[1].inferred_type, ColumnType::Boolean);
        assert_eq!(child.records[0]["対応"], Value::Bool(true));
        assert_eq!(child.records[1]["対応"], Value::Bool(false));
    }

    #[test]
    fn definition_list_and_kv_list_are_extracted_as_structured_tables() {
        let html = r#"
        <html><body><main>
          <h2>製品仕様</h2>
          <dl>
            <dt>CPU</dt><dd>8コア</dd>
            <dt>メモリ</dt><dd>32GB</dd>
          </dl>
          <h3>基本情報</h3>
          <ul>
            <li>メーカー：テスト株式会社</li>
            <li>発売日：令和6年4月1日</li>
            <li>価格：￥１２，８００</li>
          </ul>
        </main></body></html>
        "#;

        let result = extract_tables_from_html(html).expect("extract lists");
        assert_eq!(result.total_tables, 2);
        assert_eq!(result.tables[0].kind, TableKind::DefinitionList);
        assert_eq!(result.tables[0].heading.as_deref(), Some("製品仕様"));
        assert_eq!(result.tables[0].rows[0], vec!["CPU", "8コア"]);

        assert_eq!(result.tables[1].kind, TableKind::KeyValueList);
        assert_eq!(result.tables[1].heading.as_deref(), Some("基本情報"));
        assert_eq!(result.tables[1].rows[1], vec!["発売日", "令和6年4月1日"]);
    }

    #[test]
    fn japanese_fullwidth_numbers_currency_percent_and_era_dates_are_inferred() {
        let html = r#"
        <html><body>
          <table>
            <thead>
              <tr>
                <th>決算期</th>
                <th>売上高（百万円）</th>
                <th>前年比</th>
                <th>従業員数</th>
                <th>開示日</th>
                <th>監査済</th>
              </tr>
            </thead>
            <tbody>
              <tr>
                <td>2024年度</td>
                <td>１２，５００百万円</td>
                <td>＋１２．５％</td>
                <td>１，２００</td>
                <td>令和6年5月15日</td>
                <td>○</td>
              </tr>
              <tr>
                <td>2025年度</td>
                <td>▲４５０百万円</td>
                <td>△３．２％</td>
                <td>１，３５０</td>
                <td>令和7年5月14日</td>
                <td>有</td>
              </tr>
            </tbody>
          </table>
        </body></html>
        "#;

        let result = extract_tables_from_html(html).expect("extract jp");
        assert_eq!(result.total_tables, 1);
        let t = &result.tables[0];
        assert_eq!(t.columns[1].inferred_type, ColumnType::Currency);
        assert_eq!(t.columns[1].unit.as_deref(), Some("百万円"));
        assert_eq!(t.columns[2].inferred_type, ColumnType::Percent);
        assert_eq!(t.columns[2].unit.as_deref(), Some("%"));
        assert_eq!(t.columns[3].inferred_type, ColumnType::Integer);
        assert_eq!(t.columns[4].inferred_type, ColumnType::Date);
        assert_eq!(t.columns[5].inferred_type, ColumnType::Boolean);

        // Typed JSON records convert full-width integers and booleans cleanly.
        assert_eq!(t.records[0]["従業員数"], Value::Number(Number::from(1200)));
        assert_eq!(t.records[1]["従業員数"], Value::Number(Number::from(1350)));
        assert_eq!(t.records[0]["監査済"], Value::Bool(true));
        assert_eq!(
            t.records[0]["開示日"],
            Value::String("令和6年5月15日".to_owned())
        );
    }
}
