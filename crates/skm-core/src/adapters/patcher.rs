use crate::adapters::{ConfigPatcher, FileDiff, PatchOp};
use crate::config::atomic_write;
use crate::error::{Result, SkmError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::ops::Range;
use std::path::Path;
use toml_edit::{Array as TomlArray, DocumentMut, Item as TomlItem, Table as TomlTable, Value as TomlValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigFormat {
    Json,
    Jsonc,
    Toml,
}

impl ConfigFormat {
    pub fn parse_format(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "jsonc" => Ok(Self::Jsonc),
            "toml" => Ok(Self::Toml),
            other => Err(SkmError::InvalidArgument(format!(
                "unsupported config format '{other}', expected json, jsonc, or toml"
            ))),
        }
    }
}

/// Encodes path segments into a human-friendly dotted key when safe, or JSON Pointer `/...` when
/// any segment contains `.`, `/`, or `~`.
pub fn encode_key_path(segments: &[&str]) -> String {
    let needs_pointer = segments
        .iter()
        .any(|s| s.is_empty() || s.contains('.') || s.contains('/') || s.contains('~'));
    if needs_pointer {
        let mut out = String::new();
        for seg in segments {
            out.push('/');
            out.push_str(&seg.replace('~', "~0").replace('/', "~1"));
        }
        out
    } else {
        segments.join(".")
    }
}

/// Decodes a dotted key path or JSON Pointer (`/a/b`) into path segments.
pub fn decode_key_path(key: &str) -> Result<Vec<String>> {
    if key.is_empty() {
        return Err(SkmError::InvalidArgument("empty patch key path".into()));
    }
    if let Some(rest) = key.strip_prefix('/') {
        let segs: Vec<String> = rest
            .split('/')
            .map(|s| s.replace("~1", "/").replace("~0", "~"))
            .collect();
        if segs.iter().any(|s| s.is_empty()) {
            return Err(SkmError::InvalidArgument(format!(
                "invalid empty segment in pointer key '{key}'"
            )));
        }
        return Ok(segs);
    }
    let segs: Vec<String> = key.split('.').map(str::to_string).collect();
    if segs.iter().any(|s| s.is_empty()) {
        return Err(SkmError::InvalidArgument(format!(
            "invalid empty segment in dotted key '{key}'"
        )));
    }
    Ok(segs)
}

/// Returns the appropriate `ConfigPatcher` implementation for `format`.
pub fn patcher_for_format(format: ConfigFormat) -> Box<dyn ConfigPatcher> {
    match format {
        ConfigFormat::Json => Box::new(JsoncConfigPatcher::json()),
        ConfigFormat::Jsonc => Box::new(JsoncConfigPatcher::jsonc()),
        ConfigFormat::Toml => Box::new(TomlConfigPatcher),
    }
}

/// Reads the current JSON representation of a key path from a config file (if file & key exist).
pub fn read_config_key(
    file: &Path,
    format: ConfigFormat,
    key: &str,
) -> Result<Option<JsonValue>> {
    if !file.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(file)?;
    read_config_key_from_str(&raw, file, format, key)
}

pub fn read_config_key_from_str(
    raw: &str,
    file: &Path,
    format: ConfigFormat,
    key: &str,
) -> Result<Option<JsonValue>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let segs = decode_key_path(key)?;
    match format {
        ConfigFormat::Json | ConfigFormat::Jsonc => {
            let allow_comments = format == ConfigFormat::Jsonc;
            let root = parse_jsonc(raw, allow_comments).map_err(|msg| SkmError::Manifest {
                path: file.to_path_buf(),
                message: msg,
            })?;
            let val = root.to_json_value();
            Ok(lookup_json_path(&val, &segs).cloned())
        }
        ConfigFormat::Toml => {
            let doc = raw.parse::<DocumentMut>().map_err(|e| SkmError::Manifest {
                path: file.to_path_buf(),
                message: e.to_string(),
            })?;
            let mut cur: &TomlItem = doc.as_item();
            for seg in &segs {
                let Some(next) = cur.as_table_like().and_then(|t| t.get(seg)) else {
                    return Ok(None);
                };
                cur = next;
            }
            Ok(Some(toml_item_to_json(cur)?))
        }
    }
}

