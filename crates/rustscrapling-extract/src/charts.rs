//! Structured extraction of chart and canvas data (#290):
//!
//! 1. **CDP chart payloads**: parses `<script type="application/json" data-rustscrapling-charts="1">`
//!    injected by `rustscrapling-browser` after probing Chart.js, ECharts, Highcharts,
//!    Plotly, ApexCharts, and Vega-Lite instances directly via CDP.
//! 2. **Pure-Rust SVG chart parser**: extracts titles, descriptions, axes, legends,
//!    data attributes, bars (`<rect>`), lines (`<polyline>`/`<path>`), scatter points
//!    (`<circle>`), and pie slices from `<svg>` elements.
//! 3. **Raster chart fallback**: identifies unextractable `<canvas>` and chart-like
//!    `<img>` elements with surrounding heading, `<figcaption>`, `alt`, and bounds
//!    metadata so downstream VLMs can crop and inspect them at minimal cost.
//! 4. **Tabular renderers**: JSON, NDJSON (JSONL), RFC 4180 CSV, Markdown Table, and HTML.

use std::collections::{HashMap, HashSet};

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sanitize;

/// HTML attribute used by the browser pre-extract CDP chart probe to embed
/// extracted JS chart payloads directly into the captured DOM.
pub const CDP_CHARTS_SCRIPT_ATTR: &str = "data-rustscrapling-charts";

/// Origin library or extraction mechanism of a chart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartSource {
    ChartJs,
    Echarts,
    Highcharts,
    Plotly,
    ApexCharts,
    Vega,
    Svg,
    RasterFallback,
}

impl ChartSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChartJs => "chart_js",
            Self::Echarts => "echarts",
            Self::Highcharts => "highcharts",
            Self::Plotly => "plotly",
            Self::ApexCharts => "apex_charts",
            Self::Vega => "vega",
            Self::Svg => "svg",
            Self::RasterFallback => "raster_fallback",
        }
    }

    pub fn from_raw(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chartjs" | "chart.js" | "chart_js" => Self::ChartJs,
            "echarts" | "apache_echarts" => Self::Echarts,
            "highcharts" | "highstock" | "highmaps" => Self::Highcharts,
            "plotly" | "plotly.js" | "plotly_js" => Self::Plotly,
            "apexcharts" | "apex_charts" | "apex" => Self::ApexCharts,
            "vega" | "vega-lite" | "vega_lite" => Self::Vega,
            "svg" => Self::Svg,
            _ => Self::RasterFallback,
        }
    }
}

/// Visual chart type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartType {
    Bar,
    Line,
    Area,
    Pie,
    Doughnut,
    Scatter,
    Radar,
    Bubble,
    Heatmap,
    Mixed,
    Unknown,
}

impl ChartType {
    pub fn from_raw(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.contains("doughnut") || lower.contains("donut") {
            Self::Doughnut
        } else if lower.contains("pie") {
            Self::Pie
        } else if lower.contains("area") {
            Self::Area
        } else if lower.contains("bar") || lower.contains("column") || lower.contains("histogram") {
            Self::Bar
        } else if lower.contains("line") || lower.contains("spline") {
            Self::Line
        } else if lower.contains("scatter") {
            Self::Scatter
        } else if lower.contains("radar") || lower.contains("polar") {
            Self::Radar
        } else if lower.contains("bubble") {
            Self::Bubble
        } else if lower.contains("heat") {
            Self::Heatmap
        } else if lower.contains("mixed") || lower.contains("combo") {
            Self::Mixed
        } else {
            Self::Unknown
        }
    }
}

/// Bounding box in CSS pixels for cropping or visual reference.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Single labeled data point inside a series.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartPoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_value: Option<String>,
}

/// One data series within a chart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartSeries {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<Option<f64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_values: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<ChartPoint>,
}

/// Axis title, unit, and tick labels.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChartAxis {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

impl ChartAxis {
    pub fn has_axis_data(&self) -> bool {
        self.title.is_some() || self.unit.is_some() || !self.labels.is_empty()
    }
}

/// An unextractable raster chart (`<canvas>` without JS instance or chart-like `<img>`)
/// annotated with surrounding caption/heading/alt and bounding box for VLM fallback.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RasterChartFallback {
    pub index: usize,
    pub element: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<ChartBounds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

/// Normalized structured representation of one extracted chart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractedChart {
    pub index: usize,
    pub source: ChartSource,
    pub chart_type: ChartType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_axis: Option<ChartAxis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y_axis: Option<ChartAxis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub legend: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<ChartSeries>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<ChartBounds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Collection of extracted charts and optional raster fallbacks with summary counts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChartExtractionResult {
    pub charts: Vec<ExtractedChart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raster_fallbacks: Vec<RasterChartFallback>,
    pub total_charts: usize,
    pub total_series: usize,
    pub total_points: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total_raster_fallbacks: usize,
}

impl ChartExtractionResult {
    pub fn from_parts(
        mut charts: Vec<ExtractedChart>,
        mut raster_fallbacks: Vec<RasterChartFallback>,
    ) -> Self {
        for (idx, chart) in charts.iter_mut().enumerate() {
            chart.index = idx + 1;
        }
        for (idx, fb) in raster_fallbacks.iter_mut().enumerate() {
            fb.index = idx + 1;
        }
        let total_charts = charts.len();
        let total_series = charts.iter().map(|c| c.series.len()).sum();
        let total_points = charts
            .iter()
            .flat_map(|c| c.series.iter())
            .map(|s| s.values.len().max(s.points.len()))
            .sum();
        let total_raster_fallbacks = raster_fallbacks.len();
        Self {
            charts,
            raster_fallbacks,
            total_charts,
            total_series,
            total_points,
            total_raster_fallbacks,
        }
    }
}

/// Extract structured charts (CDP-embedded JS chart data + pure-Rust SVG parsing +
/// raster chart fallbacks) from raw HTML.
pub fn extract_charts_from_html(html: &str) -> Result<ChartExtractionResult, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    Ok(extract_charts_from_dom(&dom))
}

/// Extract structured charts from a parsed DOM.
pub fn extract_charts_from_dom(dom: &Dom) -> ChartExtractionResult {
    let excluded = sanitize::Exclusions::new(dom);
    let mut charts: Vec<ExtractedChart> = Vec::new();
    let mut raster_fallbacks: Vec<RasterChartFallback> = Vec::new();
    let mut cdp_selectors: HashSet<String> = HashSet::new();
    let mut cdp_sources: HashSet<ChartSource> = HashSet::new();
    let mut seen_fallback_keys: HashSet<String> = HashSet::new();

    // 1. Collect CDP-injected chart payloads from `<script data-rustscrapling-charts="1">`.
    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.is_element()
            && node.tag.eq_ignore_ascii_case("script")
            && dom.attr(id, CDP_CHARTS_SCRIPT_ATTR).is_some()
        {
            let raw = collect_raw_text(dom, id);
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                let (cdp_charts, cdp_fallbacks) = parse_cdp_charts_payload(&parsed);
                for ch in cdp_charts {
                    if let Some(sel) = &ch.selector {
                        cdp_selectors.insert(sel.to_ascii_lowercase());
                    }
                    cdp_sources.insert(ch.source);
                    charts.push(ch);
                }
                for fb in cdp_fallbacks {
                    let key = fallback_dedup_key(&fb);
                    if seen_fallback_keys.insert(key) {
                        raster_fallbacks.push(fb);
                    }
                }
            }
        }
    }

    // 2. Walk DOM in document order for SVG charts and DOM-level raster fallbacks.
    let mut current_heading: Option<String> = None;
    let mut canvas_ordinal = 0usize;
    let mut img_ordinal = 0usize;

    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if !node.is_element() || has_inert_ancestor(dom, id) {
            continue;
        }
        match node.tag.as_ref() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if sanitize::has_excluded_ancestor(dom, &excluded, id, dom.root) {
                    continue;
                }
                let text = collapse_whitespace(&sanitize::visible_text(dom, &excluded, id));
                if !text.is_empty() {
                    current_heading = Some(text);
                }
            }
            "svg" => {
                // Skip nested `<svg>` elements inside another `<svg>`.
                if has_ancestor_tag(dom, id, "svg") {
                    continue;
                }
                // Avoid duplicating Highcharts / Plotly / ApexCharts SVGs already extracted via CDP.
                if is_svg_already_captured_by_cdp(dom, id, &cdp_selectors, &cdp_sources) {
                    continue;
                }
                let caption = find_enclosing_figcaption(dom, &excluded, id);
                if let Some(chart) = extract_svg_chart(dom, id, current_heading.clone(), caption) {
                    charts.push(chart);
                }
            }
            "canvas" => {
                canvas_ordinal += 1;
                let selector = build_element_selector(dom, id, "canvas", canvas_ordinal);
                if cdp_selectors.contains(&selector.to_ascii_lowercase()) {
                    continue;
                }
                // Also skip if CDP captured a chart matching this canvas's `#id`.
                if let Some(el_id) = dom.attr(id, "id").filter(|s| !s.trim().is_empty()) {
                    let hash_id = format!("#{}", el_id.trim().to_ascii_lowercase());
                    if cdp_selectors.contains(&hash_id) {
                        continue;
                    }
                }
                let caption = find_enclosing_figcaption(dom, &excluded, id);
                let aria_label = attr_non_empty(dom, id, "aria-label");
                let title = attr_non_empty(dom, id, "title").or(aria_label);
                let bounds = parse_element_wh_bounds(dom, id);
                let fb = RasterChartFallback {
                    index: 0,
                    element: "canvas".to_owned(),
                    src: None,
                    alt: None,
                    title,
                    caption,
                    heading: current_heading.clone(),
                    bounds,
                    selector: Some(selector),
                };
                let key = fallback_dedup_key(&fb);
                if seen_fallback_keys.insert(key) {
                    raster_fallbacks.push(fb);
                }
            }
            "img" => {
                img_ordinal += 1;
                let caption = find_enclosing_figcaption(dom, &excluded, id);
                let alt = attr_non_empty(dom, id, "alt");
                let title = attr_non_empty(dom, id, "title");
                let src = attr_non_empty(dom, id, "src");
                let class_attr = dom.attr(id, "class").unwrap_or_default();
                let id_attr = dom.attr(id, "id").unwrap_or_default();
                if is_chart_like_image(
                    alt.as_deref(),
                    title.as_deref(),
                    caption.as_deref(),
                    src.as_deref(),
                    class_attr,
                    id_attr,
                ) {
                    let selector = build_element_selector(dom, id, "img", img_ordinal);
                    let bounds = parse_element_wh_bounds(dom, id);
                    let fb = RasterChartFallback {
                        index: 0,
                        element: "img".to_owned(),
                        src,
                        alt,
                        title,
                        caption,
                        heading: current_heading.clone(),
                        bounds,
                        selector: Some(selector),
                    };
                    let key = fallback_dedup_key(&fb);
                    if seen_fallback_keys.insert(key) {
                        raster_fallbacks.push(fb);
                    }
                }
            }
            _ => {}
        }
    }

    ChartExtractionResult::from_parts(charts, raster_fallbacks)
}

