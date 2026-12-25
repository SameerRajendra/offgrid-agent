//! Guardrails for MCP tools, driven by `configs/mcp-policy/<server>.toml`:
//! compact schemas (shorter prompts), argument validation against the real
//! schema, forbidden parameters, bulk caps, attachment paths through the
//! allowed roots, per-call tier escalation and warnings for the approval card.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{AllowedRoots, RiskTier};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerPolicy {
    /// Parameters removed from every schema and refused when set (e.g. `skipReview`).
    #[serde(default)]
    pub forbid_params: Vec<String>,
    /// Parameters hidden from every schema shown to the model (still accepted).
    #[serde(default)]
    pub hide_params: Vec<String>,
    /// Parameters whose string values (or string items) are local file paths.
    #[serde(default)]
    pub path_params: Vec<String>,
    /// A cheap read-only tool used as the health check (e.g. `listAccounts`).
    #[serde(default)]
    pub health: Option<String>,
    /// Longest parameter description kept in compacted schemas.
    #[serde(default = "default_param_doc")]
    pub max_param_doc: usize,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolPolicy>,
}

fn default_param_doc() -> usize {
    140
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolPolicy {
    /// Replaces the server's description for a direct tool.
    pub description: Option<String>,
    /// One line for the catalog of the `<server>__call` tool.
    pub summary: Option<String>,
    /// Parameters hidden from this tool's compacted schema.
    #[serde(default)]
    pub hide: Vec<String>,
    /// Shorter descriptions for parameters.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Most items an array parameter may hold in one call.
    #[serde(default)]
    pub max_items: BTreeMap<String, usize>,
    /// A parameter that, when set, raises the tier: `{ trash = "dangerous" }`.
    #[serde(default)]
    pub escalate: BTreeMap<String, String>,
    /// Shown on the approval card.
    pub warning: Option<String>,
    /// The output is external content (mail): marks the run as having read it.
    #[serde(default)]
    pub untrusted_output: bool,
    /// Parameters that hold email addresses: a bare name is refused.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// A JSON list result (or an object holding one) is shown as one line per
    /// item with only these fields; `name:N` cuts a field to N characters.
    /// Keeps a 55-message search to a few thousand tokens.
    pub list_fields: Option<Vec<String>>,
    /// Follows such a listing: what to do with it.
    pub list_note: Option<String>,
    /// Added to a validation error for this tool: how to call it right.
    pub error_hint: Option<String>,
}

/// `text` as a compact listing if it is JSON holding a list of objects:
/// scalar fields of a wrapping object first, then fields equal on every row,
/// then one ` | `-separated line per item. None if it is not such JSON.
pub fn compact_listing(text: &str, fields: &[String]) -> Option<String> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let mut head = Vec::new();
    let items = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => {
            let (key, list) = o.iter().find(|(_, x)| x.as_array().is_some_and(|a| a.iter().all(Value::is_object)))?;
            for (k, x) in o {
                if k != key && !x.is_array() && !x.is_object() {
                    head.push(format!("{k}: {}", cell(x, usize::MAX)));
                }
            }
            list.as_array().cloned().unwrap_or_default()
        }
        _ => return None,
    };
    if !items.iter().all(Value::is_object) {
        return None;
    }
    let spec: Vec<(&str, usize)> = fields
        .iter()
        .map(|f| match f.split_once(':') {
            Some((n, l)) => (n, l.parse().unwrap_or(usize::MAX)),
            None => (f.as_str(), usize::MAX),
        })
        .collect();
    let rows: Vec<Vec<String>> = items.iter().map(|it| spec.iter().map(|(n, l)| cell(&it[*n], *l)).collect()).collect();
    // A field with the same value on every row (folder, sender) is said once.
    let same: Vec<bool> = (0..spec.len()).map(|i| rows.len() > 1 && rows.iter().all(|r| r[i] == rows[0][i])).collect();
    let mut out = head;
    out.push(format!("{} item{}", rows.len(), if rows.len() == 1 { "" } else { "s" }));
    let common: Vec<String> = (0..spec.len()).filter(|&i| same[i] && !rows[0][i].is_empty()).map(|i| format!("{}={}", spec[i].0, rows[0][i])).collect();
    if !common.is_empty() {
        out.push(format!("same for all: {}", common.join("; ")));
    }
    let cols: Vec<usize> = (0..spec.len()).filter(|&i| !same[i]).collect();
    if !rows.is_empty() && !cols.is_empty() {
        out.push(cols.iter().map(|&i| spec[i].0).collect::<Vec<_>>().join(" | "));
        for r in &rows {
            out.push(cols.iter().map(|&i| r[i].as_str()).collect::<Vec<_>>().join(" | "));
        }
    }
    Some(out.join("\n"))
}

