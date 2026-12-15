//! Stage 7 MCP server. The tool contract is an AST extraction of
//! D4Vinci/Scrapling at commit 95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0.
//! HTTP and CDP execution reuse the integrated Rust libraries. Capabilities
//! not exposed by those libraries report tool-visible typed errors.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rmcp::{
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        DiscoverResult, Implementation, ListToolsResult, MetaObject, PaginatedRequestParams,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    ErrorData as McpError, ServerHandler,
};
use serde_json::{Map, Value};

mod backend;
mod browser_state;
mod extensions;
pub mod http_transport;
pub mod session_manager;
mod validate;
pub use backend::{BackendError, CallLimits, NetworkPolicy, RuntimeBackend};
pub use extensions::extension_tools;
pub use session_manager::{
    AddOptions, SessionLifecycle, SessionManager, SessionManagerError, StartReport,
};

/// Default cache lifetime (1 hour) for the immutable MCP tool catalog and
/// `server/discover` metadata (MCP `2026-07-28` / SEP-2549 `CacheableResult`).
pub const CATALOG_CACHE_TTL_MS: u64 = 3_600_000;

/// Protocol versions supported by this server, including stateless `2026-07-28`
/// alongside legacy `initialize` revisions (`2025-11-25`, `2025-06-18`,
/// `2025-03-26`, `2024-11-05`).
pub const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] = ProtocolVersion::KNOWN_VERSIONS;

/// Fill in any missing MCP `ToolAnnotations` hints (`readOnlyHint`,
/// `destructiveHint`, `idempotentHint`, `openWorldHint`) for the 16 pinned
/// upstream tools without altering `tools.json` (preserving 100% upstream
/// schema parity).
fn complete_tool_annotations(name: &str, annotations: &mut ToolAnnotations) {
    let (read_only, destructive, idempotent, open_world) = match name {
        "browser_open" | "open_request_session" | "close_session" => (false, false, false, true),
        "browser_save_state" | "browser_load_state" | "browser_actions" | "browser_evaluate" => {
            (false, true, false, true)
        }
        "list_sessions" | "browser_network_requests" | "browser_network_request" => {
            (true, false, true, false)
        }
        "make_request" | "browser_fetch" | "session_make_request" => (true, false, false, true),
        "browser_fetch_once" | "browser_extract" | "browser_screenshot" => {
            (true, false, true, true)
        }
        _ => (false, false, false, true),
    };
    annotations.read_only_hint.get_or_insert(read_only);
    annotations.destructive_hint.get_or_insert(destructive);
    annotations.idempotent_hint.get_or_insert(idempotent);
    annotations.open_world_hint.get_or_insert(open_world);
}

/// Tool definitions: the pinned upstream server's live `tools/list` catalog
/// (title, description, input/output JSON Schema and annotations), stored
/// verbatim in `tools.json` and checked by `oracle/runtime_schema_oracle.py`.
pub fn tools() -> &'static [Tool] {
    static CATALOG: OnceLock<Vec<Tool>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let definitions: Vec<Value> =
            serde_json::from_str(include_str!("tools.json")).expect("fixed MCP tool contract JSON");
        assert_eq!(definitions.len(), 16, "pinned MCP contract changed");
        definitions
            .into_iter()
            .map(|entry| {
                let object = |key: &str| -> Option<Map<String, Value>> {
                    entry.get(key).and_then(Value::as_object).cloned()
                };
                let name = entry["name"].as_str().expect("tool name").to_string();
                let title = entry["title"].as_str().expect("title").to_string();
                let description = entry["description"]
                    .as_str()
                    .expect("description")
                    .to_string();
                let mut annotations: ToolAnnotations = entry
                    .get("annotations")
                    .map(|val| serde_json::from_value(val.clone()).expect("tool annotations"))
                    .unwrap_or_default();
                complete_tool_annotations(&name, &mut annotations);
                let mut tool = Tool::new(
                    name,
                    description,
                    Arc::new(object("inputSchema").expect("input schema")),
                )
                .with_title(title)
                .with_annotations(annotations);
                if let Some(output) = object("outputSchema") {
                    tool = tool.with_raw_output_schema(Arc::new(output));
                }
                tool
            })
            .collect()
    })
}

/// Full MCP tool catalog exposed by the server: upstream's 16 pinned tools
/// plus RustScrapling-native extension tools, sorted in deterministic
/// canonical lexicographical order by tool name to maximize LLM prompt-cache hits.
pub fn all_tools() -> &'static [Tool] {
    static ALL: OnceLock<Vec<Tool>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut combined = tools().to_vec();
        combined.extend(extension_tools().iter().cloned());
        combined.sort_by(|a, b| a.name.as_ref().cmp(b.name.as_ref()));
        combined
    })
}