fn lookup_json_path<'a>(root: &'a JsonValue, segs: &[String]) -> Option<&'a JsonValue> {
    let mut cur = root;
    for seg in segs {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

// ===========================================================================
// TOML ConfigPatcher (lossless via `toml_edit`)
// ===========================================================================

pub struct TomlConfigPatcher;

impl TomlConfigPatcher {
    pub fn plan_patch_str(&self, file: &Path, before: &str, managed_ops: &[PatchOp]) -> Result<FileDiff> {
        let mut doc = if before.trim().is_empty() {
            DocumentMut::new()
        } else {
            before.parse::<DocumentMut>().map_err(|e| SkmError::Manifest {
                path: file.to_path_buf(),
                message: e.to_string(),
            })?
        };

        for op in managed_ops {
            match op {
                PatchOp::SetKey { key, value_json } => {
                    let segs = decode_key_path(key)?;
                    let val: JsonValue = serde_json::from_str(value_json).map_err(|e| {
                        SkmError::InvalidArgument(format!("invalid patch JSON for '{key}': {e}"))
                    })?;
                    let item = json_to_toml_item(&val)?;
                    toml_set_path(&mut doc, &segs, item, file)?;
                }
                PatchOp::RemoveKey { key } => {
                    let segs = decode_key_path(key)?;
                    toml_remove_path(&mut doc, &segs);
                }
                PatchOp::UpsertArrayItem {
                    key,
                    match_json,
                    value_json,
                } => {
                    let segs = decode_key_path(key)?;
                    let target_val: JsonValue = serde_json::from_str(value_json).map_err(|e| {
                        SkmError::InvalidArgument(format!("invalid patch JSON for '{key}': {e}"))
                    })?;
                    let match_val: Option<JsonValue> = match match_json {
                        Some(m) => Some(serde_json::from_str(m).map_err(|e| {
                            SkmError::InvalidArgument(format!(
                                "invalid match JSON for '{key}': {e}"
                            ))
                        })?),
                        None => None,
                    };
                    let mut existing = read_config_key_from_str(&doc.to_string(), file, ConfigFormat::Toml, key)?
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default();
                    if !existing.iter().any(|v| v == &target_val) {
                        if let Some(mv) = match_val.as_ref()
                            && let Some(pos) = existing.iter().position(|v| v == mv)
                        {
                            existing[pos] = target_val;
                        } else {
                            existing.push(target_val);
                        }
                        let item = json_to_toml_item(&JsonValue::Array(existing))?;
                        toml_set_path(&mut doc, &segs, item, file)?;
                    }
                }
                PatchOp::RemoveArrayItem { key, match_json } => {
                    let segs = decode_key_path(key)?;
                    let match_val: JsonValue = serde_json::from_str(match_json).map_err(|e| {
                        SkmError::InvalidArgument(format!("invalid match JSON for '{key}': {e}"))
                    })?;
                    if let Some(mut existing) =
                        read_config_key_from_str(&doc.to_string(), file, ConfigFormat::Toml, key)?
                            .and_then(|v| v.as_array().cloned())
                    {
                        let before_len = existing.len();
                        existing.retain(|v| v != &match_val);
                        if existing.len() != before_len {
                            let item = json_to_toml_item(&JsonValue::Array(existing))?;
                            toml_set_path(&mut doc, &segs, item, file)?;
                        }
                    }
                }
            }
        }

        let after = doc.to_string();
        Ok(FileDiff {
            path: file.to_path_buf(),
            before: before.to_string(),
            after,
        })
    }
}

impl ConfigPatcher for TomlConfigPatcher {
    fn plan_patch(&self, file: &Path, managed_ops: &[PatchOp]) -> Result<FileDiff> {
        let before = if file.exists() {
            std::fs::read_to_string(file)?
        } else {
            String::new()
        };
        self.plan_patch_str(file, &before, managed_ops)
    }

    fn apply_patch(&self, file: &Path, diff: &FileDiff) -> Result<()> {
        if diff.before == diff.after && file.exists() {
            return Ok(());
        }
        atomic_write(file, diff.after.as_bytes())
    }
}

fn toml_set_path(doc: &mut DocumentMut, segs: &[String], item: TomlItem, file: &Path) -> Result<()> {
    let Some((last, parents)) = segs.split_last() else {
        return Ok(());
    };
    let mut table = doc.as_table_mut();
    for (idx, seg) in parents.iter().enumerate() {
        let entry = table.entry(seg).or_insert_with(|| {
            let mut t = TomlTable::new();
            t.set_implicit(true);
            TomlItem::Table(t)
        });
        if entry.is_none() {
            let mut t = TomlTable::new();
            t.set_implicit(true);
            *entry = TomlItem::Table(t);
        }
        // The user wrote this parent as an inline table (`mcp_servers = { github = {...} }`):
        // descend into it, keeping its existing entries and inline style.
        if let Some(inline) = entry.as_inline_table_mut() {
            return toml_inline_set_path(inline, &segs[idx + 1..], item, file);
        }
        table = entry.as_table_mut().ok_or_else(|| SkmError::Manifest {
            path: file.to_path_buf(),
            message: format!(
                "expected TOML table at '{seg}' but found a non-table value; refusing to overwrite it"
            ),
        })?;
    }
    table.insert(last, item);
    Ok(())
}

fn toml_inline_set_path(
    inline: &mut toml_edit::InlineTable,
    segs: &[String],
    item: TomlItem,
    file: &Path,
) -> Result<()> {
    let Some((last, parents)) = segs.split_last() else {
        return Ok(());
    };
    let mut cur = inline;
    for seg in parents {
        let val = cur
            .entry(seg)
            .or_insert_with(|| TomlValue::InlineTable(toml_edit::InlineTable::new()));
        cur = val.as_inline_table_mut().ok_or_else(|| SkmError::Manifest {
            path: file.to_path_buf(),
            message: format!(
                "expected TOML table at '{seg}' but found a non-table value; refusing to overwrite it"
            ),
        })?;
    }
    let value = item.into_value().map_err(|_| SkmError::Manifest {
        path: file.to_path_buf(),
        message: format!("cannot store '{last}' inside an inline TOML table"),
    })?;
    cur.insert(last, value);
    Ok(())
}

fn toml_remove_path(doc: &mut DocumentMut, segs: &[String]) {
    let Some((last, parents)) = segs.split_last() else {
        return;
    };
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in parents {
        let Some(next) = table.get_mut(seg).and_then(TomlItem::as_table_like_mut) else {
            return;
        };
        table = next;
    }
    table.remove(last);
}

fn json_to_toml_item(val: &JsonValue) -> Result<TomlItem> {
    match val {
        JsonValue::Object(map) => {
            let mut table = TomlTable::new();
            for (k, v) in map {
                if v.is_null() {
                    continue;
                }
                if let JsonValue::Object(inner_map) = v {
                    // Use inline table for flat string/primitive maps like `env` / `http_headers`
                    let all_primitives = inner_map.values().all(|iv| {
                        iv.is_string() || iv.is_number() || iv.is_boolean()
                    });
                    if all_primitives && !inner_map.is_empty() {
                        let mut inline = toml_edit::InlineTable::new();
                        for (ik, iv) in inner_map {
                            inline.insert(ik, json_to_toml_value(iv)?);
                        }
                        table.insert(k, toml_edit::value(TomlValue::InlineTable(inline)));
                    } else {
                        table.insert(k, json_to_toml_item(v)?);
                    }
                } else {
                    table.insert(k, json_to_toml_item(v)?);
                }
            }
            Ok(TomlItem::Table(table))
        }
        _ => Ok(TomlItem::Value(json_to_toml_value(val)?)),
    }
}

fn json_to_toml_value(val: &JsonValue) -> Result<TomlValue> {
    match val {
        JsonValue::Bool(b) => Ok(TomlValue::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TomlValue::from(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TomlValue::from(f))
            } else {
                Err(SkmError::InvalidArgument(format!("unsupported TOML number: {n}")))
            }
        }
        JsonValue::String(s) => Ok(TomlValue::from(s.as_str())),
        JsonValue::Array(items) => {
            let mut arr = TomlArray::new();
            for item in items {
                arr.push(json_to_toml_value(item)?);
            }
            Ok(TomlValue::Array(arr))
        }
        JsonValue::Object(map) => {
            let mut inline = toml_edit::InlineTable::new();
            for (k, v) in map {
                if !v.is_null() {
                    inline.insert(k, json_to_toml_value(v)?);
                }
            }
            Ok(TomlValue::InlineTable(inline))
        }
        JsonValue::Null => Err(SkmError::InvalidArgument(
            "TOML does not support null values".into(),
        )),
    }
}

fn toml_item_to_json(item: &TomlItem) -> Result<JsonValue> {
    match item {
        TomlItem::Value(v) => Ok(toml_value_to_json(v)),
        TomlItem::Table(t) => {
            let mut map = Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), toml_item_to_json(v)?);
            }
            Ok(JsonValue::Object(map))
        }
        TomlItem::ArrayOfTables(arr) => {
            let mut list = Vec::new();
            for t in arr.iter() {
                let mut map = Map::new();
                for (k, v) in t.iter() {
                    map.insert(k.to_string(), toml_item_to_json(v)?);
                }
                list.push(JsonValue::Object(map));
            }
            Ok(JsonValue::Array(list))
        }
        TomlItem::None => Ok(JsonValue::Null),
    }
}