fn cell(v: &Value, max: usize) -> String {
    let s = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| cell(x, usize::MAX)).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    };
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ").replace('|', "/");
    if s.chars().count() > max { format!("{}…", s.chars().take(max).collect::<String>()) } else { s }
}

impl ServerPolicy {
    /// `<dir>/mcp-policy/<server>.toml`; missing means no policy.
    pub fn load(config_dir: &Path, server: &str) -> Result<Self> {
        let p = config_dir.join("mcp-policy").join(format!("{server}.toml"));
        if !p.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))
    }

    pub fn tool(&self, name: &str) -> ToolPolicy {
        self.tools.get(name).cloned().unwrap_or_default()
    }

    /// The real schema minus forbidden parameters: what validation and `help` use.
    pub fn full_schema(&self, schema: &Value) -> Value {
        let mut s = schema.clone();
        strip_params(&mut s, &self.forbid_params);
        s
    }

    /// The schema the model sees for a direct tool: forbidden and hidden
    /// parameters removed (unless required) and parameter descriptions shortened.
    pub fn compact_schema(&self, name: &str, schema: &Value) -> Value {
        let tp = self.tool(name);
        let mut s = self.full_schema(schema);
        let required: Vec<String> = s.get("required").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        let hide: Vec<String> = self.hide_params.iter().chain(&tp.hide).filter(|h| !required.contains(h)).cloned().collect();
        strip_params(&mut s, &hide);
        if let Some(Value::Object(props)) = s.get_mut("properties") {
            for (k, v) in props.iter_mut() {
                let doc = tp.params.get(k).cloned().or_else(|| v.get("description").and_then(Value::as_str).map(|d| short_doc(d, self.max_param_doc)));
                if let (Value::Object(m), Some(d)) = (v, doc) {
                    m.insert("description".into(), Value::String(d));
                    // Nested item docs are rarely needed and long.
                    if let Some(Value::Object(items)) = m.get_mut("items") {
                        drop_nested_docs(items);
                    }
                }
            }
        }
        s
    }

    /// Checks a call before it is sent or put to the user: forbidden parameters,
    /// bulk caps and local paths.
    pub fn check(&self, name: &str, args: &Map<String, Value>, roots: &AllowedRoots) -> Result<(), String> {
        let tp = self.tool(name);
        for p in &self.forbid_params {
            if args.get(p).is_some_and(truthy) {
                return Err(format!("{p} is not allowed: every message or event opens a review window in Thunderbird first. Call again without {p}."));
            }
        }
        for (p, max) in &tp.max_items {
            if let Some(Value::Array(a)) = args.get(p)
                && a.len() > *max
            {
                return Err(format!("{p} has {} items; at most {max} per call. Split it into several calls.", a.len()));
            }
        }
        for p in &tp.addresses {
            let list = match args.get(p) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
                _ => continue,
            };
            if !list.trim().is_empty() && !list.contains('@') {
                return Err(format!("{p} must be an email address, not {list:?}. Take it from the email or draft itself (getMessage) or from searchContacts; never make one up. If you cannot find it, ask the user."));
            }
        }
        for p in &self.path_params {
            let paths: Vec<&str> = match args.get(p) {
                Some(Value::String(s)) => vec![s.as_str()],
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
                _ => vec![],
            };
            for path in paths {
                roots.resolve_existing(path).map_err(|e| format!("{p}: {e}"))?;
            }
        }
        Ok(())
    }

    /// The call's tier: the base tier, raised by `escalate` parameters that are set.
    pub fn tier_for(&self, name: &str, base: RiskTier, args: &Value) -> RiskTier {
        let tp = self.tool(name);
        let mut t = base;
        for (p, tier) in &tp.escalate {
            if args.get(p).is_some_and(truthy) {
                t = t.max(parse_tier(tier).unwrap_or(RiskTier::Dangerous));
            }
        }
        t
    }

    /// Drops a forbidden parameter set to false/null, so a harmless
    /// `skipReview: false` doesn't fail validation once it is stripped.
    pub fn clean_args(&self, args: &mut Map<String, Value>) {
        for p in &self.forbid_params {
            if args.get(p).is_some_and(|v| !truthy(v)) {
                args.remove(p);
            }
        }
    }
}