/// Cached `ListToolsResult` for zero-rebuild `tools/list` responses with
/// deterministic canonical ordering and MCP `2026-07-28` `CacheableResult`
/// metadata (`ttlMs`, `cacheScope: "public"`, `_meta`).
pub fn list_tools_result() -> &'static ListToolsResult {
    static RESULT: OnceLock<ListToolsResult> = OnceLock::new();
    RESULT.get_or_init(|| {
        let catalog = all_tools();
        let mut result = ListToolsResult::with_all_items(catalog.to_vec())
            .with_ttl_ms(CATALOG_CACHE_TTL_MS)
            .with_cache_scope(CacheScope::Public);
        let mut meta = MetaObject::new();
        meta.insert(
            "io.rustscrapling/catalogOrder".to_owned(),
            Value::String("canonical".to_owned()),
        );
        meta.insert(
            "io.rustscrapling/toolCount".to_owned(),
            Value::from(catalog.len()),
        );
        result.meta = Some(meta);
        result
    })
}

fn server_config() -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new(
            "rustscrapling-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "RustScrapling MCP: HTTP, browser fetching and sessions are available; unsupported browser actions return typed errors. Check isError before relying on results.",
        )
}

/// Cached `DiscoverResult` for stateless `server/discover` RPC responses
/// (MCP `2026-07-28`), exposing supported protocol versions, server info,
/// capabilities, cache hints, and deterministic tool catalog metadata without
/// requiring a prior `initialize` handshake.
pub fn discover_result() -> &'static DiscoverResult {
    static DISCOVER: OnceLock<DiscoverResult> = OnceLock::new();
    DISCOVER.get_or_init(|| {
        let mut result =
            DiscoverResult::from_server_info(SUPPORTED_PROTOCOL_VERSIONS.to_vec(), server_config())
                .with_ttl_ms(CATALOG_CACHE_TTL_MS)
                .with_cache_scope(CacheScope::Public);
        let catalog = all_tools();
        let names: Vec<Value> = catalog
            .iter()
            .map(|t| Value::String(t.name.as_ref().to_owned()))
            .collect();
        let mut tools_meta = Map::new();
        tools_meta.insert("count".to_owned(), Value::from(catalog.len()));
        tools_meta.insert("upstreamCount".to_owned(), Value::from(tools().len()));
        tools_meta.insert(
            "extensionCount".to_owned(),
            Value::from(extension_tools().len()),
        );
        tools_meta.insert("order".to_owned(), Value::String("canonical".to_owned()));
        tools_meta.insert("names".to_owned(), Value::Array(names));
        result.meta.get_or_insert_with(MetaObject::new).insert(
            "io.rustscrapling/tools".to_owned(),
            Value::Object(tools_meta),
        );
        result
    })
}

fn discover_json_str() -> &'static str {
    static JSON: OnceLock<String> = OnceLock::new();
    JSON.get_or_init(|| {
        serde_json::to_string(discover_result()).expect("serialize server/discover")
    })
    .as_str()
}

/// Pre-serialized JSON string of the `server/discover` response payload (zero-copy `OnceLock` cache).
pub fn discover_json() -> Cow<'static, str> {
    Cow::Borrowed(discover_json_str())
}

/// Pre-serialized UTF-8 JSON bytes of the `tools/list` response payload.
pub fn list_tools_json_bytes() -> &'static [u8] {
    list_tools_json_str().as_bytes()
}

fn list_tools_json_str() -> &'static str {
    static JSON: OnceLock<String> = OnceLock::new();
    JSON.get_or_init(|| serde_json::to_string(list_tools_result()).expect("serialize tools/list"))
        .as_str()
}

/// Pre-serialized JSON string of the `tools/list` response payload (zero-copy `OnceLock` cache).
pub fn list_tools_json() -> Cow<'static, str> {
    Cow::Borrowed(list_tools_json_str())
}

/// O(1) lookup of a static tool definition by name.
pub fn tool_by_name(name: &str) -> Option<&'static Tool> {
    compiled_catalog()
        .by_name
        .get(name)
        .map(|&idx| &all_tools()[idx])
}

#[doc(hidden)]
pub mod bench_support {
    use rmcp::model::CallToolResult;
    use serde_json::{Map, Value};

    use crate::{extensions, validate, BackendError};