fn toml_value_to_json(v: &TomlValue) -> JsonValue {
    match v {
        TomlValue::String(s) => JsonValue::String(s.value().clone()),
        TomlValue::Integer(i) => JsonValue::Number((*i.value()).into()),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        TomlValue::Boolean(b) => JsonValue::Bool(*b.value()),
        TomlValue::Datetime(dt) => JsonValue::String(dt.value().to_string()),
        TomlValue::Array(arr) => {
            JsonValue::Array(arr.iter().map(toml_value_to_json).collect())
        }
        TomlValue::InlineTable(t) => {
            let mut map = Map::new();
            for (k, val) in t.iter() {
                map.insert(k.to_string(), toml_value_to_json(val));
            }
            JsonValue::Object(map)
        }
    }
}

// ===========================================================================
// JSON / JSONC ConfigPatcher (lossless surgical span editor)
// ===========================================================================

pub struct JsoncConfigPatcher {
    allow_comments: bool,
}

impl JsoncConfigPatcher {
    pub fn json() -> Self {
        Self {
            allow_comments: false,
        }
    }

    pub fn jsonc() -> Self {
        Self {
            allow_comments: true,
        }
    }

    pub fn plan_patch_str(
        &self,
        file: &Path,
        before: &str,
        managed_ops: &[PatchOp],
    ) -> Result<FileDiff> {
        let mut current = before.to_string();
        let indent = detect_indent(&current);
        let newline = if current.contains("\r\n") { "\r\n" } else { "\n" };

        for op in managed_ops {
            current = apply_jsonc_op(
                &current,
                op,
                self.allow_comments,
                &indent,
                newline,
                file,
            )?;
        }

        // Validate output parses cleanly
        if !current.trim().is_empty() {
            if self.allow_comments {
                parse_jsonc(&current, true).map_err(|msg| SkmError::Manifest {
                    path: file.to_path_buf(),
                    message: format!("patched JSONC validation failed: {msg}"),
                })?;
            } else {
                serde_json::from_str::<JsonValue>(&current).map_err(|e| SkmError::Manifest {
                    path: file.to_path_buf(),
                    message: format!("patched JSON validation failed: {e}"),
                })?;
            }
        }

        Ok(FileDiff {
            path: file.to_path_buf(),
            before: before.to_string(),
            after: current,
        })
    }
}

impl ConfigPatcher for JsoncConfigPatcher {
    fn plan_patch(&self, file: &Path, managed_ops: &[PatchOp]) -> Result<FileDiff> {
        let before = if file.exists() {
            std::fs::read_to_string(file)?
        } else {
            String::new()
        };
        self.plan_patch_str(file, &before, managed_ops)
    }

    fn apply_patch(&self, file: &Path, diff: &FileDiff) -> Result<()> {
        if diff.before == diff.after && file.exists() {
            return Ok(());
        }
        atomic_write(file, diff.after.as_bytes())
    }
}

fn apply_jsonc_op(
    src: &str,
    op: &PatchOp,
    allow_comments: bool,
    indent: &str,
    newline: &str,
    file: &Path,
) -> Result<String> {
    match op {
        PatchOp::SetKey { key, value_json } => {
            let segs = decode_key_path(key)?;
            let target_val: JsonValue = serde_json::from_str(value_json).map_err(|e| {
                SkmError::InvalidArgument(format!("invalid patch JSON for '{key}': {e}"))
            })?;
            if src.trim().is_empty() {
                let nested = build_nested_json(&segs, target_val);
                return Ok(format!("{}{newline}", format_json_value(&nested, indent, 0, newline)));
            }
            let root = parse_jsonc(src, allow_comments).map_err(|msg| SkmError::Manifest {
                path: file.to_path_buf(),
                message: msg,
            })?;
            let JsoncNode::Object(root_obj) = root else {
                return Err(SkmError::Manifest {
                    path: file.to_path_buf(),
                    message: "expected top-level JSON object".into(),
                });
            };
            Ok(jsonc_set_in_object(
                src,
                &root_obj,
                &segs,
                &target_val,
                0,
                indent,
                newline,
            ))
        }
        PatchOp::RemoveKey { key } => {
            if src.trim().is_empty() {
                return Ok(src.to_string());
            }
            let segs = decode_key_path(key)?;
            let root = parse_jsonc(src, allow_comments).map_err(|msg| SkmError::Manifest {
                path: file.to_path_buf(),
                message: msg,
            })?;
            let JsoncNode::Object(root_obj) = root else {
                return Ok(src.to_string());
            };
            Ok(jsonc_remove_in_object(src, &root_obj, &segs))
        }
        PatchOp::UpsertArrayItem {
            key,
            match_json,
            value_json,
        } => {
            let segs = decode_key_path(key)?;
            let target_val: JsonValue = serde_json::from_str(value_json).map_err(|e| {
                SkmError::InvalidArgument(format!("invalid patch JSON for '{key}': {e}"))
            })?;
            let match_val: Option<JsonValue> = match match_json {
                Some(m) => Some(serde_json::from_str(m).map_err(|e| {
                    SkmError::InvalidArgument(format!("invalid match JSON for '{key}': {e}"))
                })?),
                None => None,
            };
            if src.trim().is_empty() {
                let nested = build_nested_json(&segs, JsonValue::Array(vec![target_val]));
                return Ok(format!("{}{newline}", format_json_value(&nested, indent, 0, newline)));
            }
            let root = parse_jsonc(src, allow_comments).map_err(|msg| SkmError::Manifest {
                path: file.to_path_buf(),
                message: msg,
            })?;
            let JsoncNode::Object(root_obj) = root else {
                return Err(SkmError::Manifest {
                    path: file.to_path_buf(),
                    message: "expected top-level JSON object".into(),
                });
            };
            if let Some((arr, depth)) = find_array_at_path(&root_obj, &segs, 0) {
                for item in &arr.items {
                    if item.value.to_json_value() == target_val {
                        return Ok(src.to_string());
                    }
                }
                if let Some(mv) = match_val.as_ref() {
                    for item in &arr.items {
                        if &item.value.to_json_value() == mv {
                            let formatted = format_json_value(&target_val, indent, depth + 1, newline);
                            return Ok(replace_span(src, item.value.span(), &formatted));
                        }
                    }
                }
                return Ok(insert_array_item(src, arr, &target_val, depth, indent, newline));
            }
            let arr_val = JsonValue::Array(vec![target_val]);
            Ok(jsonc_set_in_object(
                src,
                &root_obj,
                &segs,
                &arr_val,
                0,
                indent,
                newline,
            ))
        }
        PatchOp::RemoveArrayItem { key, match_json } => {
            if src.trim().is_empty() {
                return Ok(src.to_string());
            }
            let segs = decode_key_path(key)?;
            let match_val: JsonValue = serde_json::from_str(match_json).map_err(|e| {
                SkmError::InvalidArgument(format!("invalid match JSON for '{key}': {e}"))
            })?;
            let root = parse_jsonc(src, allow_comments).map_err(|msg| SkmError::Manifest {
                path: file.to_path_buf(),
                message: msg,
            })?;
            let JsoncNode::Object(root_obj) = root else {
                return Ok(src.to_string());
            };
            let Some((arr, _)) = find_array_at_path(&root_obj, &segs, 0) else {
                return Ok(src.to_string());
            };
            let Some(pos) = arr
                .items
                .iter()
                .position(|it| it.value.to_json_value() == match_val)
            else {
                return Ok(src.to_string());
            };
            Ok(remove_array_item(src, arr, pos))
        }
    }
}