pub fn parse_tier(s: &str) -> Option<RiskTier> {
    match s.to_ascii_lowercase().as_str() {
        "read" => Some(RiskTier::Read),
        "write" => Some(RiskTier::Write),
        "dangerous" => Some(RiskTier::Dangerous),
        _ => None,
    }
}

/// Set to something: not null, false, "" or [].
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

fn strip_params(schema: &mut Value, names: &[String]) {
    if names.is_empty() {
        return;
    }
    if let Some(Value::Object(props)) = schema.get_mut("properties") {
        props.retain(|k, _| !names.contains(k));
    }
    if let Some(Value::Array(req)) = schema.get_mut("required") {
        req.retain(|v| v.as_str().is_none_or(|s| !names.iter().any(|n| n == s)));
    }
}

fn drop_nested_docs(v: &mut Map<String, Value>) {
    v.remove("description");
    for (_, child) in v.iter_mut() {
        match child {
            Value::Object(m) => drop_nested_docs(m),
            Value::Array(a) => a.iter_mut().filter_map(Value::as_object_mut).for_each(drop_nested_docs),
            _ => {}
        }
    }
}

/// First sentence of a description, at most `max` characters.
pub fn short_doc(d: &str, max: usize) -> String {
    let d = d.trim();
    let mut end = d.len();
    for (i, _) in d.match_indices(". ") {
        // Skip "e.g. " and "i.e. ".
        let before = &d[..i];
        if before.ends_with("e.g") || before.ends_with("i.e") {
            continue;
        }
        end = i + 1;
        break;
    }
    let s = &d[..end];
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// Validates `args` against a JSON schema subset (type, required, enum,
/// properties, items, oneOf/anyOf, min/max items and length). Unknown top-level
/// parameters are refused, so a made-up parameter is reported instead of being
/// silently ignored. Returns every problem found.
pub fn validate(schema: &Value, args: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    let top_props = schema.get("properties").and_then(Value::as_object);
    if let (Some(props), Some(obj)) = (top_props, args.as_object()) {
        for k in obj.keys() {
            if !props.contains_key(k) {
                let known: Vec<&str> = props.keys().map(String::as_str).collect();
                errs.push(format!("unknown parameter {k:?} (parameters: {})", known.join(", ")));
            }
        }
    }
    check_value(schema, args, "", &mut errs);
    errs
}

fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.as_f64().is_some_and(|f| f.fract() == 0.0),
        "boolean" => v.is_boolean(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        "null" => v.is_null(),
        _ => true,
    }
}