    pub fn validate_browser_stealth(args: &Map<String, Value>) -> Result<(), BackendError> {
        validate::validate(args, validate::ConfigModel::Stealth)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn format_auto_fetch_output(
        url: &str,
        final_url: &str,
        status: u16,
        tier: &str,
        title: Option<&str>,
        markdown: &str,
        mode: &str,
        section_query: Option<&str>,
        max_chars: Option<usize>,
        wrap_untrusted: bool,
    ) -> Result<CallToolResult, BackendError> {
        extensions::format_auto_fetch_output(
            url,
            final_url,
            status,
            tier,
            title,
            markdown,
            mode,
            section_query,
            max_chars,
            wrap_untrusted,
        )
    }

    pub fn sanitize_control_chars(chunk: String) -> String {
        crate::sanitize_control_chars(chunk)
    }

    pub fn frame_structured_response(value: Value) -> CallToolResult {
        crate::structured_json_result(value)
    }
}

#[inline]
fn is_disallowed_c0(b: u8) -> bool {
    b < 0x20 && b != b'\t' && b != b'\n' && b != b'\r'
}

/// Remove disallowed C0 control characters (`0x00..=0x08`, `0x0b`, `0x0c`,
/// `0x0e..=0x1f`) in a single byte scan. Clean chunks return zero-copy with
/// zero allocations; dirty chunks copy clean slices in bulk without UTF-8 re-validation.
pub fn sanitize_control_chars(chunk: String) -> String {
    let bytes = chunk.as_bytes();
    let Some(first_bad) = bytes.iter().position(|&b| is_disallowed_c0(b)) else {
        return chunk;
    };
    let mut out = String::with_capacity(bytes.len());
    out.push_str(&chunk[..first_bad]);
    let mut start = first_bad + 1;
    let mut i = start;
    while i < bytes.len() {
        if is_disallowed_c0(bytes[i]) {
            if i > start {
                out.push_str(&chunk[start..i]);
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push_str(&chunk[start..]);
    }
    out
}

/// Estimate the serialized JSON byte size of a `Value` to pre-size output buffers
/// and avoid repeated `Vec` reallocations on large Markdown/JSON payloads.
fn estimate_json_size(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len() + (s.len() >> 3) + 16,
        Value::Array(items) => {
            let mut total = 2 + items.len();
            for item in items {
                total += estimate_json_size(item);
            }
            total
        }
        Value::Object(map) => {
            let mut total = 2 + map.len() * 4;
            for (k, v) in map {
                total += k.len() + 2 + estimate_json_size(v);
            }
            total
        }
    }
}

/// Build a structured `CallToolResult` using a single pre-sized serialization buffer.
pub(crate) fn structured_json_result(value: Value) -> CallToolResult {
    let mut buf = Vec::with_capacity(estimate_json_size(&value));
    serde_json::to_writer(&mut buf, &value).expect("serialize structured tool result");
    let text = String::from_utf8(buf).expect("serde_json emits valid utf-8");
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    result
}

#[derive(Clone, Copy)]
enum SchemaType {
    String,
    Integer,
    Number,
    Boolean,
    Object,
    Array,
    Null,
    Invalid,
}

impl SchemaType {
    fn parse(kind: &str) -> Self {
        match kind {
            "string" => Self::String,
            "integer" => Self::Integer,
            "number" => Self::Number,
            "boolean" => Self::Boolean,
            "object" => Self::Object,
            "array" => Self::Array,
            "null" => Self::Null,
            _ => Self::Invalid,
        }
    }

    #[inline]
    fn matches(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Integer => value.as_i64().is_some() || value.as_u64().is_some(),
            Self::Number => value.is_number(),
            Self::Boolean => value.is_boolean(),
            Self::Object => value.is_object(),
            Self::Array => value.is_array(),
            Self::Null => value.is_null(),
            Self::Invalid => false,
        }
    }
}

enum AdditionalProps {
    Allow,
    Forbid,
    Schema(Box<CompiledSchema>),
}

struct CompiledSchema {
    always_false: bool,
    ref_target: Option<Box<CompiledSchema>>,
    const_value: Option<Value>,
    any_of: Option<Box<[CompiledSchema]>>,
    one_of: Option<Box<[CompiledSchema]>>,
    one_of_discriminator: Option<(String, HashMap<String, usize>)>,
    kind: Option<SchemaType>,
    enum_values: Option<Box<[Value]>>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    exclusive_minimum: Option<f64>,
    exclusive_maximum: Option<f64>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    unique_items: bool,
    items: Option<Box<CompiledSchema>>,
    required: Option<Box<[String]>>,
    properties: Option<HashMap<String, CompiledSchema>>,
    additional: AdditionalProps,
}

impl CompiledSchema {
    fn compile_map(schema: &Map<String, Value>, root: &Map<String, Value>) -> Self {
        let mut ref_target = None;
        let mut always_false = false;
        let has_sibling_rules = schema.keys().any(|k| {
            matches!(
                k.as_str(),
                "const"
                    | "anyOf"
                    | "oneOf"
                    | "type"
                    | "enum"
                    | "minimum"
                    | "maximum"
                    | "exclusiveMinimum"
                    | "exclusiveMaximum"
                    | "minLength"
                    | "maxLength"
                    | "minItems"
                    | "maxItems"
                    | "uniqueItems"
                    | "items"
                    | "required"
                    | "properties"
                    | "additionalProperties"
            )
        });

        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            match resolve_pointer_in_map(reference, root) {
                Some(target) => {
                    let compiled = Self::compile_value(target, root);
                    if !has_sibling_rules {
                        return compiled;
                    }
                    ref_target = Some(Box::new(compiled));
                }
                None => {
                    always_false = true;
                }
            }
        }

        let one_of: Option<Box<[CompiledSchema]>> = schema
            .get("oneOf")
            .and_then(Value::as_array)
            .map(|branches| {
                branches
                    .iter()
                    .map(|b| Self::compile_value(b, root))
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            });

        let one_of_discriminator = one_of.as_deref().and_then(build_type_discriminator);

        let additional = match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => AdditionalProps::Forbid,
            Some(extra) if extra.is_object() => {
                AdditionalProps::Schema(Box::new(Self::compile_value(extra, root)))
            }
            _ => AdditionalProps::Allow,
        };