fn find_array_at_path<'a>(
    obj: &'a JsoncObject,
    segs: &[String],
    depth: usize,
) -> Option<(&'a JsoncArray, usize)> {
    let (first, rest) = segs.split_first()?;
    let entry = obj.entries.iter().find(|e| e.key == *first)?;
    if rest.is_empty() {
        match &entry.value {
            JsoncNode::Array(a) => Some((a, depth + 1)),
            _ => None,
        }
    } else {
        match &entry.value {
            JsoncNode::Object(child) => find_array_at_path(child, rest, depth + 1),
            _ => None,
        }
    }
}

fn build_nested_json(segs: &[String], leaf: JsonValue) -> JsonValue {
    let mut cur = leaf;
    for seg in segs.iter().rev() {
        let mut map = Map::new();
        map.insert(seg.clone(), cur);
        cur = JsonValue::Object(map);
    }
    cur
}

fn jsonc_set_in_object(
    src: &str,
    obj: &JsoncObject,
    segs: &[String],
    target_val: &JsonValue,
    depth: usize,
    indent: &str,
    newline: &str,
) -> String {
    let (first, rest) = match segs.split_first() {
        Some(pair) => pair,
        None => return src.to_string(),
    };

    if let Some(entry) = obj.entries.iter().find(|e| e.key == *first) {
        if rest.is_empty() {
            if &entry.value.to_json_value() == target_val {
                return src.to_string();
            }
            let formatted = format_json_value(target_val, indent, depth + 1, newline);
            return replace_span(src, entry.value.span(), &formatted);
        }
        if let JsoncNode::Object(child) = &entry.value {
            return jsonc_set_in_object(src, child, rest, target_val, depth + 1, indent, newline);
        }
        // Existing value is not an object; replace with nested object for remaining segments
        let nested = build_nested_json(rest, target_val.clone());
        let formatted = format_json_value(&nested, indent, depth + 1, newline);
        return replace_span(src, entry.value.span(), &formatted);
    }

    // Key does not exist in `obj`: insert it
    let insert_val = if rest.is_empty() {
        target_val.clone()
    } else {
        build_nested_json(rest, target_val.clone())
    };
    insert_object_entry(src, obj, first, &insert_val, depth, indent, newline)
}

fn insert_object_entry(
    src: &str,
    obj: &JsoncObject,
    key: &str,
    val: &JsonValue,
    depth: usize,
    indent: &str,
    newline: &str,
) -> String {
    let encoded_key = serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""));
    let entry_indent = indent.repeat(depth + 1);
    let closing_indent = indent.repeat(depth);
    let formatted_val = format_json_value(val, indent, depth + 1, newline);

    if obj.entries.is_empty() {
        let inner = &src[obj.open_brace + 1..obj.close_brace];
        if inner.trim().is_empty() {
            let replacement = format!(
                "{newline}{entry_indent}{encoded_key}: {formatted_val}{newline}{closing_indent}"
            );
            return replace_span(src, (obj.open_brace + 1)..obj.close_brace, &replacement);
        }
        // Preserve comment(s) inside empty object by inserting before closing brace line
        let line_start = line_start_of(src, obj.close_brace);
        let prefix = if src[..line_start].ends_with('\n') {
            ""
        } else {
            newline
        };
        let insertion = format!("{prefix}{entry_indent}{encoded_key}: {formatted_val}{newline}");
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(&src[..line_start]);
        out.push_str(&insertion);
        out.push_str(&src[line_start..]);
        return out;
    }

    let last = obj.entries.last().unwrap();
    let is_multiline = src[obj.open_brace..obj.close_brace].contains('\n');
    if !is_multiline {
        let comma_prefix = if last.trailing_comma.is_some() { "" } else { "," };
        let insert_pos = last
            .trailing_comma
            .map(|c| c + 1)
            .unwrap_or(last.value.span().end);
        let insertion = format!("{comma_prefix} {encoded_key}: {formatted_val}");
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(&src[..insert_pos]);
        out.push_str(&insertion);
        out.push_str(&src[insert_pos..]);
        return out;
    }

    // Multiline object: insert comma at `last.value.span().end` if needed, then new entry on next line
    let entry = format!("{entry_indent}{encoded_key}: {formatted_val}");
    insert_after_last_multiline(
        src,
        last.value.span().end,
        last.trailing_comma,
        obj.close_brace,
        &entry,
        &closing_indent,
        newline,
    )
}

/// Inserts `entry` as a new line after the last item of a multiline object/array.
///
/// When the closing delimiter shares a line with the last item (e.g. `"a": {...}}`), the
/// entry is inserted before the delimiter, which moves onto its own line, so the new entry
/// always lands inside the container.
fn insert_after_last_multiline(
    src: &str,
    value_end: usize,
    trailing_comma: Option<usize>,
    close: usize,
    entry: &str,
    closing_indent: &str,
    newline: &str,
) -> String {
    let after_line = next_line_start(src, trailing_comma.unwrap_or(value_end));
    let close_on_same_line = close < after_line;
    let split = if close_on_same_line { close } else { after_line };
    let had_trailing_comma = trailing_comma.is_some();
    let suffix_comma = if had_trailing_comma { "," } else { "" };

    let mut out = String::with_capacity(src.len() + entry.len() + 32);
    if had_trailing_comma {
        out.push_str(&src[..split]);
    } else {
        out.push_str(&src[..value_end]);
        out.push(',');
        out.push_str(&src[value_end..split]);
    }
    if close_on_same_line {
        let trimmed_len = out.trim_end_matches([' ', '\t']).len();
        out.truncate(trimmed_len);
    }
    if !out.ends_with('\n') {
        out.push_str(newline);
    }
    out.push_str(entry);
    out.push_str(suffix_comma);
    out.push_str(newline);
    if close_on_same_line {
        out.push_str(closing_indent);
    }
    out.push_str(&src[split..]);
    out
}