fn check_value(schema: &Value, v: &Value, path: &str, errs: &mut Vec<String>) {
    let at = if path.is_empty() { "arguments".to_string() } else { path.to_string() };
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(alts)) = schema.get(key) {
            let ok = alts.iter().any(|alt| {
                let mut e = Vec::new();
                check_value(alt, v, path, &mut e);
                e.is_empty()
            });
            if !ok {
                errs.push(format!("{at} does not match any allowed form"));
            }
            return;
        }
    }
    match schema.get("type") {
        Some(Value::String(t)) if !type_ok(t, v) => {
            errs.push(format!("{at} must be {t}, got {}", kind(v)));
            return;
        }
        Some(Value::Array(ts)) if !ts.iter().filter_map(Value::as_str).any(|t| type_ok(t, v)) => {
            errs.push(format!("{at} has the wrong type ({})", kind(v)));
            return;
        }
        _ => {}
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.contains(v)
    {
        let opts: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
        errs.push(format!("{at} must be one of {}", opts.join(", ")));
    }
    match v {
        Value::Object(obj) => {
            if let Some(Value::Array(req)) = schema.get("required") {
                for r in req.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(r) {
                        errs.push(format!("missing required parameter {}", join(path, r)));
                    }
                }
            }
            if let Some(Value::Object(props)) = schema.get("properties") {
                for (k, sub) in props {
                    if let Some(x) = obj.get(k) {
                        if x.is_null() && !path.is_empty() {
                            continue;
                        }
                        if x.is_null() {
                            continue; // null top-level optional parameters mean "not set"
                        }
                        check_value(sub, x, &join(path, k), errs);
                    }
                }
            }
        }
        Value::Array(a) => {
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && a.len() as u64 > max
            {
                errs.push(format!("{at} has {} items; at most {max}", a.len()));
            }
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && (a.len() as u64) < min
            {
                errs.push(format!("{at} needs at least {min} items"));
            }
            if let Some(items) = schema.get("items") {
                for (i, x) in a.iter().enumerate() {
                    check_value(items, x, &format!("{at}[{i}]"), errs);
                }
            }
        }
        Value::String(s) => {
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) < min
            {
                errs.push(format!("{at} is too short"));
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
                && s.chars().count() as u64 > max
            {
                errs.push(format!("{at} is longer than {max} characters"));
            }
        }
        _ => {}
    }
}