        Self {
            always_false,
            ref_target,
            const_value: schema.get("const").cloned(),
            any_of: schema
                .get("anyOf")
                .and_then(Value::as_array)
                .map(|branches| {
                    branches
                        .iter()
                        .map(|b| Self::compile_value(b, root))
                        .collect::<Vec<_>>()
                        .into_boxed_slice()
                }),
            one_of,
            one_of_discriminator,
            kind: schema
                .get("type")
                .and_then(Value::as_str)
                .map(SchemaType::parse),
            enum_values: schema
                .get("enum")
                .and_then(Value::as_array)
                .map(|vals| vals.clone().into_boxed_slice()),
            minimum: schema.get("minimum").and_then(Value::as_f64),
            maximum: schema.get("maximum").and_then(Value::as_f64),
            exclusive_minimum: schema.get("exclusiveMinimum").and_then(Value::as_f64),
            exclusive_maximum: schema.get("exclusiveMaximum").and_then(Value::as_f64),
            min_length: schema.get("minLength").and_then(Value::as_u64),
            max_length: schema.get("maxLength").and_then(Value::as_u64),
            min_items: schema.get("minItems").and_then(Value::as_u64),
            max_items: schema.get("maxItems").and_then(Value::as_u64),
            unique_items: schema.get("uniqueItems") == Some(&Value::Bool(true)),
            items: schema
                .get("items")
                .map(|item| Box::new(Self::compile_value(item, root))),
            required: schema.get("required").and_then(Value::as_array).map(|req| {
                req.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            }),
            properties: schema
                .get("properties")
                .and_then(Value::as_object)
                .map(|props| {
                    props
                        .iter()
                        .map(|(k, v)| (k.clone(), Self::compile_value(v, root)))
                        .collect()
                }),
            additional,
        }
    }

    fn compile_value(schema: &Value, root: &Map<String, Value>) -> Self {
        match schema.as_object() {
            Some(map) => Self::compile_map(map, root),
            None => Self {
                always_false: false,
                ref_target: None,
                const_value: None,
                any_of: None,
                one_of: None,
                one_of_discriminator: None,
                kind: None,
                enum_values: None,
                minimum: None,
                maximum: None,
                exclusive_minimum: None,
                exclusive_maximum: None,
                min_length: None,
                max_length: None,
                min_items: None,
                max_items: None,
                unique_items: false,
                items: None,
                required: None,
                properties: None,
                additional: AdditionalProps::Allow,
            },
        }
    }

    fn matches(&self, value: &Value) -> bool {
        if self.always_false {
            return false;
        }
        if let Some(target) = &self.ref_target {
            if !target.matches(value) {
                return false;
            }
        }
        if let Some(expected) = &self.const_value {
            if value != expected {
                return false;
            }
        }
        if let Some(branches) = &self.any_of {
            if !branches.iter().any(|branch| branch.matches(value)) {
                return false;
            }
        }
        if let Some(branches) = &self.one_of {
            if let Some((disc_key, disc_map)) = &self.one_of_discriminator {
                let Some(tag) = value
                    .as_object()
                    .and_then(|obj| obj.get(disc_key))
                    .and_then(Value::as_str)
                else {
                    return false;
                };
                let Some(&idx) = disc_map.get(tag) else {
                    return false;
                };
                if !branches[idx].matches(value) {
                    return false;
                }
            } else if branches
                .iter()
                .filter(|branch| branch.matches(value))
                .count()
                != 1
            {
                return false;
            }
        }
        if let Some(kind) = self.kind {
            if !kind.matches(value) {
                return false;
            }
        }
        if let Some(values) = &self.enum_values {
            if !values.contains(value) {
                return false;
            }
        }
        if self.minimum.is_some()
            || self.maximum.is_some()
            || self.exclusive_minimum.is_some()
            || self.exclusive_maximum.is_some()
        {
            if let Some(number) = value.as_f64() {
                if self.minimum.is_some_and(|min| number < min)
                    || self.maximum.is_some_and(|max| number > max)
                    || self.exclusive_minimum.is_some_and(|min| number <= min)
                    || self.exclusive_maximum.is_some_and(|max| number >= max)
                {
                    return false;
                }
            }
        }
        if self.min_length.is_some() || self.max_length.is_some() {
            if let Some(text) = value.as_str() {
                let length = if text.is_ascii() {
                    text.len() as u64
                } else {
                    text.chars().count() as u64
                };
                if self.min_length.is_some_and(|min| length < min)
                    || self.max_length.is_some_and(|max| length > max)
                {
                    return false;
                }
            }
        }
        if let Some(items) = value.as_array() {
            let count = items.len() as u64;
            if self.min_items.is_some_and(|min| count < min)
                || self.max_items.is_some_and(|max| count > max)
            {
                return false;
            }
            if self.unique_items
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| items[..i].contains(item))
            {
                return false;
            }
            if let Some(item_schema) = &self.items {
                if !items.iter().all(|item| item_schema.matches(item)) {
                    return false;
                }
            }
        }
        if let Some(obj) = value.as_object() {
            if let Some(required) = &self.required {
                if required.iter().any(|name| !obj.contains_key(name)) {
                    return false;
                }
            }
            let props = self.properties.as_ref();
            for (name, field_value) in obj {
                match props.and_then(|p| p.get(name)) {
                    Some(field_schema) => {
                        if !field_schema.matches(field_value) {
                            return false;
                        }
                    }
                    None => match &self.additional {
                        AdditionalProps::Forbid => return false,
                        AdditionalProps::Schema(extra) if !extra.matches(field_value) => {
                            return false
                        }
                        _ => {}
                    },
                }
            }
        }
        true
    }
}