fn insert_array_item(
    src: &str,
    arr: &JsoncArray,
    val: &JsonValue,
    depth: usize,
    indent: &str,
    newline: &str,
) -> String {
    let item_indent = indent.repeat(depth + 1);
    let closing_indent = indent.repeat(depth);
    let formatted_val = format_json_value(val, indent, depth + 1, newline);

    if arr.items.is_empty() {
        let inner = &src[arr.open_bracket + 1..arr.close_bracket];
        if inner.trim().is_empty() {
            let replacement =
                format!("{newline}{item_indent}{formatted_val}{newline}{closing_indent}");
            return replace_span(src, (arr.open_bracket + 1)..arr.close_bracket, &replacement);
        }
        let line_start = line_start_of(src, arr.close_bracket);
        let prefix = if src[..line_start].ends_with('\n') {
            ""
        } else {
            newline
        };
        let insertion = format!("{prefix}{item_indent}{formatted_val}{newline}");
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(&src[..line_start]);
        out.push_str(&insertion);
        out.push_str(&src[line_start..]);
        return out;
    }

    let last = arr.items.last().unwrap();
    let is_multiline = src[arr.open_bracket..arr.close_bracket].contains('\n');
    if !is_multiline {
        let comma_prefix = if last.trailing_comma.is_some() { "" } else { "," };
        let insert_pos = last
            .trailing_comma
            .map(|c| c + 1)
            .unwrap_or(last.value.span().end);
        let insertion = format!("{comma_prefix} {formatted_val}");
        let mut out = String::with_capacity(src.len() + insertion.len());
        out.push_str(&src[..insert_pos]);
        out.push_str(&insertion);
        out.push_str(&src[insert_pos..]);
        return out;
    }

    let entry = format!("{item_indent}{formatted_val}");
    insert_after_last_multiline(
        src,
        last.value.span().end,
        last.trailing_comma,
        arr.close_bracket,
        &entry,
        &closing_indent,
        newline,
    )
}

fn jsonc_remove_in_object(src: &str, obj: &JsoncObject, segs: &[String]) -> String {
    let (first, rest) = match segs.split_first() {
        Some(pair) => pair,
        None => return src.to_string(),
    };
    let Some(idx) = obj.entries.iter().position(|e| e.key == *first) else {
        return src.to_string();
    };
    if !rest.is_empty() {
        return match &obj.entries[idx].value {
            JsoncNode::Object(child) => jsonc_remove_in_object(src, child, rest),
            _ => src.to_string(),
        };
    }

    remove_delimited_item(
        src,
        obj.open_brace,
        obj.close_brace,
        obj.entries.len(),
        idx,
        obj.entries[idx].key_span.start,
        obj.entries[idx].value.span().end,
        obj.entries[idx].trailing_comma,
        if idx > 0 {
            obj.entries[idx - 1].trailing_comma
        } else {
            None
        },
    )
}