/// Parse a raw JSON payload produced by the CDP chart probe into normalized
/// [`ExtractedChart`] and [`RasterChartFallback`] lists.
pub fn parse_cdp_charts_payload(
    payload: &Value,
) -> (Vec<ExtractedChart>, Vec<RasterChartFallback>) {
    let mut charts = Vec::new();
    let mut fallbacks = Vec::new();

    if let Some(items) = payload.get("charts").and_then(Value::as_array) {
        for item in items {
            if let Some(chart) = normalize_cdp_chart(item) {
                charts.push(chart);
            }
        }
    }

    if let Some(items) = payload.get("raster_fallbacks").and_then(Value::as_array) {
        for item in items {
            if let Some(fb) = normalize_cdp_fallback(item) {
                fallbacks.push(fb);
            }
        }
    }

    (charts, fallbacks)
}

fn normalize_cdp_chart(raw: &Value) -> Option<ExtractedChart> {
    let obj = raw.as_object()?;
    let source = obj
        .get("source")
        .and_then(Value::as_str)
        .map(ChartSource::from_raw)
        .unwrap_or(ChartSource::RasterFallback);
    let chart_type = obj
        .get("chart_type")
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .map(ChartType::from_raw)
        .unwrap_or(ChartType::Unknown);

    let title = non_empty_json_str(obj.get("title"));
    let subtitle = non_empty_json_str(obj.get("subtitle"));
    let heading = non_empty_json_str(obj.get("heading"));
    let caption = non_empty_json_str(obj.get("caption"));
    let selector = non_empty_json_str(obj.get("selector"));
    let bounds = obj.get("bounds").and_then(parse_bounds_json);

    let mut labels = json_string_array(obj.get("labels"));
    let x_axis = parse_axis_json(obj.get("x_axis"));
    let y_axis = parse_axis_json(obj.get("y_axis"));
    if labels.is_empty() {
        if let Some(ax) = &x_axis {
            labels = ax.labels.clone();
        }
    }

    let mut series = Vec::new();
    if let Some(raw_series) = obj.get("series").and_then(Value::as_array) {
        for (idx, item) in raw_series.iter().enumerate() {
            if let Some(s) = normalize_cdp_series(item, idx, &labels) {
                series.push(s);
            }
        }
    }

    let mut legend = json_string_array(obj.get("legend"));
    if legend.is_empty() && !series.is_empty() {
        legend = series.iter().map(|s| s.name.clone()).collect();
    }

    // If labels are still empty, recover from the first series's point labels.
    if labels.is_empty() {
        if let Some(first) = series.first() {
            let from_pts: Vec<String> = first
                .points
                .iter()
                .filter_map(|p| p.label.clone())
                .collect();
            if !from_pts.is_empty() {
                labels = from_pts;
            }
        }
    }

    if series.is_empty() && labels.is_empty() && title.is_none() {
        return None;
    }

    let unit = non_empty_json_str(obj.get("unit"))
        .or_else(|| y_axis.as_ref().and_then(|a| a.unit.clone()))
        .or_else(|| {
            y_axis
                .as_ref()
                .and_then(|a| a.title.as_deref())
                .and_then(infer_unit_from_text)
        })
        .or_else(|| title.as_deref().and_then(infer_unit_from_text))
        .or_else(|| series.iter().find_map(|s| s.unit.clone()));

    Some(ExtractedChart {
        index: 0,
        source,
        chart_type,
        title,
        subtitle,
        heading,
        caption,
        unit,
        x_axis: x_axis.filter(ChartAxis::has_axis_data),
        y_axis: y_axis.filter(ChartAxis::has_axis_data),
        labels,
        legend,
        series,
        bounds,
        selector,
    })
}

fn normalize_cdp_series(raw: &Value, idx: usize, chart_labels: &[String]) -> Option<ChartSeries> {
    let obj = raw.as_object()?;
    let name = non_empty_json_str(obj.get("name"))
        .or_else(|| non_empty_json_str(obj.get("label")))
        .unwrap_or_else(|| format!("Series {}", idx + 1));

    let mut values: Vec<Option<f64>> = Vec::new();
    let mut raw_values: Vec<String> = Vec::new();
    let mut points: Vec<ChartPoint> = Vec::new();

    if let Some(arr) = obj
        .get("values")
        .or_else(|| obj.get("data"))
        .and_then(Value::as_array)
    {
        for (pt_idx, item) in arr.iter().enumerate() {
            let default_label = chart_labels.get(pt_idx).cloned();
            match item {
                Value::Null => {
                    values.push(None);
                    raw_values.push(String::new());
                    points.push(ChartPoint {
                        label: default_label,
                        value: None,
                        raw_value: None,
                    });
                }
                Value::Number(n) => {
                    let f = n.as_f64();
                    let raw_s = f.map(format_number).unwrap_or_else(|| n.to_string());
                    values.push(f);
                    raw_values.push(raw_s.clone());
                    points.push(ChartPoint {
                        label: default_label,
                        value: f,
                        raw_value: Some(raw_s),
                    });
                }
                Value::String(s) => {
                    let trimmed = collapse_whitespace(s);
                    let f = parse_numeric_value(&trimmed);
                    values.push(f);
                    raw_values.push(trimmed.clone());
                    points.push(ChartPoint {
                        label: default_label,
                        value: f,
                        raw_value: Some(trimmed),
                    });
                }
                Value::Array(pair) => {
                    // `[x, y]` tuple (ECharts / Highcharts / ApexCharts)
                    let lbl = pair
                        .first()
                        .and_then(json_scalar_to_string)
                        .or(default_label);
                    let val_node = pair.get(1).or_else(|| pair.first());
                    let (f, raw_s) = extract_numeric_pair(val_node);
                    values.push(f);
                    raw_values.push(raw_s.clone().unwrap_or_default());
                    points.push(ChartPoint {
                        label: lbl,
                        value: f,
                        raw_value: raw_s,
                    });
                }
                Value::Object(map) => {
                    // `{name/x/label, value/y}` object
                    let lbl = map
                        .get("label")
                        .or_else(|| map.get("name"))
                        .or_else(|| map.get("x"))
                        .and_then(json_scalar_to_string)
                        .or(default_label);
                    let val_node = map.get("value").or_else(|| map.get("y"));
                    let (f, raw_s) = extract_numeric_pair(val_node);
                    values.push(f);
                    raw_values.push(raw_s.clone().unwrap_or_default());
                    points.push(ChartPoint {
                        label: lbl,
                        value: f,
                        raw_value: raw_s,
                    });
                }
                Value::Bool(b) => {
                    let s = b.to_string();
                    values.push(None);
                    raw_values.push(s.clone());
                    points.push(ChartPoint {
                        label: default_label,
                        value: None,
                        raw_value: Some(s),
                    });
                }
            }
        }
    }

    if values.is_empty() && points.is_empty() {
        return None;
    }

    let unit = non_empty_json_str(obj.get("unit"))
        .or_else(|| infer_unit_from_text(&name))
        .or_else(|| raw_values.iter().find_map(|s| infer_unit_from_text(s)));

    Some(ChartSeries {
        name,
        unit,
        values,
        raw_values,
        points,
    })
}

fn normalize_cdp_fallback(raw: &Value) -> Option<RasterChartFallback> {
    let obj = raw.as_object()?;
    let element = non_empty_json_str(obj.get("element")).unwrap_or_else(|| "canvas".to_owned());
    Some(RasterChartFallback {
        index: 0,
        element,
        src: non_empty_json_str(obj.get("src")),
        alt: non_empty_json_str(obj.get("alt")),
        title: non_empty_json_str(obj.get("title")),
        caption: non_empty_json_str(obj.get("caption")),
        heading: non_empty_json_str(obj.get("heading")),
        bounds: obj.get("bounds").and_then(parse_bounds_json),
        selector: non_empty_json_str(obj.get("selector")),
    })
}

fn parse_axis_json(val: Option<&Value>) -> Option<ChartAxis> {
    let obj = val?.as_object()?;
    let title = non_empty_json_str(obj.get("title"));
    let labels = json_string_array(obj.get("labels"));
    let unit = non_empty_json_str(obj.get("unit"))
        .or_else(|| title.as_deref().and_then(infer_unit_from_text))
        .or_else(|| labels.iter().find_map(|s| infer_unit_from_text(s)));
    let axis = ChartAxis {
        title,
        unit,
        labels,
    };
    if axis.has_axis_data() {
        Some(axis)
    } else {
        None
    }
}