/// Detect a discriminated `oneOf` where every branch is an object schema requiring
/// `"type"` to equal a distinct string `const`. Enables O(1) branch dispatch instead
/// of scanning all branches on every item.
fn build_type_discriminator(
    branches: &[CompiledSchema],
) -> Option<(String, HashMap<String, usize>)> {
    if branches.len() < 2 {
        return None;
    }
    let mut map = HashMap::with_capacity(branches.len());
    for (idx, branch) in branches.iter().enumerate() {
        if branch.always_false || branch.ref_target.is_some() {
            return None;
        }
        let has_req_type = branch
            .required
            .as_deref()
            .is_some_and(|req| req.iter().any(|r| r == "type"));
        if !has_req_type {
            return None;
        }
        let tag = branch
            .properties
            .as_ref()?
            .get("type")?
            .const_value
            .as_ref()?
            .as_str()?;
        if map.insert(tag.to_owned(), idx).is_some() {
            return None;
        }
    }
    Some(("type".to_owned(), map))
}

struct CompiledTool {
    input_schema: Arc<Map<String, Value>>,
    output_schema: Option<Arc<Map<String, Value>>>,
    required: Box<[String]>,
    properties: HashMap<String, CompiledSchema>,
    allow_no_sandbox: bool,
    output: Option<CompiledSchema>,
}

impl CompiledTool {
    fn from_tool(tool: &Tool) -> Self {
        let root = tool.input_schema.as_ref();
        let fields = root
            .get("properties")
            .and_then(Value::as_object)
            .expect("schema properties");
        let required = root
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().expect("required name").to_owned())
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })
            .unwrap_or_default();
        let properties = fields
            .iter()
            .map(|(k, v)| (k.clone(), CompiledSchema::compile_value(v, root)))
            .collect();
        let output = tool
            .output_schema
            .as_ref()
            .map(|schema| CompiledSchema::compile_map(schema.as_ref(), schema.as_ref()));
        Self {
            input_schema: Arc::clone(&tool.input_schema),
            output_schema: tool.output_schema.clone(),
            required,
            properties,
            allow_no_sandbox: matches!(tool.name.as_ref(), "browser_open" | "browser_fetch_once"),
            output,
        }
    }

    fn validate_args(&self, arguments: &Map<String, Value>) -> Result<(), String> {
        for name in &self.required {
            if !arguments.contains_key(name) {
                return Err(format!("missing required argument '{name}'"));
            }
        }
        for (name, value) in arguments {
            if self.allow_no_sandbox && name == "no_sandbox" {
                if !value.is_boolean() && !value.is_null() {
                    return Err("invalid value for argument 'no_sandbox'".into());
                }
                continue;
            }
            let Some(schema) = self.properties.get(name) else {
                return Err(format!("unknown argument '{name}'"));
            };
            if !schema.matches(value) {
                return Err(format!("invalid value for argument '{name}'"));
            }
        }
        Ok(())
    }

    #[inline]
    fn validate_output(&self, value: &Value) -> bool {
        match &self.output {
            Some(schema) => schema.matches(value),
            None => true,
        }
    }
}

struct CompiledCatalog {
    by_name: HashMap<&'static str, usize>,
    tools: Box<[CompiledTool]>,
}

fn compiled_catalog() -> &'static CompiledCatalog {
    static COMPILED: OnceLock<CompiledCatalog> = OnceLock::new();
    COMPILED.get_or_init(|| {
        let catalog = all_tools();
        let mut by_name = HashMap::with_capacity(catalog.len());
        let mut compiled = Vec::with_capacity(catalog.len());
        for (idx, tool) in catalog.iter().enumerate() {
            by_name.insert(tool.name.as_ref(), idx);
            compiled.push(CompiledTool::from_tool(tool));
        }
        CompiledCatalog {
            by_name,
            tools: compiled.into_boxed_slice(),
        }
    })
}

fn compiled_tool_by_name(name: &str) -> Option<&'static CompiledTool> {
    let catalog = compiled_catalog();
    catalog.by_name.get(name).map(|&idx| &catalog.tools[idx])
}