fn remove_array_item(src: &str, arr: &JsoncArray, idx: usize) -> String {
    remove_delimited_item(
        src,
        arr.open_bracket,
        arr.close_bracket,
        arr.items.len(),
        idx,
        arr.items[idx].value.span().start,
        arr.items[idx].value.span().end,
        arr.items[idx].trailing_comma,
        if idx > 0 {
            arr.items[idx - 1].trailing_comma
        } else {
            None
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn remove_delimited_item(
    src: &str,
    open_delim: usize,
    close_delim: usize,
    count: usize,
    idx: usize,
    item_start: usize,
    item_end: usize,
    item_comma: Option<usize>,
    prev_comma: Option<usize>,
) -> String {
    let is_multiline = src[open_delim..close_delim].contains('\n');
    let end_with_comma = item_comma.map(|c| c + 1).unwrap_or(item_end);

    if !is_multiline {
        // Single-line container: `{"a": 1, "b": 2}`
        if count == 1 {
            return replace_span(src, (open_delim + 1)..close_delim, "");
        }
        if idx + 1 < count {
            // Remove from item_start through comma and following spaces
            let mut end = end_with_comma;
            while end < close_delim && src.as_bytes()[end].is_ascii_whitespace() {
                end += 1;
            }
            return replace_span(src, item_start..end, "");
        }
        // Last item on single line: remove from previous comma through item_end (and any trailing comma)
        let start = prev_comma.unwrap_or(item_start);
        return replace_span(src, start..end_with_comma, "");
    }

    // Multiline container: compute exact line range to remove cleanly
    let del_start = {
        let ls = line_start_of(src, item_start);
        if src[ls..item_start].chars().all(|c| c == ' ' || c == '\t') {
            ls
        } else {
            item_start
        }
    };
    let del_end = {
        let line_end = line_end_including_newline(src, end_with_comma);
        let tail = &src[end_with_comma..line_end];
        if tail.trim().is_empty() {
            line_end
        } else {
            end_with_comma
        }
    };

    if idx + 1 == count && idx > 0 {
        // Last item: also strip previous entry's trailing comma so strict JSON remains valid
        if let Some(pc) = prev_comma {
            let mut out = String::with_capacity(src.len());
            out.push_str(&src[..pc]);
            out.push_str(&src[pc + 1..del_start]);
            out.push_str(&src[del_end..]);
            return out;
        }
    }

    replace_span(src, del_start..del_end, "")
}

fn replace_span(src: &str, span: Range<usize>, replacement: &str) -> String {
    let mut out = String::with_capacity(src.len() + replacement.len());
    out.push_str(&src[..span.start]);
    out.push_str(replacement);
    out.push_str(&src[span.end..]);
    out
}

fn line_start_of(src: &str, pos: usize) -> usize {
    src[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn next_line_start(src: &str, pos: usize) -> usize {
    match src[pos..].find('\n') {
        Some(rel) => pos + rel + 1,
        None => src.len(),
    }
}

fn line_end_including_newline(src: &str, pos: usize) -> usize {
    match src[pos..].find('\n') {
        Some(rel) => pos + rel + 1,
        None => src.len(),
    }
}

fn detect_indent(src: &str) -> String {
    for line in src.lines() {
        if line.starts_with('\t') {
            return "\t".to_string();
        }
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces > 0 && spaces < line.len() {
            return " ".repeat(spaces.min(4));
        }
    }
    "  ".to_string()
}

fn format_json_value(val: &JsonValue, indent: &str, depth: usize, newline: &str) -> String {
    match val {
        JsonValue::Null => "null".into(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")),
        JsonValue::Array(items) => {
            if items.is_empty() {
                return "[]".into();
            }
            let all_short_scalars = items.len() <= 6
                && items
                    .iter()
                    .all(|v| matches!(v, JsonValue::String(s) if s.len() <= 32) || v.is_number() || v.is_boolean());
            if all_short_scalars {
                let parts: Vec<String> = items
                    .iter()
                    .map(|v| format_json_value(v, indent, depth + 1, newline))
                    .collect();
                let inline = format!("[{}]", parts.join(", "));
                if inline.len() <= 72 {
                    return inline;
                }
            }
            let child_indent = indent.repeat(depth + 1);
            let close_indent = indent.repeat(depth);
            let mut out = String::from("[");
            out.push_str(newline);
            for (i, item) in items.iter().enumerate() {
                out.push_str(&child_indent);
                out.push_str(&format_json_value(item, indent, depth + 1, newline));
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push_str(newline);
            }
            out.push_str(&close_indent);
            out.push(']');
            out
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                return "{}".into();
            }
            let child_indent = indent.repeat(depth + 1);
            let close_indent = indent.repeat(depth);
            let mut out = String::from("{");
            out.push_str(newline);
            let len = map.len();
            for (i, (k, v)) in map.iter().enumerate() {
                out.push_str(&child_indent);
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| format!("\"{k}\"")));
                out.push_str(": ");
                out.push_str(&format_json_value(v, indent, depth + 1, newline));
                if i + 1 < len {
                    out.push(',');
                }
                out.push_str(newline);
            }
            out.push_str(&close_indent);
            out.push('}');
            out
        }
    }
}

// ===========================================================================
// Minimal JSON / JSONC span-preserving parser
// ===========================================================================

#[derive(Debug, Clone)]
enum JsoncNode {
    Object(JsoncObject),
    Array(JsoncArray),
    Primitive { span: Range<usize>, value: JsonValue },
}

impl JsoncNode {
    fn span(&self) -> Range<usize> {
        match self {
            JsoncNode::Object(o) => o.span.clone(),
            JsoncNode::Array(a) => a.span.clone(),
            JsoncNode::Primitive { span, .. } => span.clone(),
        }
    }

    fn to_json_value(&self) -> JsonValue {
        match self {
            JsoncNode::Object(o) => {
                let mut map = Map::new();
                for e in &o.entries {
                    map.insert(e.key.clone(), e.value.to_json_value());
                }
                JsonValue::Object(map)
            }
            JsoncNode::Array(a) => {
                JsonValue::Array(a.items.iter().map(|i| i.value.to_json_value()).collect())
            }
            JsoncNode::Primitive { value, .. } => value.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct JsoncObject {
    span: Range<usize>,
    open_brace: usize,
    close_brace: usize,
    entries: Vec<JsoncEntry>,
}

#[derive(Debug, Clone)]
struct JsoncEntry {
    key: String,
    key_span: Range<usize>,
    value: JsoncNode,
    trailing_comma: Option<usize>,
}

#[derive(Debug, Clone)]
struct JsoncArray {
    span: Range<usize>,
    open_bracket: usize,
    close_bracket: usize,
    items: Vec<JsoncArrayElem>,
}

#[derive(Debug, Clone)]
struct JsoncArrayElem {
    value: JsoncNode,
    trailing_comma: Option<usize>,
}

#[derive(Debug, Clone)]
enum TokKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    String(String),
    Primitive(JsonValue),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    span: Range<usize>,
}

fn lex_jsonc(src: &str, allow_comments: bool) -> std::result::Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                if !allow_comments {
                    return Err(format!("line comment not allowed in strict JSON at byte {i}"));
                }
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                if !allow_comments {
                    return Err(format!("block comment not allowed in strict JSON at byte {i}"));
                }
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err("unterminated block comment".into());
                }
                continue;
            }
        }
        match b {
            b'{' => {
                tokens.push(Token { kind: TokKind::LBrace, span: i..i + 1 });
                i += 1;
            }
            b'}' => {
                tokens.push(Token { kind: TokKind::RBrace, span: i..i + 1 });
                i += 1;
            }
            b'[' => {
                tokens.push(Token { kind: TokKind::LBracket, span: i..i + 1 });
                i += 1;
            }
            b']' => {
                tokens.push(Token { kind: TokKind::RBracket, span: i..i + 1 });
                i += 1;
            }
            b':' => {
                tokens.push(Token { kind: TokKind::Colon, span: i..i + 1 });
                i += 1;
            }
            b',' => {
                tokens.push(Token { kind: TokKind::Comma, span: i..i + 1 });
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                let mut closed = false;
                while i < bytes.len() {
                    let ch = bytes[i];
                    if escaped {
                        escaped = false;
                    } else if ch == b'\\' {
                        escaped = true;
                    } else if ch == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(format!("unterminated string starting at byte {start}"));
                }
                let raw_slice = &src[start..i];
                let decoded: String = serde_json::from_str(raw_slice)
                    .map_err(|e| format!("invalid JSON string at byte {start}: {e}"))?;
                tokens.push(Token {
                    kind: TokKind::String(decoded),
                    span: start..i,
                });
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'{' | b'}' | b'[' | b']' | b':' | b',' | b'"' | b'/')
                {
                    i += 1;
                }
                let slice = &src[start..i];
                let val: JsonValue = serde_json::from_str(slice)
                    .map_err(|e| format!("invalid JSON token '{slice}' at byte {start}: {e}"))?;
                tokens.push(Token {
                    kind: TokKind::Primitive(val),
                    span: start..i,
                });
            }
        }
    }
    Ok(tokens)
}

fn parse_jsonc(src: &str, allow_comments: bool) -> std::result::Result<JsoncNode, String> {
    let tokens = lex_jsonc(src, allow_comments)?;
    let mut pos = 0;
    let node = parse_value(&tokens, &mut pos, allow_comments)?;
    if pos != tokens.len() {
        return Err(format!(
            "unexpected trailing token at byte {}",
            tokens[pos].span.start
        ));
    }
    Ok(node)
}