fn parse_bounds_json(val: &Value) -> Option<ChartBounds> {
    let obj = val.as_object()?;
    let x = obj.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = obj.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let width = obj.get("width").and_then(Value::as_f64)?;
    let height = obj.get("height").and_then(Value::as_f64)?;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(ChartBounds {
        x: round2(x),
        y: round2(y),
        width: round2(width),
        height: round2(height),
    })
}

fn is_svg_already_captured_by_cdp(
    dom: &Dom,
    svg_id: NodeId,
    cdp_selectors: &HashSet<String>,
    cdp_sources: &HashSet<ChartSource>,
) -> bool {
    if let Some(el_id) = dom.attr(svg_id, "id").filter(|s| !s.trim().is_empty()) {
        let key = format!("#{}", el_id.trim().to_ascii_lowercase());
        if cdp_selectors.contains(&key) {
            return true;
        }
    }
    let cls = dom
        .attr(svg_id, "class")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if cdp_sources.contains(&ChartSource::Highcharts) && cls.contains("highcharts-root") {
        return true;
    }
    if cdp_sources.contains(&ChartSource::Plotly) && cls.contains("main-svg") {
        return true;
    }
    if cdp_sources.contains(&ChartSource::ApexCharts) && cls.contains("apexcharts-svg") {
        return true;
    }
    // Check parent container id/class too.
    if let Some(parent) = dom.parent(svg_id) {
        if let Some(pid) = dom.attr(parent, "id").filter(|s| !s.trim().is_empty()) {
            let key = format!("#{}", pid.trim().to_ascii_lowercase());
            if cdp_selectors.contains(&key) {
                return true;
            }
        }
    }
    false
}

// ============================================================================
// Pure-Rust SVG Chart Parser
// ============================================================================

#[derive(Clone, Debug)]
struct SvgTextNode {
    text: String,
    x: Option<f64>,
    y: Option<f64>,
    class_hint: String,
    font_size: Option<f64>,
}

#[derive(Clone, Debug)]
struct SvgRectNode {
    x: f64,
    y: f64,
    height: f64,
    fill: Option<String>,
    series_hint: Option<String>,
    label_hint: Option<String>,
    value_hint: Option<f64>,
    raw_value_hint: Option<String>,
}

#[derive(Clone, Debug)]
struct SvgLinePath {
    name: String,
    points: Vec<(f64, f64)>,
    is_area: bool,
}

#[derive(Clone, Debug)]
struct SvgDataAttrPoint {
    series: String,
    label: Option<String>,
    value: Option<f64>,
    raw_value: Option<String>,
}