/// Resolve a `#/...` JSON Pointer directly against a root `Map<String, Value>`
/// without cloning the root object or allocating a temporary pointer string.
fn resolve_pointer_in_map<'a>(reference: &str, root: &'a Map<String, Value>) -> Option<&'a Value> {
    let path = reference.strip_prefix("#/")?;
    let mut parts = path.split('/');
    let first = unescape_json_pointer(parts.next()?);
    let mut current = root.get(first.as_ref())?;
    for segment in parts {
        let token = unescape_json_pointer(segment);
        current = match current {
            Value::Object(map) => map.get(token.as_ref())?,
            Value::Array(arr) => arr.get(token.as_ref().parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn unescape_json_pointer(segment: &str) -> Cow<'_, str> {
    if !segment.contains('~') {
        Cow::Borrowed(segment)
    } else {
        Cow::Owned(segment.replace("~1", "/").replace("~0", "~"))
    }
}

/// Validate in-process before any backend receives an argument. Supports
/// the JSON Schema subset emitted by upstream's Pydantic models, including
/// local `$ref`/`$defs`, `const`, discriminated `oneOf` and exclusive bounds.
pub fn validate_args(tool: &Tool, arguments: &Map<String, Value>) -> Result<(), String> {
    if let Some(compiled) = compiled_tool_by_name(tool.name.as_ref()) {
        if Arc::ptr_eq(&tool.input_schema, &compiled.input_schema) {
            return compiled.validate_args(arguments);
        }
    }
    let root = tool.input_schema.as_ref();
    let fields = root
        .get("properties")
        .and_then(Value::as_object)
        .expect("schema properties");
    if let Some(required) = root.get("required").and_then(Value::as_array) {
        for name in required {
            let name = name.as_str().expect("required name");
            if !arguments.contains_key(name) {
                return Err(format!("missing required argument '{name}'"));
            }
        }
    }
    let allow_no_sandbox = matches!(tool.name.as_ref(), "browser_open" | "browser_fetch_once");
    for (name, value) in arguments {
        if allow_no_sandbox && name == "no_sandbox" {
            if !value.is_boolean() && !value.is_null() {
                return Err("invalid value for argument 'no_sandbox'".into());
            }
            continue;
        }
        let Some(schema) = fields.get(name) else {
            return Err(format!("unknown argument '{name}'"));
        };
        if !matches_schema(value, schema, root) {
            return Err(format!("invalid value for argument '{name}'"));
        }
    }
    Ok(())
}

/// Validate a structured tool result against the tool's output schema.
pub fn validate_output(tool: &Tool, value: &Value) -> bool {
    if let Some(compiled) = compiled_tool_by_name(tool.name.as_ref()) {
        if match (&tool.output_schema, &compiled.output_schema) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        } {
            return compiled.validate_output(value);
        }
    }
    match &tool.output_schema {
        Some(schema) => matches_schema_map(value, schema.as_ref(), schema.as_ref()),
        None => true,
    }
}

fn resolve<'a>(schema: &'a Value, root: &'a Map<String, Value>) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            resolve_pointer_in_map(reference, root).map_or(schema, |target| resolve(target, root))
        }
        None => schema,
    }
}

fn matches_schema(value: &Value, schema: &Value, root: &Map<String, Value>) -> bool {
    match schema.as_object() {
        Some(map) => matches_schema_map(value, map, root),
        None => true,
    }
}

fn matches_schema_map(
    value: &Value,
    schema: &Map<String, Value>,
    root: &Map<String, Value>,
) -> bool {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(target) = resolve_pointer_in_map(reference, root) else {
            return false;
        };
        let resolved = resolve(target, root);
        if !matches_schema(value, resolved, root) {
            return false;
        }
    }
    if let Some(expected) = schema.get("const") {
        if value != expected {
            return false;
        }
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if !branches
            .iter()
            .any(|branch| matches_schema(value, branch, root))
        {
            return false;
        }
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        if branches
            .iter()
            .filter(|branch| matches_schema(value, branch, root))
            .count()
            != 1
        {
            return false;
        }
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        if !SchemaType::parse(kind).matches(value) {
            return false;
        }
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if !values.contains(value) {
            return false;
        }
    }
    if let Some(number) = value.as_f64() {
        let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
        if bound("minimum").is_some_and(|min| number < min)
            || bound("maximum").is_some_and(|max| number > max)
            || bound("exclusiveMinimum").is_some_and(|min| number <= min)
            || bound("exclusiveMaximum").is_some_and(|max| number >= max)
        {
            return false;
        }
    }
    let min_len = schema.get("minLength").and_then(Value::as_u64);
    let max_len = schema.get("maxLength").and_then(Value::as_u64);
    if min_len.is_some() || max_len.is_some() {
        if let Some(text) = value.as_str() {
            let length = if text.is_ascii() {
                text.len() as u64
            } else {
                text.chars().count() as u64
            };
            if min_len.is_some_and(|min| length < min) || max_len.is_some_and(|max| length > max) {
                return false;
            }
        }
    }
    if let Some(items) = value.as_array() {
        let count = items.len() as u64;
        if schema
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|min| count < min)
            || schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .is_some_and(|max| count > max)
        {
            return false;
        }
        if schema.get("uniqueItems") == Some(&Value::Bool(true))
            && items
                .iter()
                .enumerate()
                .any(|(i, item)| items[..i].contains(item))
        {
            return false;
        }
        if let Some(item_schema) = schema.get("items") {
            if !items
                .iter()
                .all(|item| matches_schema(item, item_schema, root))
            {
                return false;
            }
        }
    }
    if let Some(obj) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            if required
                .iter()
                .any(|name| name.as_str().is_some_and(|s| !obj.contains_key(s)))
            {
                return false;
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        let additional = schema.get("additionalProperties");
        for (name, field_value) in obj {
            match properties.and_then(|properties| properties.get(name)) {
                Some(field_schema) => {
                    if !matches_schema(field_value, field_schema, root) {
                        return false;
                    }
                }
                None => match additional {
                    Some(Value::Bool(false)) => return false,
                    Some(extra)
                        if extra.is_object() && !matches_schema(field_value, extra, root) =>
                    {
                        return false
                    }
                    _ => {}
                },
            }
        }
    }
    true
}