fn parse_value(
    tokens: &[Token],
    pos: &mut usize,
    allow_trailing_commas: bool,
) -> std::result::Result<JsoncNode, String> {
    let tok = tokens.get(*pos).ok_or_else(|| "unexpected end of input".to_string())?;
    match &tok.kind {
        TokKind::LBrace => parse_object(tokens, pos, allow_trailing_commas),
        TokKind::LBracket => parse_array(tokens, pos, allow_trailing_commas),
        TokKind::String(s) => {
            let span = tok.span.clone();
            let s = s.clone();
            *pos += 1;
            Ok(JsoncNode::Primitive {
                span,
                value: JsonValue::String(s),
            })
        }
        TokKind::Primitive(v) => {
            let span = tok.span.clone();
            let v = v.clone();
            *pos += 1;
            Ok(JsoncNode::Primitive { span, value: v })
        }
        other => Err(format!(
            "unexpected token {other:?} at byte {}",
            tok.span.start
        )),
    }
}

fn parse_object(
    tokens: &[Token],
    pos: &mut usize,
    allow_trailing_commas: bool,
) -> std::result::Result<JsoncNode, String> {
    let open = tokens[*pos].span.start;
    *pos += 1;
    let mut entries = Vec::new();

    loop {
        let tok = tokens
            .get(*pos)
            .ok_or_else(|| "unterminated JSON object".to_string())?;
        if matches!(tok.kind, TokKind::RBrace) {
            let close = tok.span.start;
            *pos += 1;
            return Ok(JsoncNode::Object(JsoncObject {
                span: open..close + 1,
                open_brace: open,
                close_brace: close,
                entries,
            }));
        }

        let (key, key_span) = match &tok.kind {
            TokKind::String(s) => (s.clone(), tok.span.clone()),
            other => {
                return Err(format!(
                    "expected object key string, got {other:?} at byte {}",
                    tok.span.start
                ));
            }
        };
        *pos += 1;

        match tokens.get(*pos) {
            Some(Token {
                kind: TokKind::Colon,
                ..
            }) => {
                *pos += 1;
            }
            Some(t) => {
                return Err(format!(
                    "expected ':' after key '{key}' at byte {}",
                    t.span.start
                ));
            }
            None => return Err(format!("expected ':' after key '{key}'")),
        }

        let value = parse_value(tokens, pos, allow_trailing_commas)?;
        let mut trailing_comma = None;
        if let Some(Token {
            kind: TokKind::Comma,
            span,
        }) = tokens.get(*pos)
        {
            trailing_comma = Some(span.start);
            *pos += 1;
            if let Some(Token {
                kind: TokKind::RBrace,
                span: rb_span,
            }) = tokens.get(*pos)
                && !allow_trailing_commas
            {
                return Err(format!(
                    "trailing comma not allowed in strict JSON at byte {}",
                    rb_span.start
                ));
            }
        } else if !matches!(
            tokens.get(*pos),
            Some(Token {
                kind: TokKind::RBrace,
                ..
            })
        ) {
            return Err(format!("expected ',' or '}}' after entry '{key}'"));
        }

        entries.push(JsoncEntry {
            key,
            key_span,
            value,
            trailing_comma,
        });
    }
}

fn parse_array(
    tokens: &[Token],
    pos: &mut usize,
    allow_trailing_commas: bool,
) -> std::result::Result<JsoncNode, String> {
    let open = tokens[*pos].span.start;
    *pos += 1;
    let mut items = Vec::new();

    loop {
        let tok = tokens
            .get(*pos)
            .ok_or_else(|| "unterminated JSON array".to_string())?;
        if matches!(tok.kind, TokKind::RBracket) {
            let close = tok.span.start;
            *pos += 1;
            return Ok(JsoncNode::Array(JsoncArray {
                span: open..close + 1,
                open_bracket: open,
                close_bracket: close,
                items,
            }));
        }

        let value = parse_value(tokens, pos, allow_trailing_commas)?;
        let mut trailing_comma = None;
        if let Some(Token {
            kind: TokKind::Comma,
            span,
        }) = tokens.get(*pos)
        {
            trailing_comma = Some(span.start);
            *pos += 1;
            if let Some(Token {
                kind: TokKind::RBracket,
                span: rb_span,
            }) = tokens.get(*pos)
                && !allow_trailing_commas
            {
                return Err(format!(
                    "trailing comma not allowed in strict JSON at byte {}",
                    rb_span.start
                ));
            }
        } else if !matches!(
            tokens.get(*pos),
            Some(Token {
                kind: TokKind::RBracket,
                ..
            })
        ) {
            return Err("expected ',' or ']' in JSON array".into());
        }

        items.push(JsoncArrayElem {
            value,
            trailing_comma,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn jsonc_patcher_preserves_comments_and_unmanaged_siblings_on_set_and_remove() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("opencode.json");
        let original = r#"{
  // User comment at top
  "theme": "dark",
  /* Keep this block comment */
  "mcp": {
    // Manual server
    "manual": {
      "type": "local",
      "command": ["echo", "hi"]
    } // inline comment
  }
}
"#;
        std::fs::write(&path, original).unwrap();
        let patcher = JsoncConfigPatcher::jsonc();

        let add_val = json!({
            "type": "local",
            "command": ["npx", "-y", "@modelcontextprotocol/server-postgres"],
            "environment": { "DATABASE_URL": "{env:TEAM_DB_URL}" },
            "enabled": true
        });
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::SetKey {
                    key: "mcp.postgres".into(),
                    value_json: add_val.to_string(),
                }],
            )
            .unwrap();
        assert!(diff.after.contains("// User comment at top"));
        assert!(diff.after.contains("/* Keep this block comment */"));
        assert!(diff.after.contains("// Manual server"));
        assert!(diff.after.contains("// inline comment"));
        assert!(diff.after.contains("\"postgres\""));
        assert!(diff.after.contains("\"manual\""));
        patcher.apply_patch(&path, &diff).unwrap();

        // Removing postgres restores clean JSONC without touching manual or comments
        let rm_diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::RemoveKey {
                    key: "mcp.postgres".into(),
                }],
            )
            .unwrap();
        assert!(rm_diff.after.contains("// User comment at top"));
        assert!(rm_diff.after.contains("/* Keep this block comment */"));
        assert!(rm_diff.after.contains("// inline comment"));
        assert!(rm_diff.after.contains("\"manual\""));
        assert!(!rm_diff.after.contains("\"postgres\""));
        patcher.apply_patch(&path, &rm_diff).unwrap();

        assert!(read_config_key(&path, ConfigFormat::Jsonc, "mcp.manual")
            .unwrap()
            .is_some());
        assert!(read_config_key(&path, ConfigFormat::Jsonc, "mcp.postgres")
            .unwrap()
            .is_none());
    }

    #[test]
    fn json_patcher_handles_array_upsert_and_remove_without_clobbering_user_hooks() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.json");
        let original = r#"{
  "permissions": { "allow": ["Read"] },
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Write",
        "hooks": [{ "type": "command", "command": "./user-hook.sh" }]
      }
    ]
  }
}
"#;
        std::fs::write(&path, original).unwrap();
        let patcher = JsoncConfigPatcher::json();

        let hook_v1 = json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": "./lint-v1.sh" }]
        });
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::UpsertArrayItem {
                    key: "hooks.PreToolUse".into(),
                    match_json: None,
                    value_json: hook_v1.to_string(),
                }],
            )
            .unwrap();
        patcher.apply_patch(&path, &diff).unwrap();

        let parsed: JsonValue =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["permissions"]["allow"][0], "Read");

        // Update v1 -> v2 in place
        let hook_v2 = json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": "./lint-v2.sh" }]
        });
        let upd = patcher
            .plan_patch(
                &path,
                &[PatchOp::UpsertArrayItem {
                    key: "hooks.PreToolUse".into(),
                    match_json: Some(hook_v1.to_string()),
                    value_json: hook_v2.to_string(),
                }],
            )
            .unwrap();
        patcher.apply_patch(&path, &upd).unwrap();
        let parsed2: JsonValue =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed2["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(
            parsed2["hooks"]["PreToolUse"][1]["hooks"][0]["command"],
            "./lint-v2.sh"
        );

        // Remove v2 while preserving user hook
        let rm = patcher
            .plan_patch(
                &path,
                &[PatchOp::RemoveArrayItem {
                    key: "hooks.PreToolUse".into(),
                    match_json: hook_v2.to_string(),
                }],
            )
            .unwrap();
        patcher.apply_patch(&path, &rm).unwrap();
        let parsed3: JsonValue =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed3["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed3["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "./user-hook.sh"
        );
    }

    #[test]
    fn toml_patcher_preserves_comments_and_sibling_sections() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let original = r#"# Codex user configuration