fn join(path: &str, k: &str) -> String {
    if path.is_empty() { k.to_string() } else { format!("{path}.{k}") }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({"type":"object","required":["to","subject"],"properties":{
            "to":{"type":"string","description":"Recipient email address. Comma-separated for several."},
            "subject":{"type":"string"},
            "skipReview":{"type":"boolean"},
            "inlineImages":{"type":"array","maxItems":20},
            "messageIds":{"type":"array","items":{"type":"string"}},
            "attachments":{"type":"array","items":{"oneOf":[{"type":"string"},{"type":"object","properties":{"name":{"type":"string","minLength":1}},"required":["name"]}]}},
            "maxResults":{"type":"number"},
            "bodyFormat":{"type":"string","enum":["markdown","text"]}
        }})
    }

    fn policy() -> ServerPolicy {
        toml::from_str(
            r#"
            forbid_params = ["skipReview"]
            hide_params = ["inlineImages"]
            path_params = ["attachments"]
            [tools.updateMessage]
            max_items = { messageIds = 2 }
            escalate = { trash = "dangerous", moveTo = "dangerous" }
            [tools.sendMail]
            params = { subject = "Subject line" }
            addresses = ["to"]
            "#,
        )
        .unwrap()
    }

    #[test]
    fn recipients_must_be_addresses() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = AllowedRoots::new(tmp.path(), &[], "/work").unwrap();
        let check = |to: Value| policy().check("sendMail", json!({"to": to}).as_object().unwrap(), &roots);
        assert!(check(json!("Dana")).unwrap_err().contains("must be an email address"));
        assert!(check(json!("Dana Ortiz <dana@x.test>")).is_ok());
        assert!(check(json!("")).is_ok(), "the server says what is missing");
    }

    #[test]
    fn compaction_drops_forbidden_and_hidden_params_and_shortens_docs() {
        let p = policy();
        let c = p.compact_schema("sendMail", &schema());
        let props = c["properties"].as_object().unwrap();
        assert!(!props.contains_key("skipReview") && !props.contains_key("inlineImages"));
        assert_eq!(props["to"]["description"], "Recipient email address.");
        assert_eq!(props["subject"]["description"], "Subject line");
        let full = p.full_schema(&schema());
        assert!(full["properties"].get("inlineImages").is_some() && full["properties"].get("skipReview").is_none());
    }

    #[test]
    fn validation_reports_types_enums_required_and_unknown_params() {
        let s = policy().full_schema(&schema());
        assert!(validate(&s, &json!({"to":"a@b.c","subject":"x","maxResults":5,"bodyFormat":"text"})).is_empty());
        let e = validate(&s, &json!({"to":5,"bodyFormat":"rtf","colour":"red","attachments":[{"name":""}]})).join("; ");
        for want in ["to must be string", "missing required parameter subject", "bodyFormat must be one of", "unknown parameter \"colour\"", "attachments[0] does not match"] {
            assert!(e.contains(want), "{want} not in: {e}");
        }
        // skipReview was stripped, so sending it is an unknown parameter too
        assert!(validate(&s, &json!({"to":"a","subject":"b","skipReview":true}))[0].contains("skipReview"));
    }

    #[test]
    fn guards_refuse_forbidden_params_bulk_and_bad_paths_and_escalate() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("cv.pdf"), "x").unwrap();
        let roots = AllowedRoots::new(t.path(), &[], "/workspace").unwrap();
        let p = policy();
        let m = |v: Value| v.as_object().unwrap().clone();
        assert!(p.check("sendMail", &m(json!({"skipReview": true})), &roots).unwrap_err().contains("review window"));
        let mut a = m(json!({"skipReview": false, "to": "x"}));
        p.clean_args(&mut a);
        assert!(!a.contains_key("skipReview"));
        assert!(p.check("updateMessage", &m(json!({"messageIds": ["1","2","3"]})), &roots).unwrap_err().contains("at most 2"));
        assert!(p.check("sendMail", &m(json!({"attachments": ["cv.pdf"]})), &roots).is_ok());
        assert!(p.check("sendMail", &m(json!({"attachments": ["../../secret"]})), &roots).is_err());
        assert!(p.check("sendMail", &m(json!({"attachments": [r"\\evil.invalid\s\x"]})), &roots).unwrap_err().contains("network"));
        assert_eq!(p.tier_for("updateMessage", RiskTier::Write, &json!({"read": true})), RiskTier::Write);
        assert_eq!(p.tier_for("updateMessage", RiskTier::Write, &json!({"trash": true})), RiskTier::Dangerous);
        assert_eq!(p.tier_for("updateMessage", RiskTier::Write, &json!({"trash": false, "moveTo": ""})), RiskTier::Write);
    }

    #[test]
    fn listings_keep_chosen_fields_and_hoist_common_values() {
        let fields: Vec<String> = ["id", "folderPath", "subject", "tags", "preview:5"].iter().map(|s| s.to_string()).collect();
        let text = r#"[{"id":"a","folderPath":"F/Inbox","subject":"Hi | there","tags":["$label1","x"],"preview":"long text here","body":"x"},
                       {"id":"b","folderPath":"F/Inbox","subject":"Two\nlines","tags":[],"preview":"abc"}]"#;
        let out = compact_listing(text, &fields).unwrap();
        assert_eq!(out, "2 items\nsame for all: folderPath=F/Inbox\nid | subject | tags | preview\na | Hi / there | $label1,x | long …\nb | Two lines |  | abc");
        let wrapped = r#"{"messages":[{"id":"a"}],"totalMatches":9,"hasMore":true}"#;
        assert_eq!(compact_listing(wrapped, &fields).unwrap(), "hasMore: true\ntotalMatches: 9\n1 item\nid | folderPath | subject | tags | preview\na |  |  |  | ");
        assert!(compact_listing("{\"id\":\"a\"}", &fields).is_none());
        assert!(compact_listing("not json", &fields).is_none());
    }

    #[test]
    fn short_doc_keeps_abbreviations() {
        assert_eq!(short_doc("Tags, e.g. work. More text.", 100), "Tags, e.g. work.");
        assert_eq!(short_doc("abcdefghij", 5), "abcd…");
    }
}