fn typed_error(kind: &str, message: &str, hint: &str) -> CallToolResult {
    typed_error_with_context(kind, message, hint, None, None)
}

fn typed_error_with_context(
    kind: &str,
    message: &str,
    hint: &str,
    status: Option<u16>,
    final_url: Option<&str>,
) -> CallToolResult {
    let cap = 64 + kind.len() + message.len() + hint.len() + final_url.map_or(0, str::len);
    let mut buf = Vec::with_capacity(cap);
    buf.extend_from_slice(br#"{"error":{"hint":"#);
    let _ = serde_json::to_writer(&mut buf, hint);
    buf.extend_from_slice(br#","kind":"#);
    let _ = serde_json::to_writer(&mut buf, kind);
    buf.extend_from_slice(br#","message":"#);
    let _ = serde_json::to_writer(&mut buf, message);
    if let Some(status) = status {
        buf.extend_from_slice(br#","status":"#);
        let _ = serde_json::to_writer(&mut buf, &status);
    }
    if let Some(final_url) = final_url {
        buf.extend_from_slice(br#","final_url":"#);
        let _ = serde_json::to_writer(&mut buf, final_url);
    }
    buf.extend_from_slice(b"}}");
    let text = String::from_utf8(buf).expect("serde_json emits valid utf-8");
    CallToolResult::error(vec![ContentBlock::text(text)])
}

#[derive(Clone)]
pub struct RustScraplingMcp {
    backend: std::sync::Arc<RuntimeBackend>,
}

impl Default for RustScraplingMcp {
    fn default() -> Self {
        Self {
            backend: std::sync::Arc::new(RuntimeBackend::new()),
        }
    }
}

impl RustScraplingMcp {
    /// Shared runtime for all requests received by a single MCP server process.
    pub fn with_backend(backend: std::sync::Arc<RuntimeBackend>) -> Self {
        Self { backend }
    }

    pub async fn execute_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, McpError> {
        let Some(compiled) = compiled_tool_by_name(name) else {
            return Err(McpError::invalid_params(
                format!("unknown MCP tool '{name}'"),
                None,
            ));
        };
        // Upstream `validate`/`validate_fetch` refuse the removed `capture_xhr`
        // option before anything else, with a message that names its
        // replacement; the input schema only knows it as an unknown key.
        if validate::validates_fetch_options(name) {
            if let Err(error) = validate::reject_removed_fetch_option(&arguments) {
                return Ok(typed_error(&error.kind, &error.message, &error.hint));
            }
        }
        if let Err(reason) = compiled.validate_args(&arguments) {
            return Ok(typed_error(
                "invalid_arguments",
                &reason,
                "Check tools/list inputSchema",
            ));
        }
        Ok(match self.backend.call(name, arguments).await {
            Ok(result) => {
                // Never hand clients structured data that contradicts the
                // advertised outputSchema; report it as an internal error.
                match &result.structured_content {
                    Some(value) if !compiled.validate_output(value) => typed_error(
                        "internal",
                        "structured result does not match the tool outputSchema",
                        "Report this as a RustScrapling bug",
                    ),
                    _ => result,
                }
            }
            Err(error) => typed_error_with_context(
                &error.kind,
                &error.message,
                &error.hint,
                error.status,
                error.final_url.as_deref(),
            ),
        })
    }
}

/// Called by `rustscrapling mcp` and the standalone debug binary.
pub async fn serve_stdio(server: RustScraplingMcp) -> Result<(), Box<dyn std::error::Error>> {
    use rmcp::ServiceExt;
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

impl ServerHandler for RustScraplingMcp {
    fn get_info(&self) -> ServerConfig {
        server_config()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, McpError> {
        Ok(discover_result().clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(list_tools_result().clone())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tool_by_name(name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.execute_tool(&request.name, request.arguments.unwrap_or_default())
            .await
            .map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_tools_list_and_lookup_match_catalog() {
        let result = list_tools_result();
        let expected = serde_json::to_string(result).unwrap();
        assert_eq!(list_tools_json().as_ref(), expected);
        assert_eq!(list_tools_json_bytes(), expected.as_bytes());
        assert_eq!(result.ttl_ms, Some(CATALOG_CACHE_TTL_MS));
        assert_eq!(result.cache_scope, Some(CacheScope::Public));
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|m| m.get("io.rustscrapling/catalogOrder"))
                .and_then(Value::as_str),
            Some("canonical")
        );
        // Verify deterministic canonical lexicographical ordering.
        let names: Vec<&str> = result.tools.iter().map(|t| t.name.as_ref()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(
            names, sorted,
            "tools/list must be in canonical sorted order"
        );
        for tool in all_tools() {
            let found = tool_by_name(tool.name.as_ref()).expect("tool_by_name must find all tools");
            assert_eq!(found.name, tool.name);
            let ann = tool
                .annotations
                .as_ref()
                .expect("every tool must declare ToolAnnotations");
            assert!(ann.read_only_hint.is_some(), "{} readOnlyHint", tool.name);
            assert!(
                ann.destructive_hint.is_some(),
                "{} destructiveHint",
                tool.name
            );
            assert!(
                ann.idempotent_hint.is_some(),
                "{} idempotentHint",
                tool.name
            );
            assert!(ann.open_world_hint.is_some(), "{} openWorldHint", tool.name);
        }
        assert!(tool_by_name("nonexistent_tool").is_none());
        // Verify browser_actions oneOf compiled to an O(1) type discriminator.
        let actions = compiled_tool_by_name("browser_actions").unwrap();
        let item_schema = actions.properties["actions"].items.as_deref().unwrap();
        assert_eq!(
            item_schema
                .one_of_discriminator
                .as_ref()
                .map(|(_, m)| m.len()),
            Some(12)
        );
    }

    #[test]
    fn sanitize_control_chars_is_zero_copy_on_clean_and_strips_c0() {
        let clean = String::from("hello\tworld\n日本語\r\n");
        let ptr = clean.as_ptr();
        let out = sanitize_control_chars(clean);
        assert_eq!(out.as_ptr(), ptr);
        assert_eq!(out, "hello\tworld\n日本語\r\n");

        let dirty = String::from("a\x00b\x07c\x0bd\x1fe\t\n\r日本語\x01");
        assert_eq!(sanitize_control_chars(dirty), "abcde\t\n\r日本語");
    }

    #[test]
    fn pinned_catalog_has_all_tools_and_documented_parameters() {
        let all = tools();
        assert_eq!(all.len(), 16);
        for tool in all {
            assert!(
                !tool.description.as_deref().unwrap_or("").is_empty(),
                "{}",
                tool.name
            );
            assert!(!tool.description.as_deref().unwrap_or("").contains(":param"));
            for (param, schema) in tool.input_schema["properties"].as_object().unwrap() {
                assert!(
                    !schema["description"].as_str().unwrap_or("").is_empty(),
                    "{}.{}",
                    tool.name,
                    param
                );
            }
        }
        let make_request = all.iter().find(|t| t.name == "make_request").unwrap();
        assert_eq!(make_request.input_schema["required"], json!(["url"]));
        assert_eq!(
            make_request.input_schema["properties"]["method"]["default"],
            "GET"
        );
        assert_eq!(
            make_request.input_schema["properties"]["method"]["enum"],
            json!(["GET", "POST", "PUT", "DELETE"])
        );
        assert_eq!(
            make_request.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        let browser = all.iter().find(|t| t.name == "browser_fetch").unwrap();
        assert_eq!(
            browser.input_schema["required"],
            json!(["url", "session_id"])
        );
        let actions = all.iter().find(|t| t.name == "browser_actions").unwrap();
        assert_eq!(
            actions.input_schema["properties"]["actions"]["items"]["oneOf"]
                .as_array()
                .unwrap()
                .len(),
            12
        );
        assert_eq!(
            actions.annotations.as_ref().unwrap().destructive_hint,
            Some(true)
        );
        let screenshot = all.iter().find(|t| t.name == "browser_screenshot").unwrap();
        assert_eq!(
            screenshot.input_schema["properties"]["quality"]["anyOf"][0]["maximum"],
            100
        );
        let network = all
            .iter()
            .find(|t| t.name == "browser_network_request")
            .unwrap();
        assert_eq!(
            network.input_schema["properties"]["part"]["enum"],
            json!([
                "summary",
                "request_headers",
                "request_body",
                "response_headers",
                "response_body"
            ])
        );
    }

    #[test]
    fn validates_required_enums_types_and_bounds() {
        let tool = tools()
            .iter()
            .find(|t| t.name == "browser_network_requests")
            .unwrap();
        assert!(validate_args(
            tool,
            &serde_json::from_value(json!({"session_id":"s", "limit": 200})).unwrap()
        )
        .is_ok());
        assert!(validate_args(
            tool,
            &serde_json::from_value(json!({"session_id":"s", "limit": 201})).unwrap()
        )
        .is_err());
        assert!(validate_args(
            tool,
            &serde_json::from_value(json!({"session_id":"s", "after_id": -1})).unwrap()
        )
        .is_err());
        assert!(validate_args(tool, &Map::new()).is_err());
        assert!(validate_args(
            tool,
            &serde_json::from_value(json!({"session_id":"s", "unexpected":true})).unwrap()
        )
        .is_err());
        let actions = tools()
            .iter()
            .find(|t| t.name == "browser_actions")
            .unwrap();
        assert!(validate_args(
            actions,
            &serde_json::from_value(json!({
                "session_id": "s", "actions": [{"type":"wait_time", "milliseconds":250}]
            }))
            .unwrap()
        )
        .is_ok());
        assert!(validate_args(
            actions,
            &serde_json::from_value(json!({
                "session_id": "s", "actions": [{"type":"wait_time", "milliseconds":-1}]
            }))
            .unwrap()
        )
        .is_err());
        assert!(validate_args(
            actions,
            &serde_json::from_value(json!({
                "session_id": "s", "actions": [{"type":"unknown"}]
            }))
            .unwrap()
        )
        .is_err());
    }
}