model = "o3"

# Manual server
[mcp_servers.manual]
command = "python3"
args = ["srv.py"]
"#;
        std::fs::write(&path, original).unwrap();
        let patcher = TomlConfigPatcher;

        let val = json!({
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-postgres"],
            "env": { "DATABASE_URL": "${TEAM_DB_URL}" }
        });
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::SetKey {
                    key: "mcp_servers.postgres".into(),
                    value_json: val.to_string(),
                }],
            )
            .unwrap();
        assert!(diff.after.contains("# Codex user configuration"));
        assert!(diff.after.contains("# Manual server"));
        assert!(diff.after.contains("model = \"o3\""));
        assert!(diff.after.contains("[mcp_servers.manual]"));
        assert!(diff.after.contains("[mcp_servers.postgres]"));
        patcher.apply_patch(&path, &diff).unwrap();

        let rm = patcher
            .plan_patch(
                &path,
                &[PatchOp::RemoveKey {
                    key: "mcp_servers.postgres".into(),
                }],
            )
            .unwrap();
        assert!(rm.after.contains("# Codex user configuration"));
        assert!(rm.after.contains("[mcp_servers.manual]"));
        assert!(!rm.after.contains("[mcp_servers.postgres]"));
    }

    #[test]
    fn toml_patcher_descends_into_inline_table_parent_without_dropping_entries() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "model = \"o3\"\nmcp_servers = { github = { command = \"gh-mcp\" } }\n",
        )
        .unwrap();
        let patcher = TomlConfigPatcher;
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::SetKey {
                    key: "mcp_servers.postgres".into(),
                    value_json: json!({ "command": "npx" }).to_string(),
                }],
            )
            .unwrap();
        let parsed: toml::Value = toml::from_str(&diff.after).unwrap();
        assert_eq!(parsed["mcp_servers"]["github"]["command"].as_str(), Some("gh-mcp"));
        assert_eq!(parsed["mcp_servers"]["postgres"]["command"].as_str(), Some("npx"));
        patcher.apply_patch(&path, &diff).unwrap();

        let rm = patcher
            .plan_patch(
                &path,
                &[PatchOp::RemoveKey {
                    key: "mcp_servers.postgres".into(),
                }],
            )
            .unwrap();
        let parsed: toml::Value = toml::from_str(&rm.after).unwrap();
        assert_eq!(parsed["mcp_servers"]["github"]["command"].as_str(), Some("gh-mcp"));
        assert!(parsed["mcp_servers"].get("postgres").is_none());
    }

    #[test]
    fn toml_patcher_refuses_to_overwrite_scalar_parent() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "mcp_servers = \"oops\"\n").unwrap();
        let result = TomlConfigPatcher.plan_patch(
            &path,
            &[PatchOp::SetKey {
                key: "mcp_servers.postgres".into(),
                value_json: json!({ "command": "npx" }).to_string(),
            }],
        );
        assert!(result.is_err());
    }

    #[test]
    fn json_patcher_inserts_inside_object_when_closing_brace_shares_last_line() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".mcp.json");
        std::fs::write(&path, "{\n  \"mcpServers\": {\n    \"a\": {\"command\": \"x\"}}\n}\n").unwrap();
        let patcher = JsoncConfigPatcher::json();
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::SetKey {
                    key: "mcpServers.b".into(),
                    value_json: json!({ "command": "y" }).to_string(),
                }],
            )
            .unwrap();
        let parsed: JsonValue = serde_json::from_str(&diff.after).unwrap();
        assert_eq!(parsed["mcpServers"]["a"]["command"], "x");
        assert_eq!(parsed["mcpServers"]["b"]["command"], "y");

        // Same for arrays: `[ {..}]` with the bracket on the last item's line
        std::fs::write(&path, "{\n  \"hooks\": [\n    {\"command\": \"x\"}]\n}\n").unwrap();
        let diff = patcher
            .plan_patch(
                &path,
                &[PatchOp::UpsertArrayItem {
                    key: "hooks".into(),
                    match_json: None,
                    value_json: json!({ "command": "y" }).to_string(),
                }],
            )
            .unwrap();
        let parsed: JsonValue = serde_json::from_str(&diff.after).unwrap();
        assert_eq!(parsed["hooks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn encode_decode_key_path_handles_dots_via_json_pointer() {
        assert_eq!(encode_key_path(&["mcpServers", "postgres"]), "mcpServers.postgres");
        assert_eq!(
            decode_key_path("mcpServers.postgres").unwrap(),
            vec!["mcpServers", "postgres"]
        );

        let dotted = encode_key_path(&["mcpServers", "my.server"]);
        assert_eq!(dotted, "/mcpServers/my.server");
        assert_eq!(
            decode_key_path(&dotted).unwrap(),
            vec!["mcpServers", "my.server"]
        );
    }
}