fn extract_svg_chart(
    dom: &Dom,
    svg_id: NodeId,
    heading: Option<String>,
    caption: Option<String>,
) -> Option<ExtractedChart> {
    let (svg_w, svg_h) = parse_svg_dimensions(dom, svg_id);

    // Filter out tiny decorative icons unless they carry explicit chart attributes.
    let svg_role = dom.attr(svg_id, "role").unwrap_or_default();
    let svg_aria = attr_non_empty(dom, svg_id, "aria-label");
    let svg_class = dom.attr(svg_id, "class").unwrap_or_default();
    let is_small_icon = svg_w.is_some_and(|w| w <= 36.0) && svg_h.is_some_and(|h| h <= 36.0);
    if is_small_icon
        && !svg_role.eq_ignore_ascii_case("img")
        && !svg_class.to_ascii_lowercase().contains("chart")
    {
        return None;
    }

    let mut title = attr_non_empty(dom, svg_id, "data-title").or(svg_aria);
    let mut subtitle: Option<String> = None;
    let mut texts: Vec<SvgTextNode> = Vec::new();
    let mut rects: Vec<SvgRectNode> = Vec::new();
    let mut data_attr_points: Vec<SvgDataAttrPoint> = Vec::new();
    let mut line_paths: Vec<SvgLinePath> = Vec::new();
    let mut scatter_circles: Vec<(String, f64, f64)> = Vec::new();
    let mut has_pie_arcs = false;

    for id in dom.descendants_or_self(svg_id) {
        if id == svg_id {
            continue;
        }
        let node = dom.node(id);
        if !node.is_element() {
            continue;
        }
        let tag = node.tag.as_ref();
        match tag {
            "title" => {
                if title.is_none() && dom.parent(id) == Some(svg_id) {
                    let t = collapse_whitespace(&collect_raw_text(dom, id));
                    if !t.is_empty() {
                        title = Some(t);
                    }
                }
            }
            "desc" => {
                if subtitle.is_none() && dom.parent(id) == Some(svg_id) {
                    let t = collapse_whitespace(&collect_raw_text(dom, id));
                    if !t.is_empty() {
                        subtitle = Some(t);
                    }
                }
            }
            "text" => {
                let text = collapse_whitespace(&collect_raw_text(dom, id));
                if text.is_empty() {
                    continue;
                }
                let (tx, ty) = ancestor_translate_offset(dom, id, svg_id);
                let x = parse_f64_attr(dom, id, "x").map(|v| v + tx);
                let y = parse_f64_attr(dom, id, "y").map(|v| v + ty);
                let class_hint = ancestor_class_id_context(dom, id, svg_id);
                let font_size = parse_f64_attr(dom, id, "font-size");
                texts.push(SvgTextNode {
                    text,
                    x,
                    y,
                    class_hint,
                    font_size,
                });
            }
            "rect" | "circle" | "path" | "polyline" | "polygon" => {
                // Check explicit data-* attributes first.
                if let Some(pt) = extract_data_attr_point(dom, id, svg_id) {
                    data_attr_points.push(pt);
                }

                let (tx, ty) = ancestor_translate_offset(dom, id, svg_id);
                match tag {
                    "rect" => {
                        let w = parse_f64_attr(dom, id, "width").unwrap_or(0.0);
                        let h = parse_f64_attr(dom, id, "height").unwrap_or(0.0);
                        if w > 0.0 && h > 0.0 {
                            let x = parse_f64_attr(dom, id, "x").unwrap_or(0.0) + tx;
                            let y = parse_f64_attr(dom, id, "y").unwrap_or(0.0) + ty;
                            // Skip full-canvas background rectangles.
                            let is_bg = svg_w.is_some_and(|sw| w >= sw * 0.85)
                                && svg_h.is_some_and(|sh| h >= sh * 0.85);
                            let cls = ancestor_class_id_context(dom, id, svg_id);
                            let is_legend_swatch = cls.contains("legend") && w <= 24.0 && h <= 24.0;
                            let is_grid_or_bg = cls.contains("background")
                                || cls.contains("grid")
                                || cls.contains("plot-bg");
                            if !is_bg && !is_legend_swatch && !is_grid_or_bg {
                                let raw_val = attr_non_empty(dom, id, "data-value")
                                    .or_else(|| attr_non_empty(dom, id, "data-y"));
                                let val = raw_val.as_deref().and_then(parse_numeric_value);
                                rects.push(SvgRectNode {
                                    x,
                                    y,
                                    height: h,
                                    fill: attr_non_empty(dom, id, "fill"),
                                    series_hint: ancestor_series_name(dom, id, svg_id),
                                    label_hint: attr_non_empty(dom, id, "data-label")
                                        .or_else(|| attr_non_empty(dom, id, "data-x"))
                                        .or_else(|| attr_non_empty(dom, id, "data-category")),
                                    value_hint: val,
                                    raw_value_hint: raw_val,
                                });
                            }
                        }
                    }
                    "polyline" => {
                        if let Some(pts_str) = dom.attr(id, "points") {
                            let pts: Vec<(f64, f64)> = parse_svg_points(pts_str)
                                .into_iter()
                                .map(|(x, y)| (x + tx, y + ty))
                                .collect();
                            if pts.len() >= 2 {
                                let name = ancestor_series_name(dom, id, svg_id)
                                    .unwrap_or_else(|| format!("Series {}", line_paths.len() + 1));
                                line_paths.push(SvgLinePath {
                                    name,
                                    points: pts,
                                    is_area: false,
                                });
                            }
                        }
                    }
                    "path" => {
                        if let Some(d) = dom.attr(id, "d") {
                            let cls = ancestor_class_id_context(dom, id, svg_id);
                            if cls.contains("axis") || cls.contains("grid") || cls.contains("tick")
                            {
                                continue;
                            }
                            if d.contains('A') || d.contains('a') {
                                has_pie_arcs = true;
                            } else {
                                let pts: Vec<(f64, f64)> = parse_svg_path_points(d)
                                    .into_iter()
                                    .map(|(x, y)| (x + tx, y + ty))
                                    .collect();
                                if pts.len() >= 2 {
                                    let is_area = d.contains('Z') || d.contains('z');
                                    let name = ancestor_series_name(dom, id, svg_id)
                                        .unwrap_or_else(|| {
                                            format!("Series {}", line_paths.len() + 1)
                                        });
                                    line_paths.push(SvgLinePath {
                                        name,
                                        points: pts,
                                        is_area,
                                    });
                                }
                            }
                        }
                    }
                    "circle" => {
                        if let (Some(cx), Some(cy)) =
                            (parse_f64_attr(dom, id, "cx"), parse_f64_attr(dom, id, "cy"))
                        {
                            let r = parse_f64_attr(dom, id, "r").unwrap_or(0.0);
                            if r > 0.0 && r <= 20.0 {
                                let name = ancestor_series_name(dom, id, svg_id)
                                    .unwrap_or_else(|| "Series 1".to_owned());
                                scatter_circles.push((name, cx + tx, cy + ty));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // Classify `<text>` elements into title, subtitle, legend, x-axis, y-axis, and value labels.
    let mut legend: Vec<String> = Vec::new();
    let mut x_labels: Vec<(f64, String)> = Vec::new();
    let mut y_ticks: Vec<(f64, f64, String)> = Vec::new(); // (svg_y, numeric_val, raw_text)
    let mut x_axis_title: Option<String> = None;
    let mut y_axis_title: Option<String> = None;
    let mut unclassified_texts: Vec<&SvgTextNode> = Vec::new();

    for t in &texts {
        let cls = &t.class_hint;
        if cls.contains("subtitle") {
            if subtitle.is_none() {
                subtitle = Some(t.text.clone());
            }
        } else if cls.contains("chart-title")
            || cls.contains("highcharts-title")
            || (cls.contains("title") && !cls.contains("axis"))
        {
            if title.is_none() {
                title = Some(t.text.clone());
            }
        } else if cls.contains("legend") {
            if !legend.contains(&t.text) {
                legend.push(t.text.clone());
            }
        } else if (cls.contains("x-axis") || cls.contains("xaxis") || cls.contains("axis-x"))
            && cls.contains("title")
        {
            x_axis_title = Some(t.text.clone());
        } else if (cls.contains("y-axis") || cls.contains("yaxis") || cls.contains("axis-y"))
            && cls.contains("title")
        {
            y_axis_title = Some(t.text.clone());
        } else if cls.contains("x-axis")
            || cls.contains("xaxis")
            || cls.contains("axis-x")
            || cls.contains("x-tick")
            || cls.contains("category")
        {
            x_labels.push((t.x.unwrap_or(x_labels.len() as f64), t.text.clone()));
        } else if cls.contains("y-axis")
            || cls.contains("yaxis")
            || cls.contains("axis-y")
            || cls.contains("y-tick")
        {
            if let Some(num) = parse_numeric_value(&t.text) {
                y_ticks.push((t.y.unwrap_or(0.0), num, t.text.clone()));
            } else if y_axis_title.is_none() {
                y_axis_title = Some(t.text.clone());
            }
        } else {
            unclassified_texts.push(t);
        }
    }

    // Positional fallback for axes & title when semantic classes are absent.
    if x_labels.is_empty() && y_ticks.is_empty() && !unclassified_texts.is_empty() {
        classify_positional_svg_texts(
            &unclassified_texts,
            svg_w,
            svg_h,
            &mut title,
            &mut x_labels,
            &mut y_ticks,
        );
    }

    x_labels.sort_by(|a, b| a.0.total_cmp(&b.0));
    let sorted_x_labels: Vec<String> = x_labels.iter().map(|(_, s)| s.clone()).collect();
    let sorted_y_labels: Vec<String> = {
        let mut yt = y_ticks.clone();
        yt.sort_by(|a, b| b.0.total_cmp(&a.0)); // bottom-to-top
        yt.into_iter().map(|(_, _, raw)| raw).collect()
    };

    // Determine chart series using the highest-fidelity signal available.
    let mut series: Vec<ChartSeries> = Vec::new();
    let mut labels = sorted_x_labels.clone();
    let mut chart_type = ChartType::Unknown;

    if !data_attr_points.is_empty() {
        // Group explicit data-attribute points by series name (preserving order).
        let mut order: Vec<String> = Vec::new();
        let mut by_series: HashMap<String, Vec<&SvgDataAttrPoint>> = HashMap::new();
        for pt in &data_attr_points {
            if !by_series.contains_key(&pt.series) {
                order.push(pt.series.clone());
            }
            by_series.entry(pt.series.clone()).or_default().push(pt);
        }
        for s_name in order {
            let pts = &by_series[&s_name];
            let mut values = Vec::with_capacity(pts.len());
            let mut raw_values = Vec::with_capacity(pts.len());
            let mut chart_pts = Vec::with_capacity(pts.len());
            for (i, p) in pts.iter().enumerate() {
                let lbl = p.label.clone().or_else(|| labels.get(i).cloned());
                values.push(p.value);
                let raw_s = p
                    .raw_value
                    .clone()
                    .or_else(|| p.value.map(format_number))
                    .unwrap_or_default();
                raw_values.push(raw_s.clone());
                chart_pts.push(ChartPoint {
                    label: lbl,
                    value: p.value,
                    raw_value: if raw_s.is_empty() { None } else { Some(raw_s) },
                });
            }
            let unit = infer_unit_from_text(&s_name)
                .or_else(|| raw_values.iter().find_map(|r| infer_unit_from_text(r)));
            series.push(ChartSeries {
                name: s_name,
                unit,
                values,
                raw_values,
                points: chart_pts,
            });
        }
        if labels.is_empty() {
            if let Some(first) = series.first() {
                labels = first
                    .points
                    .iter()
                    .filter_map(|p| p.label.clone())
                    .collect();
            }
        }
        chart_type = if has_pie_arcs {
            ChartType::Pie
        } else if !rects.is_empty() && !line_paths.is_empty() {
            ChartType::Mixed
        } else if !rects.is_empty() {
            ChartType::Bar
        } else if !line_paths.is_empty() {
            ChartType::Line
        } else if !scatter_circles.is_empty() {
            ChartType::Scatter
        } else {
            ChartType::Unknown
        };
    } else if !rects.is_empty() {
        // Reconstruct bar chart values from `<rect>` geometry + Y-axis ticks.
        chart_type = ChartType::Bar;
        let y_scale = build_y_scale(&y_ticks);
        rects.sort_by(|a, b| a.x.total_cmp(&b.x));

        // Group bars into series if multiple fill colors or explicit series hints exist.
        let mut series_order: Vec<String> = Vec::new();
        let mut grouped: HashMap<String, Vec<&SvgRectNode>> = HashMap::new();
        let distinct_fills: Vec<String> = {
            let mut v = Vec::new();
            for r in &rects {
                if let Some(f) = &r.fill {
                    if !v.contains(f) {
                        v.push(f.clone());
                    }
                }
            }
            v
        };
        let multi_fill =
            distinct_fills.len() > 1 && !legend.is_empty() && distinct_fills.len() <= legend.len();

        for r in &rects {
            let s_name = if let Some(hint) = &r.series_hint {
                hint.clone()
            } else if multi_fill {
                let fill_idx = r
                    .fill
                    .as_deref()
                    .and_then(|f| distinct_fills.iter().position(|d| d == f))
                    .unwrap_or(0);
                legend
                    .get(fill_idx)
                    .cloned()
                    .unwrap_or_else(|| format!("Series {}", fill_idx + 1))
            } else {
                legend
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "Value".to_owned())
            };
            if !grouped.contains_key(&s_name) {
                series_order.push(s_name.clone());
            }
            grouped.entry(s_name).or_default().push(r);
        }

        for s_name in series_order {
            let bars = &grouped[&s_name];
            let mut values = Vec::with_capacity(bars.len());
            let mut raw_values = Vec::with_capacity(bars.len());
            let mut points = Vec::with_capacity(bars.len());
            for (i, bar) in bars.iter().enumerate() {
                let lbl = bar
                    .label_hint
                    .clone()
                    .or_else(|| labels.get(i).cloned())
                    .or_else(|| Some(format!("{}", i + 1)));
                let val = bar.value_hint.or_else(|| {
                    if let Some((y_bottom, y_top, v_min, v_max)) = y_scale {
                        // Top of vertical bar is `bar.y`.
                        let span_px = (y_bottom - y_top).abs();
                        if span_px > 1e-6 {
                            let ratio = (y_bottom - bar.y) / (y_bottom - y_top);
                            Some(round2(v_min + ratio * (v_max - v_min)))
                        } else {
                            Some(round2(bar.height))
                        }
                    } else {
                        Some(round2(bar.height))
                    }
                });
                let raw_s = bar
                    .raw_value_hint
                    .clone()
                    .or_else(|| val.map(format_number))
                    .unwrap_or_default();
                values.push(val);
                raw_values.push(raw_s.clone());
                points.push(ChartPoint {
                    label: lbl,
                    value: val,
                    raw_value: if raw_s.is_empty() { None } else { Some(raw_s) },
                });
            }
            series.push(ChartSeries {
                name: s_name,
                unit: None,
                values,
                raw_values,
                points,
            });
        }
        if labels.is_empty() {
            if let Some(first) = series.first() {
                labels = first
                    .points
                    .iter()
                    .filter_map(|p| p.label.clone())
                    .collect();
            }
        }
    } else if !line_paths.is_empty() {
        // Reconstruct line/area chart values from `<polyline>` / `<path>` vertices.
        let any_area = line_paths.iter().any(|lp| lp.is_area);
        chart_type = if any_area {
            ChartType::Area
        } else {
            ChartType::Line
        };
        let y_scale = build_y_scale(&y_ticks);
        for (idx, lp) in line_paths.iter().enumerate() {
            let s_name = legend.get(idx).cloned().unwrap_or_else(|| lp.name.clone());
            let mut values = Vec::with_capacity(lp.points.len());
            let mut raw_values = Vec::with_capacity(lp.points.len());
            let mut points = Vec::with_capacity(lp.points.len());
            for (i, &(_, py)) in lp.points.iter().enumerate() {
                let lbl = labels
                    .get(i)
                    .cloned()
                    .or_else(|| Some(format!("{}", i + 1)));
                let val = if let Some((y_bottom, y_top, v_min, v_max)) = y_scale {
                    let span_px = (y_bottom - y_top).abs();
                    if span_px > 1e-6 {
                        let ratio = (y_bottom - py) / (y_bottom - y_top);
                        Some(round2(v_min + ratio * (v_max - v_min)))
                    } else {
                        Some(round2(py))
                    }
                } else {
                    Some(round2(py))
                };
                let raw_s = val.map(format_number).unwrap_or_default();
                values.push(val);
                raw_values.push(raw_s.clone());
                points.push(ChartPoint {
                    label: lbl,
                    value: val,
                    raw_value: if raw_s.is_empty() { None } else { Some(raw_s) },
                });
            }
            series.push(ChartSeries {
                name: s_name,
                unit: None,
                values,
                raw_values,
                points,
            });
        }
    } else if has_pie_arcs {
        // Extract labeled slices from pie/donut text labels (e.g., "Desktop 62%" or "Mobile: 38%").
        chart_type = ChartType::Pie;
        let mut slice_labels = Vec::new();
        let mut slice_vals = Vec::new();
        let mut slice_raws = Vec::new();
        let mut slice_pts = Vec::new();
        for t in &texts {
            if let Some((lbl, val, raw_v)) = parse_label_value_pair(&t.text) {
                slice_labels.push(lbl.clone());
                slice_vals.push(Some(val));
                slice_raws.push(raw_v.clone());
                slice_pts.push(ChartPoint {
                    label: Some(lbl),
                    value: Some(val),
                    raw_value: Some(raw_v),
                });
            }
        }
        if !slice_vals.is_empty() {
            labels = slice_labels;
            let unit = slice_raws.iter().find_map(|r| infer_unit_from_text(r));
            series.push(ChartSeries {
                name: title.clone().unwrap_or_else(|| "Share".to_owned()),
                unit,
                values: slice_vals,
                raw_values: slice_raws,
                points: slice_pts,
            });
        }
    } else if !scatter_circles.is_empty() {
        chart_type = ChartType::Scatter;
        let y_scale = build_y_scale(&y_ticks);
        let mut values = Vec::with_capacity(scatter_circles.len());
        let mut raw_values = Vec::with_capacity(scatter_circles.len());
        let mut points = Vec::with_capacity(scatter_circles.len());
        for (i, &(_, cx, cy)) in scatter_circles.iter().enumerate() {
            let lbl = labels
                .get(i)
                .cloned()
                .unwrap_or_else(|| format_number(round2(cx)));
            let val = if let Some((y_bottom, y_top, v_min, v_max)) = y_scale {
                let span_px = (y_bottom - y_top).abs();
                if span_px > 1e-6 {
                    let ratio = (y_bottom - cy) / (y_bottom - y_top);
                    Some(round2(v_min + ratio * (v_max - v_min)))
                } else {
                    Some(round2(cy))
                }
            } else {
                Some(round2(cy))
            };
            let raw_s = val.map(format_number).unwrap_or_default();
            values.push(val);
            raw_values.push(raw_s.clone());
            points.push(ChartPoint {
                label: Some(lbl),
                value: val,
                raw_value: if raw_s.is_empty() { None } else { Some(raw_s) },
            });
        }
        series.push(ChartSeries {
            name: scatter_circles
                .first()
                .map(|(n, _, _)| n.clone())
                .unwrap_or_else(|| "Series 1".to_owned()),
            unit: None,
            values,
            raw_values,
            points,
        });
    }

    // Require at least one extracted series or meaningful chart axes + title/legend.
    let has_signal = !series.is_empty()
        || (!sorted_x_labels.is_empty() && !sorted_y_labels.is_empty())
        || (title.is_some() && !legend.is_empty());
    if !has_signal {
        return None;
    }

    let y_unit = y_axis_title
        .as_deref()
        .and_then(infer_unit_from_text)
        .or_else(|| sorted_y_labels.iter().find_map(|s| infer_unit_from_text(s)));
    let x_unit = x_axis_title.as_deref().and_then(infer_unit_from_text);

    let x_axis = ChartAxis {
        title: x_axis_title,
        unit: x_unit,
        labels: sorted_x_labels,
    };
    let y_axis = ChartAxis {
        title: y_axis_title,
        unit: y_unit.clone(),
        labels: sorted_y_labels,
    };

    let unit = y_unit
        .or_else(|| title.as_deref().and_then(infer_unit_from_text))
        .or_else(|| series.iter().find_map(|s| s.unit.clone()));

    let selector = dom
        .attr(svg_id, "id")
        .filter(|s| !s.trim().is_empty())
        .map(|id| format!("#{}", id.trim()));

    let bounds = match (svg_w, svg_h) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(ChartBounds {
            x: 0.0,
            y: 0.0,
            width: round2(w),
            height: round2(h),
        }),
        _ => None,
    };

    Some(ExtractedChart {
        index: 0,
        source: ChartSource::Svg,
        chart_type,
        title,
        subtitle,
        heading,
        caption,
        unit,
        x_axis: if x_axis.has_axis_data() {
            Some(x_axis)
        } else {
            None
        },
        y_axis: if y_axis.has_axis_data() {
            Some(y_axis)
        } else {
            None
        },
        labels,
        legend,
        series,
        bounds,
        selector,
    })
}

fn classify_positional_svg_texts(
    texts: &[&SvgTextNode],
    svg_w: Option<f64>,
    svg_h: Option<f64>,
    title: &mut Option<String>,
    x_labels: &mut Vec<(f64, String)>,
    y_ticks: &mut Vec<(f64, f64, String)>,
) {
    let max_y = texts
        .iter()
        .filter_map(|t| t.y)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = texts
        .iter()
        .filter_map(|t| t.y)
        .fold(f64::INFINITY, f64::min);
    let min_x = texts
        .iter()
        .filter_map(|t| t.x)
        .fold(f64::INFINITY, f64::min);

    let effective_h = svg_h.unwrap_or_else(|| if max_y.is_finite() { max_y } else { 0.0 });
    let effective_w = svg_w.unwrap_or(0.0);

    for t in texts {
        let (Some(x), Some(y)) = (t.x, t.y) else {
            continue;
        };
        // Top-most larger non-numeric text -> title
        if title.is_none()
            && parse_numeric_value(&t.text).is_none()
            && (y - min_y).abs() <= 20.0
            && (effective_h <= 0.0 || y < effective_h * 0.20)
            && t.font_size.is_none_or(|fs| fs >= 13.0)
        {
            *title = Some(t.text.clone());
            continue;
        }
        // Bottom row -> X-axis labels
        if (max_y - y).abs() <= 16.0 && (effective_h <= 0.0 || y >= effective_h * 0.65) {
            x_labels.push((x, t.text.clone()));
            continue;
        }
        // Left column numeric labels -> Y-axis ticks
        if let Some(num) = parse_numeric_value(&t.text) {
            if (x - min_x).abs() <= 35.0 && (effective_w <= 0.0 || x <= effective_w * 0.30) {
                y_ticks.push((y, num, t.text.clone()));
            }
        }
    }
}

fn build_y_scale(y_ticks: &[(f64, f64, String)]) -> Option<(f64, f64, f64, f64)> {
    if y_ticks.len() < 2 {
        return None;
    }
    // Bottom-most tick has largest SVG y coordinate (smallest data value).
    let bottom = y_ticks.iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    let top = y_ticks.iter().min_by(|a, b| a.0.total_cmp(&b.0))?;
    if (bottom.0 - top.0).abs() < 1e-6 || (top.1 - bottom.1).abs() < 1e-9 {
        return None;
    }
    Some((bottom.0, top.0, bottom.1, top.1))
}

fn extract_data_attr_point(dom: &Dom, id: NodeId, svg_id: NodeId) -> Option<SvgDataAttrPoint> {
    let raw_val = attr_non_empty(dom, id, "data-value")
        .or_else(|| attr_non_empty(dom, id, "data-y"))
        .or_else(|| attr_non_empty(dom, id, "data-val"));
    let label = attr_non_empty(dom, id, "data-label")
        .or_else(|| attr_non_empty(dom, id, "data-x"))
        .or_else(|| attr_non_empty(dom, id, "data-category"))
        .or_else(|| attr_non_empty(dom, id, "data-name"));

    if let Some(rv) = raw_val {
        let value = parse_numeric_value(&rv);
        let series = ancestor_series_name(dom, id, svg_id).unwrap_or_else(|| "Value".to_owned());
        return Some(SvgDataAttrPoint {
            series,
            label,
            value,
            raw_value: Some(rv),
        });
    }

    // Check `aria-label="Jan: 120"` or `aria-label="Q1 450"`
    if let Some(aria) = attr_non_empty(dom, id, "aria-label") {
        if let Some((lbl, val, raw_v)) = parse_label_value_pair(&aria) {
            let series =
                ancestor_series_name(dom, id, svg_id).unwrap_or_else(|| "Value".to_owned());
            return Some(SvgDataAttrPoint {
                series,
                label: label.or(Some(lbl)),
                value: Some(val),
                raw_value: Some(raw_v),
            });
        }
    }

    None
}

fn ancestor_series_name(dom: &Dom, id: NodeId, svg_id: NodeId) -> Option<String> {
    let mut cur = Some(id);
    while let Some(node_id) = cur {
        if node_id == svg_id {
            break;
        }
        if let Some(s) = attr_non_empty(dom, node_id, "data-series")
            .or_else(|| attr_non_empty(dom, node_id, "data-group"))
            .or_else(|| attr_non_empty(dom, node_id, "data-series-name"))
        {
            return Some(s);
        }
        cur = dom.parent(node_id);
    }
    None
}

fn ancestor_class_id_context(dom: &Dom, id: NodeId, svg_id: NodeId) -> String {
    let mut parts = Vec::new();
    let mut cur = Some(id);
    while let Some(node_id) = cur {
        if let Some(c) = dom.attr(node_id, "class") {
            parts.push(c.to_ascii_lowercase());
        }
        if let Some(i) = dom.attr(node_id, "id") {
            parts.push(i.to_ascii_lowercase());
        }
        if node_id == svg_id {
            break;
        }
        cur = dom.parent(node_id);
    }
    parts.join(" ")
}

fn ancestor_translate_offset(dom: &Dom, id: NodeId, svg_id: NodeId) -> (f64, f64) {
    let mut tx = 0.0;
    let mut ty = 0.0;
    let mut cur = Some(id);
    while let Some(node_id) = cur {
        if node_id == svg_id {
            break;
        }
        if let Some(transform) = dom.attr(node_id, "transform") {
            let (dx, dy) = parse_translate(transform);
            tx += dx;
            ty += dy;
        }
        cur = dom.parent(node_id);
    }
    (tx, ty)
}

fn parse_translate(transform: &str) -> (f64, f64) {
    let lower = transform.to_ascii_lowercase();
    let Some(pos) = lower.find("translate(") else {
        return (0.0, 0.0);
    };
    let rest = &transform[pos + 10..];
    let Some(end) = rest.find(')') else {
        return (0.0, 0.0);
    };
    let nums: Vec<f64> = rest[..end]
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    match nums.as_slice() {
        [x] => (*x, 0.0),
        [x, y, ..] => (*x, *y),
        _ => (0.0, 0.0),
    }
}

fn parse_svg_points(raw: &str) -> Vec<(f64, f64)> {
    let nums: Vec<f64> = raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    nums.as_chunks::<2>()
        .0
        .iter()
        .map(|&[x, y]| (x, y))
        .collect()
}

fn parse_svg_path_points(d: &str) -> Vec<(f64, f64)> {
    let mut points = Vec::new();
    let mut cur_x = 0.0f64;
    let mut cur_y = 0.0f64;
    let mut tokens = Vec::new();
    let mut buf = String::new();
    for ch in d.chars() {
        if ch.is_ascii_alphabetic() {
            if !buf.trim().is_empty() {
                tokens.push(buf.trim().to_owned());
                buf.clear();
            }
            tokens.push(ch.to_string());
        } else if ch == ',' || ch.is_whitespace() {
            if !buf.trim().is_empty() {
                tokens.push(buf.trim().to_owned());
                buf.clear();
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.trim().is_empty() {
        tokens.push(buf.trim().to_owned());
    }

    let mut i = 0usize;
    let mut cmd = ' ';
    while i < tokens.len() {
        if tokens[i].len() == 1
            && tokens[i]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            cmd = tokens[i].chars().next().unwrap();
            i += 1;
            continue;
        }
        match cmd {
            'M' | 'L' => {
                if let (Some(x), Some(y)) = (
                    tokens.get(i).and_then(|s| s.parse::<f64>().ok()),
                    tokens.get(i + 1).and_then(|s| s.parse::<f64>().ok()),
                ) {
                    cur_x = x;
                    cur_y = y;
                    points.push((cur_x, cur_y));
                    i += 2;
                    if cmd == 'M' {
                        cmd = 'L';
                    }
                } else {
                    i += 1;
                }
            }
            'm' | 'l' => {
                if let (Some(dx), Some(dy)) = (
                    tokens.get(i).and_then(|s| s.parse::<f64>().ok()),
                    tokens.get(i + 1).and_then(|s| s.parse::<f64>().ok()),
                ) {
                    cur_x += dx;
                    cur_y += dy;
                    points.push((cur_x, cur_y));
                    i += 2;
                    if cmd == 'm' {
                        cmd = 'l';
                    }
                } else {
                    i += 1;
                }
            }
            'H' => {
                if let Some(x) = tokens.get(i).and_then(|s| s.parse::<f64>().ok()) {
                    cur_x = x;
                    points.push((cur_x, cur_y));
                }
                i += 1;
            }
            'V' => {
                if let Some(y) = tokens.get(i).and_then(|s| s.parse::<f64>().ok()) {
                    cur_y = y;
                    points.push((cur_x, cur_y));
                }
                i += 1;
            }
            'C' => {
                // Cubic Bezier: take endpoint (x, y) at +4, +5
                if let (Some(x), Some(y)) = (
                    tokens.get(i + 4).and_then(|s| s.parse::<f64>().ok()),
                    tokens.get(i + 5).and_then(|s| s.parse::<f64>().ok()),
                ) {
                    cur_x = x;
                    cur_y = y;
                    points.push((cur_x, cur_y));
                    i += 6;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    points
}

fn parse_svg_dimensions(dom: &Dom, svg_id: NodeId) -> (Option<f64>, Option<f64>) {
    let w = parse_f64_attr(dom, svg_id, "width");
    let h = parse_f64_attr(dom, svg_id, "height");
    if w.is_some() && h.is_some() {
        return (w, h);
    }
    if let Some(vb) = dom
        .attr(svg_id, "viewbox")
        .or_else(|| dom.attr(svg_id, "viewBox"))
    {
        let nums: Vec<f64> = vb
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if nums.len() == 4 {
            return (w.or(Some(nums[2])), h.or(Some(nums[3])));
        }
    }
    (w, h)
}

fn parse_element_wh_bounds(dom: &Dom, id: NodeId) -> Option<ChartBounds> {
    let w = parse_f64_attr(dom, id, "width")?;
    let h = parse_f64_attr(dom, id, "height")?;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(ChartBounds {
        x: 0.0,
        y: 0.0,
        width: round2(w),
        height: round2(h),
    })
}

fn is_chart_like_image(
    alt: Option<&str>,
    title: Option<&str>,
    caption: Option<&str>,
    src: Option<&str>,
    class_attr: &str,
    id_attr: &str,
) -> bool {
    const KEYWORDS: &[&str] = &[
        "chart",
        "graph",
        "plot",
        "diagram",
        "histogram",
        "heatmap",
        "sparkline",
        "infographic",
        "figure",
        "グラフ",
        "チャート",
        "推移",
        "統計",
        "割合",
        "構成比",
        "比較図",
    ];
    let combined = format!(
        "{} {} {} {} {} {}",
        alt.unwrap_or_default(),
        title.unwrap_or_default(),
        caption.unwrap_or_default(),
        src.unwrap_or_default(),
        class_attr,
        id_attr
    )
    .to_lowercase();
    KEYWORDS.iter().any(|kw| combined.contains(kw))
}

fn build_element_selector(dom: &Dom, id: NodeId, tag: &str, ordinal: usize) -> String {
    if let Some(el_id) = dom.attr(id, "id").filter(|s| !s.trim().is_empty()) {
        format!("#{}", el_id.trim())
    } else {
        format!("{tag}:nth-of-type({ordinal})")
    }
}

fn fallback_dedup_key(fb: &RasterChartFallback) -> String {
    if let Some(sel) = &fb.selector {
        format!("{}:{}", fb.element, sel.to_ascii_lowercase())
    } else if let Some(src) = &fb.src {
        format!("{}:{}", fb.element, src)
    } else {
        format!(
            "{}:{}:{}",
            fb.element,
            fb.title.as_deref().unwrap_or_default(),
            fb.caption.as_deref().unwrap_or_default()
        )
    }
}

// ============================================================================
// Tabular Renderers (Markdown Table / CSV / NDJSON / HTML)
// ============================================================================

/// Project one [`ExtractedChart`] into `(headers, rows)` for tabular rendering.
pub fn chart_to_table_rows(chart: &ExtractedChart) -> (Vec<String>, Vec<Vec<String>>) {
    let label_header = chart
        .x_axis
        .as_ref()
        .and_then(|a| a.title.clone())
        .unwrap_or_else(|| "Label".to_owned());

    let mut headers = vec![label_header];
    for s in &chart.series {
        let unit = s.unit.as_deref().or(chart.unit.as_deref());
        let h = match unit {
            Some(u) if !u.is_empty() && !s.name.contains(u) => format!("{} ({u})", s.name),
            _ => s.name.clone(),
        };
        headers.push(h);
    }

    let row_count = chart.labels.len().max(
        chart
            .series
            .iter()
            .map(|s| s.values.len().max(s.points.len()))
            .max()
            .unwrap_or(0),
    );

    let mut rows = Vec::with_capacity(row_count);
    for i in 0..row_count {
        let lbl = chart
            .labels
            .get(i)
            .cloned()
            .or_else(|| {
                chart
                    .series
                    .first()
                    .and_then(|s| s.points.get(i))
                    .and_then(|p| p.label.clone())
            })
            .unwrap_or_else(|| (i + 1).to_string());
        let mut row = Vec::with_capacity(headers.len());
        row.push(lbl);
        for s in &chart.series {
            let cell = s
                .raw_values
                .get(i)
                .filter(|v| !v.is_empty())
                .cloned()
                .or_else(|| s.values.get(i).and_then(|v| v.map(format_number)))
                .or_else(|| {
                    s.points
                        .get(i)
                        .and_then(|p| p.raw_value.clone().or_else(|| p.value.map(format_number)))
                })
                .unwrap_or_default();
            row.push(cell);
        }
        rows.push(row);
    }

    (headers, rows)
}

/// Render extracted charts as Markdown tables with chart title/source headings.
pub fn render_charts_markdown(charts: &[ExtractedChart]) -> String {
    if charts.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::with_capacity(charts.len());
    for chart in charts {
        let mut out = String::new();
        let title = chart
            .title
            .as_deref()
            .or(chart.caption.as_deref())
            .or(chart.heading.as_deref())
            .unwrap_or("");
        let meta = format!("{:?} / {}", chart.chart_type, chart.source.as_str()).to_lowercase();
        if !title.is_empty() {
            out.push_str(&format!("### Chart {}: {title} ({meta})\n\n", chart.index));
        } else {
            out.push_str(&format!("### Chart {} ({meta})\n\n", chart.index));
        }

        let (headers, rows) = chart_to_table_rows(chart);
        out.push('|');
        for h in &headers {
            out.push(' ');
            out.push_str(&escape_md_cell(h));
            out.push_str(" |");
        }
        out.push('\n');

        out.push('|');
        for _ in &headers {
            out.push_str(" --- |");
        }
        out.push('\n');

        for row in &rows {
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

/// Render extracted charts as RFC 4180 CSV. Multiple charts are separated by a blank line.
pub fn render_charts_csv(charts: &[ExtractedChart]) -> String {
    if charts.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::with_capacity(charts.len());
    for chart in charts {
        let (headers, rows) = chart_to_table_rows(chart);
        let mut lines = Vec::with_capacity(rows.len() + 1);
        lines.push(format_csv_row(&headers));
        for row in &rows {
            lines.push(format_csv_row(row));
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

/// Render extracted charts as JSON Lines (one JSON object per chart).
pub fn render_charts_jsonl(charts: &[ExtractedChart]) -> String {
    charts
        .iter()
        .filter_map(|c| serde_json::to_string(c).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render extracted charts as semantic HTML `<table>` elements.
pub fn render_charts_html(charts: &[ExtractedChart]) -> String {
    let mut out = String::new();
    for chart in charts {
        let (headers, rows) = chart_to_table_rows(chart);
        out.push_str("<table>");
        if let Some(cap) = chart
            .title
            .as_deref()
            .or(chart.caption.as_deref())
            .or(chart.heading.as_deref())
        {
            out.push_str(&format!("<caption>{}</caption>", escape_html_text(cap)));
        }
        out.push_str("<thead><tr>");
        for h in &headers {
            out.push_str(&format!("<th>{}</th>", escape_html_text(h)));
        }
        out.push_str("</tr></thead><tbody>");
        for row in &rows {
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

// ============================================================================
// Parsing & Formatting Helpers
// ============================================================================

fn escape_md_cell(cell: &str) -> String {
    cell.replace('|', "\\|").replace(['\r', '\n'], " ")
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

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn format_number(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Infer a measurement or currency unit from a title, axis label, or tick string.
pub fn infer_unit_from_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check explicit parenthesized units like "(USD)", "（百万円）", "(%)".
    for (open, close) in [('(', ')'), ('（', '）'), ('[', ']')] {
        if let Some(start) = trimmed.rfind(open) {
            if let Some(rel_end) = trimmed[start + open.len_utf8()..].find(close) {
                let inner =
                    trimmed[start + open.len_utf8()..start + open.len_utf8() + rel_end].trim();
                if !inner.is_empty() && inner.chars().count() <= 16 {
                    return Some(inner.to_owned());
                }
            }
        }
    }
    for unit in [
        "百万円",
        "億円",
        "万円",
        "千円",
        "円",
        "USD",
        "EUR",
        "JPY",
        "GBP",
        "%",
        "％",
        "$",
        "¥",
        "￥",
        "€",
        "£",
        "°C",
        "°F",
        "ms",
        "GB",
        "MB",
        "KB",
    ] {
        if trimmed.contains(unit) {
            return Some(match unit {
                "％" => "%".to_owned(),
                "￥" => "¥".to_owned(),
                other => other.to_owned(),
            });
        }
    }
    None
}

/// Parse a numeric value from a formatted label (handling commas, full-width digits,
/// currency symbols, `%`, and K/M/B suffixes).
pub fn parse_numeric_value(raw: &str) -> Option<f64> {
    let normalized = crate::tables::normalize_jp_ascii(raw);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut s = trimmed
        .trim_start_matches(['$', '¥', '€', '£', '+'])
        .trim()
        .to_owned();
    let mut multiplier = 1.0f64;
    if let Some(stripped) = s.strip_suffix('%') {
        s = stripped.trim().to_owned();
    } else if let Some(stripped) = s.strip_suffix("百万円") {
        s = stripped.trim().to_owned();
    } else if let Some(stripped) = s.strip_suffix("億円") {
        s = stripped.trim().to_owned();
    } else if let Some(stripped) = s.strip_suffix("万円") {
        s = stripped.trim().to_owned();
    } else if let Some(stripped) = s.strip_suffix('円') {
        s = stripped.trim().to_owned();
    } else if let Some(stripped) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        if stripped.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            s = stripped.trim().to_owned();
            multiplier = 1_000.0;
        }
    } else if let Some(stripped) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        if stripped.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            s = stripped.trim().to_owned();
            multiplier = 1_000_000.0;
        }
    } else if let Some(stripped) = s.strip_suffix('B').or_else(|| s.strip_suffix('b')) {
        if stripped.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            s = stripped.trim().to_owned();
            multiplier = 1_000_000_000.0;
        }
    }
    let clean = s.replace([',', ' '], "");
    clean.parse::<f64>().ok().map(|v| v * multiplier)
}

fn parse_label_value_pair(raw: &str) -> Option<(String, f64, String)> {
    let trimmed = collapse_whitespace(raw);
    if trimmed.is_empty() {
        return None;
    }
    if let Some((left, right)) = trimmed.split_once(':').or_else(|| trimmed.split_once('：')) {
        let lbl = left.trim();
        let rhs = right.trim();
        if !lbl.is_empty() {
            if let Some(v) = parse_numeric_value(rhs) {
                return Some((lbl.to_owned(), v, rhs.to_owned()));
            }
        }
    }
    // Space-separated trailing number like "Desktop 62%"
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() >= 2 {
        let last = parts[parts.len() - 1];
        if let Some(v) = parse_numeric_value(last) {
            let lbl = parts[..parts.len() - 1].join(" ");
            if !lbl.is_empty() && parse_numeric_value(&lbl).is_none() {
                return Some((lbl, v, last.to_owned()));
            }
        }
    }
    None
}

fn extract_numeric_pair(val: Option<&Value>) -> (Option<f64>, Option<String>) {
    match val {
        Some(Value::Number(n)) => {
            let f = n.as_f64();
            let s = f.map(format_number).unwrap_or_else(|| n.to_string());
            (f, Some(s))
        }
        Some(Value::String(s)) => {
            let trimmed = collapse_whitespace(s);
            let f = parse_numeric_value(&trimmed);
            (
                f,
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                },
            )
        }
        _ => (None, None),
    }
}

fn json_scalar_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = collapse_whitespace(s);
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        Value::Number(n) => Some(
            n.as_f64()
                .map(format_number)
                .unwrap_or_else(|| n.to_string()),
        ),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn non_empty_json_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty())
}

fn json_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(json_scalar_to_string).collect())
        .unwrap_or_default()
}

fn parse_f64_attr(dom: &Dom, id: NodeId, name: &str) -> Option<f64> {
    let raw = dom.attr(id, name)?;
    let trimmed = raw
        .trim()
        .trim_end_matches("px")
        .trim_end_matches("pt")
        .trim();
    trimmed.parse::<f64>().ok()
}

fn attr_non_empty(dom: &Dom, id: NodeId, name: &str) -> Option<String> {
    dom.attr(id, name)
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty())
}

fn collect_raw_text(dom: &Dom, root: NodeId) -> String {
    let mut out = String::new();
    for id in dom.descendants_or_self(root) {
        let node = dom.node(id);
        if node.kind == NodeKind::Text {
            out.push_str(&node.data);
        }
    }
    out
}

fn has_inert_ancestor(dom: &Dom, id: NodeId) -> bool {
    let mut cur = dom.parent(id);
    while let Some(a) = cur {
        let tag = dom.node(a).tag.as_ref();
        if matches!(tag, "script" | "style" | "noscript" | "template" | "head") {
            return true;
        }
        cur = dom.parent(a);
    }
    false
}

fn has_ancestor_tag(dom: &Dom, id: NodeId, tag: &str) -> bool {
    let mut cur = dom.parent(id);
    while let Some(a) = cur {
        if dom.node(a).tag.eq_ignore_ascii_case(tag) {
            return true;
        }
        cur = dom.parent(a);
    }
    false
}

fn find_enclosing_figcaption(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    id: NodeId,
) -> Option<String> {
    let mut cur = dom.parent(id);
    while let Some(a) = cur {
        if dom.node(a).tag == "figure" {
            for desc in dom.descendants_or_self(a) {
                if dom.node(desc).tag == "figcaption" && !excluded.contains(desc) {
                    let text = collapse_whitespace(&sanitize::visible_text(dom, excluded, desc));
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
            return None;
        }
        cur = dom.parent(a);
    }
    None
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_cdp_embedded_chartjs_echarts_highcharts_and_plotly_payloads() {
        let payload = json!({
            "charts": [
                {
                    "source": "chart_js",
                    "chart_type": "bar",
                    "title": "Quarterly Revenue (USD M)",
                    "selector": "#rev-chart",
                    "labels": ["Q1", "Q2", "Q3", "Q4"],
                    "x_axis": { "title": "Quarter", "labels": ["Q1", "Q2", "Q3", "Q4"] },
                    "y_axis": { "title": "Revenue (USD M)" },
                    "series": [
                        { "name": "2025", "values": [120, 145, 160, 190] },
                        { "name": "2026", "values": [150, 180, 210, 250] }
                    ],
                    "bounds": { "x": 10, "y": 20, "width": 600, "height": 320 }
                },
                {
                    "source": "echarts",
                    "chart_type": "line",
                    "title": "Latency P99 (ms)",
                    "selector": "#latency-chart",
                    "labels": ["00:00", "06:00", "12:00"],
                    "series": [
                        { "name": "API", "values": [42.5, 38.0, 51.2] }
                    ]
                },
                {
                    "source": "highcharts",
                    "chart_type": "column",
                    "title": "売上高推移（百万円）",
                    "selector": "#hc-container",
                    "labels": ["2024", "2025"],
                    "series": [
                        { "name": "売上高", "values": [12500, 14000] }
                    ]
                },
                {
                    "source": "plotly",
                    "chart_type": "scatter",
                    "title": "Throughput",
                    "selector": "#plotly-div",
                    "labels": ["v1", "v2"],
                    "series": [
                        { "name": "RPS", "values": [1000, 2400] }
                    ]
                }
            ],
            "raster_fallbacks": [
                {
                    "element": "canvas",
                    "selector": "#raw-canvas",
                    "title": "Custom WebGL Plot",
                    "bounds": { "x": 0, "y": 400, "width": 500, "height": 300 }
                }
            ]
        });

        let html = format!(
            r#"<!doctype html><html><body>
            <canvas id="rev-chart" width="600" height="320"></canvas>
            <div id="hc-container"><svg class="highcharts-root"><rect x="10" y="10" width="20" height="80"/></svg></div>
            <div id="plotly-div"><svg class="main-svg"><rect x="10" y="10" width="20" height="80"/></svg></div>
            <canvas id="raw-canvas" width="500" height="300"></canvas>
            <script type="application/json" {CDP_CHARTS_SCRIPT_ATTR}="1">{payload}</script>
            </body></html>"#
        );

        let res = extract_charts_from_html(&html).expect("extract charts");
        assert_eq!(
            res.total_charts, 4,
            "CDP charts should not be duplicated by SVG"
        );
        assert_eq!(res.total_series, 5);
        assert_eq!(res.total_points, 15);
        assert_eq!(res.total_raster_fallbacks, 1);

        assert_eq!(res.charts[0].source, ChartSource::ChartJs);
        assert_eq!(res.charts[0].chart_type, ChartType::Bar);
        assert_eq!(res.charts[0].unit.as_deref(), Some("USD M"));
        assert_eq!(res.charts[1].source, ChartSource::Echarts);
        assert_eq!(res.charts[1].unit.as_deref(), Some("ms"));
        assert_eq!(res.charts[2].source, ChartSource::Highcharts);
        assert_eq!(res.charts[2].unit.as_deref(), Some("百万円"));
        assert_eq!(res.charts[3].source, ChartSource::Plotly);
        assert_eq!(
            res.raster_fallbacks[0].selector.as_deref(),
            Some("#raw-canvas")
        );
    }

    #[test]
    fn extracts_svg_bar_chart_with_axes_and_reconstructs_values() {
        let html = r##"<!doctype html><html><body>
        <h2>Monthly Sales</h2>
        <svg id="sales-svg" width="400" height="240" viewBox="0 0 400 240">
          <title>Monthly Sales ($)</title>
          <desc>First quarter performance</desc>
          <g class="y-axis">
            <text x="30" y="200">0</text>
            <text x="30" y="100">50</text>
            <text x="30" y="0">100</text>
          </g>
          <g class="x-axis">
            <text x="80" y="220">Jan</text>
            <text x="160" y="220">Feb</text>
            <text x="240" y="220">Mar</text>
          </g>
          <g class="bars">
            <rect x="65" y="120" width="30" height="80" fill="#2563eb"/>
            <rect x="145" y="60" width="30" height="140" fill="#2563eb"/>
            <rect x="225" y="20" width="30" height="180" fill="#2563eb"/>
          </g>
        </svg>
        </body></html>"##;

        let res = extract_charts_from_html(html).expect("extract svg bar");
        assert_eq!(res.total_charts, 1);
        let c = &res.charts[0];
        assert_eq!(c.source, ChartSource::Svg);
        assert_eq!(c.chart_type, ChartType::Bar);
        assert_eq!(c.title.as_deref(), Some("Monthly Sales ($)"));
        assert_eq!(c.subtitle.as_deref(), Some("First quarter performance"));
        assert_eq!(c.heading.as_deref(), Some("Monthly Sales"));
        assert_eq!(c.unit.as_deref(), Some("$"));
        assert_eq!(c.labels, vec!["Jan", "Feb", "Mar"]);
        assert_eq!(c.series.len(), 1);
        assert_eq!(c.series[0].values, vec![Some(40.0), Some(70.0), Some(90.0)]);
    }

    #[test]
    fn extracts_svg_data_attributes_multi_series_and_ignores_tiny_icons() {
        let html = r#"<!doctype html><html><body>
        <svg width="16" height="16" viewBox="0 0 16 16"><path d="M1 1 L15 15"/></svg>
        <svg width="500" height="300">
          <title>Benchmark Comparison (ms)</title>
          <g data-series="Rust">
            <rect x="10" y="80" width="20" height="20" data-label="Small" data-value="12"/>
            <rect x="60" y="60" width="20" height="40" data-label="Large" data-value="45"/>
          </g>
          <g data-series="Python">
            <rect x="35" y="40" width="20" height="60" data-label="Small" data-value="120"/>
            <rect x="85" y="10" width="20" height="90" data-label="Large" data-value="480"/>
          </g>
        </svg>
        </body></html>"#;

        let res = extract_charts_from_html(html).expect("extract svg data attrs");
        assert_eq!(res.total_charts, 1);
        let c = &res.charts[0];
        assert_eq!(c.series.len(), 2);
        assert_eq!(c.series[0].name, "Rust");
        assert_eq!(c.series[0].values, vec![Some(12.0), Some(45.0)]);
        assert_eq!(c.series[1].name, "Python");
        assert_eq!(c.series[1].values, vec![Some(120.0), Some(480.0)]);
        assert_eq!(c.labels, vec!["Small", "Large"]);
    }

    #[test]
    fn extracts_svg_line_chart_and_pie_chart_and_raster_fallbacks() {
        let html = r#"<!doctype html><html><body>
        <h2>Traffic</h2>
        <svg width="300" height="200">
          <title>Visits</title>
          <g class="y-axis">
            <text x="20" y="180">0</text>
            <text x="20" y="80">100</text>
          </g>
          <g class="x-axis">
            <text x="50" y="195">Mon</text>
            <text x="150" y="195">Tue</text>
            <text x="250" y="195">Wed</text>
          </g>
          <polyline points="50,130 150,80 250,105" fill="none" stroke="blue"/>
        </svg>
        <figure>
          <img id="static-chart" src="/img/revenue-graph.png" alt="Quarterly revenue chart" width="640" height="360"/>
          <figcaption>Figure 1: Quarterly revenue breakdown</figcaption>
        </figure>
        <figure>
          <canvas id="unextracted-canvas" aria-label="Live telemetry" width="400" height="200"></canvas>
          <figcaption>Figure 2: Live telemetry stream</figcaption>
        </figure>
        </body></html>"#;

        let res = extract_charts_from_html(html).expect("extract line + fallbacks");
        assert_eq!(res.total_charts, 1);
        assert_eq!(res.charts[0].chart_type, ChartType::Line);
        assert_eq!(
            res.charts[0].series[0].values,
            vec![Some(50.0), Some(100.0), Some(75.0)]
        );
        assert_eq!(res.total_raster_fallbacks, 2);
        assert_eq!(res.raster_fallbacks[0].element, "img");
        assert_eq!(
            res.raster_fallbacks[0].caption.as_deref(),
            Some("Figure 1: Quarterly revenue breakdown")
        );
        assert_eq!(res.raster_fallbacks[1].element, "canvas");
        assert_eq!(
            res.raster_fallbacks[1].title.as_deref(),
            Some("Live telemetry")
        );
    }

    #[test]
    fn renders_markdown_csv_jsonl_and_html() {
        let chart = ExtractedChart {
            index: 1,
            source: ChartSource::ChartJs,
            chart_type: ChartType::Bar,
            title: Some("Sales, Q1".to_owned()),
            subtitle: None,
            heading: None,
            caption: None,
            unit: Some("USD".to_owned()),
            x_axis: Some(ChartAxis {
                title: Some("Month".to_owned()),
                unit: None,
                labels: vec!["Jan".to_owned(), "Feb".to_owned()],
            }),
            y_axis: None,
            labels: vec!["Jan".to_owned(), "Feb".to_owned()],
            legend: vec!["North".to_owned()],
            series: vec![ChartSeries {
                name: "North".to_owned(),
                unit: None,
                values: vec![Some(100.0), Some(150.5)],
                raw_values: vec!["100".to_owned(), "150.5".to_owned()],
                points: vec![],
            }],
            bounds: None,
            selector: Some("#sales".to_owned()),
        };

        let md = render_charts_markdown(std::slice::from_ref(&chart));
        assert!(md.contains("### Chart 1: Sales, Q1 (bar / chart_js)"));
        assert!(md.contains("| Month | North (USD) |"));
        assert!(md.contains("| Jan | 100 |"));
        assert!(md.contains("| Feb | 150.5 |"));

        let csv = render_charts_csv(std::slice::from_ref(&chart));
        assert_eq!(csv, "Month,North (USD)\nJan,100\nFeb,150.5");

        let jsonl = render_charts_jsonl(std::slice::from_ref(&chart));
        let parsed: Value = serde_json::from_str(&jsonl).expect("valid jsonl");
        assert_eq!(parsed["title"], "Sales, Q1");

        let html = render_charts_html(std::slice::from_ref(&chart));
        assert!(html.contains("<caption>Sales, Q1</caption>"));
        assert!(html.contains("<th>North (USD)</th>"));
    }
}
