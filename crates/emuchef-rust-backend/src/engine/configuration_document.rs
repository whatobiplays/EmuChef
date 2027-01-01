use std::collections::BTreeMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_LITERAL_BYTES: usize = 64 * 1024;
const MAX_WRITES: usize = 4096;

/// Syntax used by one supported application configuration artifact.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ConfigurationFormat {
    /// One assignment per line with unrelated lines retained byte-for-byte.
    #[serde(rename = "key_value/v1")]
    KeyValueV1,
    /// Strict JSON with only managed object members changed.
    #[serde(rename = "json/v1")]
    JsonV1,
}

/// Source tier used to choose the value for a managed property.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WritePriority {
    /// Fallback value for any device in the supported population.
    Generic,
    /// Value selected for a device manufacturer.
    Brand,
    /// Value selected for a device model.
    Model,
    /// Value explicitly selected by the user.
    User,
}

impl WritePriority {
    fn rank(self) -> u8 {
        match self {
            Self::Generic => 0,
            Self::Brand => 1,
            Self::Model => 2,
            Self::User => 3,
        }
    }
}

/// A requested change to one managed configuration property.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum WriteOperation {
    /// Store the supplied value.
    Set(Value),
    /// Remove the managed value while preserving unrelated properties.
    Clear,
    /// The caller resolved the authored reset before composition.
    Reset(Value),
    /// Leave the current source value unchanged.
    Omit,
}

/// Provenance and resolved operation for one managed property write.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ManagedWrite {
    /// Stable identity of the authored property.
    pub property_id: String,
    /// Object member path or line key selected by the property.
    pub path: Vec<String>,
    /// Tier used to resolve competing recommendations.
    pub priority: WritePriority,
    /// Position in the stable reviewed recipe or operation order.
    pub order: u64,
    /// Resolved action to apply to the property.
    pub operation: WriteOperation,
}

/// One exact source or output token shown in the approved write preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReviewSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub text: String,
}

/// The source and output spans for one winning managed property write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReviewChange {
    pub property_id: String,
    pub path: Vec<String>,
    pub operation: &'static str,
    pub source: Option<ReviewSpan>,
    pub output: Option<ReviewSpan>,
    pub sensitive: bool,
}

/// Failure encountered while composing a source-preserving configuration document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ComposeError {
    DocumentTooLarge,
    TooManyWrites,
    InvalidDocument,
    UnsupportedPath,
    InvalidValue,
    RequiredPropertyMissing,
    DuplicateManagedProperty,
    AmbiguousWriterOrder,
    OverlappingManagedPaths,
}

/// Applies managed writes while retaining every unrelated source byte.
pub(super) fn compose_document(
    format: ConfigurationFormat,
    source: &[u8],
    writes: &[ManagedWrite],
) -> Result<Vec<u8>, ComposeError> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err(ComposeError::DocumentTooLarge);
    }
    if writes.len() > MAX_WRITES {
        return Err(ComposeError::TooManyWrites);
    }
    let winners = select_winners(writes)?;
    match format {
        ConfigurationFormat::KeyValueV1 => compose_key_value(source, &winners),
        ConfigurationFormat::JsonV1 => compose_json(source, &winners),
    }
}

/// Rejects a composed configuration that omits a required managed property.
pub(super) fn validate_required_properties(
    format: ConfigurationFormat,
    document: &[u8],
    required_paths: &[Vec<String>],
) -> Result<(), ComposeError> {
    for path in required_paths {
        if review_span(format, document, path)?.is_none() {
            return Err(ComposeError::RequiredPropertyMissing);
        }
    }
    Ok(())
}

/// Returns exact byte spans for each winning property write without including unrelated values.
pub(super) fn review_changes(
    format: ConfigurationFormat,
    source: &[u8],
    output: &[u8],
    writes: &[ManagedWrite],
    sensitive_paths: &[Vec<String>],
) -> Result<Vec<ReviewChange>, ComposeError> {
    select_winners(writes)?
        .into_iter()
        .map(|write| {
            let operation = match &write.operation {
                WriteOperation::Set(_) => "set",
                WriteOperation::Clear => "clear",
                WriteOperation::Reset(_) => "reset",
                WriteOperation::Omit => return Err(ComposeError::InvalidValue),
            };
            let source = review_span(format, source, &write.path)?;
            // A scalar binding cannot establish the sensitivity of unknown
            // members in an old object or array at that path.
            let structured_source = format == ConfigurationFormat::JsonV1
                && source
                    .as_ref()
                    .is_some_and(|span| span.text.starts_with(['{', '[']));
            Ok(ReviewChange {
                property_id: write.property_id.clone(),
                path: write.path.clone(),
                operation,
                source,
                output: review_span(format, output, &write.path)?,
                sensitive: structured_source
                    || sensitive_paths.iter().any(|path| path == &write.path),
            })
        })
        .collect()
}

fn review_span(
    format: ConfigurationFormat,
    document: &[u8],
    path: &[String],
) -> Result<Option<ReviewSpan>, ComposeError> {
    let range = match format {
        ConfigurationFormat::KeyValueV1 => key_value_value_span(document, path)?,
        ConfigurationFormat::JsonV1 => json_value_span(document, path)?,
    };
    range
        .map(|range| {
            let text = std::str::from_utf8(&document[range.clone()])
                .map_err(|_| ComposeError::InvalidDocument)?
                .to_owned();
            Ok(ReviewSpan {
                start_byte: range.start,
                end_byte: range.end,
                text,
            })
        })
        .transpose()
}

fn key_value_value_span(
    document: &[u8],
    path: &[String],
) -> Result<Option<Range<usize>>, ComposeError> {
    if path.len() != 1 || !key_value_key_is_supported(&path[0]) {
        return Err(ComposeError::UnsupportedPath);
    }
    let text = std::str::from_utf8(document).map_err(|_| ComposeError::InvalidDocument)?;
    let mut found = None;
    let mut line_start = 0;
    while line_start < document.len() {
        let end = document[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| line_start + offset + 1)
            .unwrap_or(document.len());
        let body_end = if end > line_start && document[end - 1] == b'\n' {
            if end - line_start >= 2 && document[end - 2] == b'\r' {
                end - 2
            } else {
                end - 1
            }
        } else {
            end
        };
        let line = &text[line_start..body_end];
        if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
            let equals = line.find('=').ok_or(ComposeError::InvalidDocument)?;
            if line[..equals].trim() == path[0] {
                if found.is_some() {
                    return Err(ComposeError::DuplicateManagedProperty);
                }
                let value_region = key_value_content(&line[equals + 1..]);
                let trimmed_start = value_region.trim_start();
                let trimmed_end = value_region.trim_end();
                let start = line_start + equals + 1 + value_region.len() - trimmed_start.len();
                let end = (line_start + equals + 1 + trimmed_end.len()).max(start);
                found = Some(start..end);
            }
        }
        line_start = end;
    }
    Ok(found)
}

/// Reject comment-prefixed keys while preserving internal `#` characters as keys.
fn key_value_key_is_supported(key: &str) -> bool {
    !key.starts_with('#')
        && crate::authored_models::configuration_property_path_tokens(
            crate::authored_models::AppConfigurationFormatV1::KeyValueV1,
            &[key.to_owned()],
        )
        .is_some()
}

fn json_value_span(document: &[u8], path: &[String]) -> Result<Option<Range<usize>>, ComposeError> {
    if path.is_empty() {
        return Err(ComposeError::UnsupportedPath);
    }
    let mut object = parse_json_object_at(document, 0)?;
    for (index, key) in path.iter().enumerate() {
        let matches = object
            .members
            .iter()
            .filter(|member| member.key == *key)
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err(ComposeError::DuplicateManagedProperty);
        }
        let Some(member) = matches.first().copied() else {
            return Ok(None);
        };
        if index + 1 == path.len() {
            return Ok(Some(member.value.clone()));
        }
        if document.get(member.value.start) != Some(&b'{') {
            return Err(ComposeError::UnsupportedPath);
        }
        object = parse_json_object_at(document, member.value.start)?;
    }
    Err(ComposeError::UnsupportedPath)
}

fn select_winners(writes: &[ManagedWrite]) -> Result<Vec<&ManagedWrite>, ComposeError> {
    let mut grouped = BTreeMap::<Vec<String>, Vec<&ManagedWrite>>::new();
    for write in writes {
        if matches!(write.operation, WriteOperation::Omit) {
            continue;
        }
        if write.property_id.is_empty()
            || write.path.is_empty()
            || write.path.len() > 32
            || write
                .path
                .iter()
                .any(|part| part.is_empty() || part.chars().any(char::is_control))
        {
            return Err(ComposeError::UnsupportedPath);
        }
        if let WriteOperation::Set(value) | WriteOperation::Reset(value) = &write.operation {
            if serde_json::to_vec(value)
                .map_err(|_| ComposeError::InvalidValue)?
                .len()
                > MAX_LITERAL_BYTES
            {
                return Err(ComposeError::InvalidValue);
            }
        }
        grouped.entry(write.path.clone()).or_default().push(write);
    }

    let mut winners = Vec::with_capacity(grouped.len());
    for candidates in grouped.values_mut() {
        candidates.sort_by_key(|write| (write.priority.rank(), write.order));
        if candidates
            .windows(2)
            .any(|pair| pair[0].priority == pair[1].priority && pair[0].order == pair[1].order)
        {
            return Err(ComposeError::AmbiguousWriterOrder);
        }
        winners.push(*candidates.last().expect("a grouped path has a writer"));
    }
    winners.sort_by(|left, right| {
        left.order
            .cmp(&right.order)
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.property_id.cmp(&right.property_id))
    });
    for left in 0..winners.len() {
        for right in (left + 1)..winners.len() {
            let first = &winners[left].path;
            let second = &winners[right].path;
            if first.len() != second.len()
                && (first.starts_with(second) || second.starts_with(first))
            {
                return Err(ComposeError::OverlappingManagedPaths);
            }
        }
    }
    Ok(winners)
}

#[derive(Debug)]
struct Patch {
    range: Range<usize>,
    replacement: Vec<u8>,
}

fn apply_patches(source: &[u8], mut patches: Vec<Patch>) -> Result<Vec<u8>, ComposeError> {
    patches.sort_by_key(|patch| std::cmp::Reverse(patch.range.start));
    let mut output = source.to_vec();
    let mut last_start = source.len().saturating_add(1);
    for patch in patches {
        if patch.range.start > patch.range.end
            || patch.range.end > source.len()
            || patch.range.end > last_start
        {
            return Err(ComposeError::InvalidDocument);
        }
        output.splice(patch.range.clone(), patch.replacement);
        last_start = patch.range.start;
    }
    if output.len() > MAX_DOCUMENT_BYTES {
        return Err(ComposeError::DocumentTooLarge);
    }
    Ok(output)
}

/// RetroArch scans one graphic ASCII token before the separator.
/// An unquoted '#' starts a comment even in the middle of a key.
pub(super) fn retroarch_key_is_representable(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()) && !key.contains(['#', '='])
}

/// RetroArch may read JSON string escapes literally, so quotes, backslashes, and control characters are unsafe.
pub(super) fn retroarch_key_value_string_is_representable(value: &str) -> bool {
    !value.contains(['\\', '"']) && !value.chars().any(char::is_control)
}

/// Checks only winning writes against RetroArch's string escape rules.
pub(super) fn validate_retroarch_key_value_winning_values(
    writes: &[ManagedWrite],
) -> Result<(), ComposeError> {
    for write in select_winners(writes)? {
        if let WriteOperation::Set(value) | WriteOperation::Reset(value) = &write.operation {
            if value
                .as_str()
                .is_some_and(|text| !retroarch_key_value_string_is_representable(text))
            {
                return Err(ComposeError::InvalidValue);
            }
        }
    }
    Ok(())
}

fn compose_key_value(source: &[u8], writes: &[&ManagedWrite]) -> Result<Vec<u8>, ComposeError> {
    std::str::from_utf8(source).map_err(|_| ComposeError::InvalidDocument)?;
    let mut targets = BTreeMap::<String, &ManagedWrite>::new();
    for write in writes {
        if write.path.len() != 1 {
            return Err(ComposeError::UnsupportedPath);
        }
        let key = &write.path[0];
        if !key_value_key_is_supported(key) {
            return Err(ComposeError::UnsupportedPath);
        }
        if let WriteOperation::Set(value) | WriteOperation::Reset(value) = &write.operation {
            if value.is_array() || value.is_object() {
                return Err(ComposeError::InvalidValue);
            }
        }
        targets.insert(write.path[0].clone(), *write);
    }

    let mut seen = BTreeMap::<String, usize>::new();
    let mut patches = Vec::new();
    let mut line_start = 0;
    let mut newline = None;
    while line_start < source.len() {
        let end = source[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| line_start + offset + 1)
            .unwrap_or(source.len());
        let body_end = if end > line_start && source[end - 1] == b'\n' {
            if end - line_start >= 2 && source[end - 2] == b'\r' {
                newline.get_or_insert(b"\r\n".to_vec());
                end - 2
            } else {
                newline.get_or_insert(b"\n".to_vec());
                end - 1
            }
        } else {
            end
        };
        let line = std::str::from_utf8(&source[line_start..body_end])
            .map_err(|_| ComposeError::InvalidDocument)?;
        let trimmed = line.trim();
        if !trimmed.is_empty() && !line.trim_start().starts_with('#') {
            let equals = line.find('=').ok_or(ComposeError::InvalidDocument)?;
            let raw_key = line[..equals].trim();
            if raw_key.is_empty() || raw_key.chars().any(char::is_control) {
                return Err(ComposeError::InvalidDocument);
            }
            let raw_value = key_value_content(&line[equals + 1..]).trim();
            validate_key_value_scalar(raw_value)?;
            if let Some(write) = targets.get(raw_key) {
                let count = seen.entry(raw_key.to_owned()).or_default();
                *count += 1;
                if *count > 1 {
                    return Err(ComposeError::DuplicateManagedProperty);
                }
                match &write.operation {
                    WriteOperation::Clear => patches.push(Patch {
                        range: line_start..end,
                        replacement: Vec::new(),
                    }),
                    WriteOperation::Set(value) | WriteOperation::Reset(value) => {
                        let value_region = key_value_content(&line[equals + 1..]);
                        let trimmed_start = value_region.trim_start();
                        let trimmed_end = value_region.trim_end();
                        let value_start =
                            line_start + equals + 1 + value_region.len() - trimmed_start.len();
                        let value_end =
                            (line_start + equals + 1 + trimmed_end.len()).max(value_start);
                        // RetroArch scans the key up to whitespace before looking for '='.
                        // Repair compact assignments only on lines we are writing.
                        if !line[..equals].ends_with([' ', '\t']) {
                            let separator = line_start + equals;
                            patches.push(Patch {
                                range: separator..separator + 1,
                                replacement: if value_start == separator + 1 {
                                    b" = ".to_vec()
                                } else {
                                    b" =".to_vec()
                                },
                            });
                        }
                        patches.push(Patch {
                            range: value_start..value_end,
                            replacement: serde_json::to_vec(value)
                                .map_err(|_| ComposeError::InvalidValue)?,
                        });
                    }
                    WriteOperation::Omit => unreachable!("omitted writes are filtered"),
                }
            }
        }
        line_start = end;
    }
    let mut additions = Vec::<(&ManagedWrite, Vec<u8>)>::new();
    for (key, write) in &targets {
        if seen.contains_key(key) {
            continue;
        }
        if let WriteOperation::Set(value) | WriteOperation::Reset(value) = &write.operation {
            let encoded = serde_json::to_vec(value).map_err(|_| ComposeError::InvalidValue)?;
            let mut line = key.as_bytes().to_vec();
            line.extend_from_slice(b" = ");
            line.extend(encoded);
            additions.push((*write, line));
        }
    }
    additions.sort_by(|(left, _), (right, _)| {
        left.order
            .cmp(&right.order)
            .then_with(|| left.path.cmp(&right.path))
    });
    if !additions.is_empty() {
        let line_ending = newline.unwrap_or_else(|| b"\n".to_vec());
        let preserve_final_newline = source.ends_with(b"\n");
        let mut append = Vec::new();
        if !source.is_empty() && !source.ends_with(b"\n") {
            append.extend(&line_ending);
        }
        for (index, (_, line)) in additions.iter().enumerate() {
            if index > 0 {
                append.extend(&line_ending);
            }
            append.extend(line);
        }
        if preserve_final_newline {
            append.extend(&line_ending);
        }
        // Filling an empty final value and adding a key can both insert at EOF.
        // Keep them in one patch so the value precedes the new line.
        if let Some(last) = patches
            .last_mut()
            .filter(|patch| patch.range.start == source.len())
        {
            last.replacement.extend(append);
        } else {
            patches.push(Patch {
                range: source.len()..source.len(),
                replacement: append,
            });
        }
    }
    apply_patches(source, patches)
}

/// Returns a setting's scalar content before its first unquoted `#` marker.
pub(crate) fn key_value_content(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else {
                match byte {
                    b'\\' => escaped = true,
                    b'"' => in_quotes = false,
                    _ => {}
                }
            }
        } else {
            match byte {
                b'"' => in_quotes = true,
                b'#' => return &value[..index],
                _ => {}
            }
        }
    }
    value
}

fn validate_key_value_scalar(value: &str) -> Result<(), ComposeError> {
    if let Ok(parsed) = serde_json::from_str::<Value>(value) {
        if parsed.is_array() || parsed.is_object() {
            return Err(ComposeError::InvalidDocument);
        }
        return Ok(());
    }
    if value.starts_with('"')
        || value
            .chars()
            .any(|character| character.is_control() || character == '#' || character == '=')
    {
        return Err(ComposeError::InvalidDocument);
    }
    Ok(())
}

#[derive(Default)]
struct WriteNode<'a> {
    operation: Option<&'a ManagedWrite>,
    children: BTreeMap<String, WriteNode<'a>>,
}

fn write_tree<'a>(writes: &[&'a ManagedWrite]) -> WriteNode<'a> {
    let mut root = WriteNode::default();
    for write in writes {
        let mut node = &mut root;
        for segment in &write.path {
            node = node.children.entry(segment.clone()).or_default();
        }
        node.operation = Some(*write);
    }
    root
}

#[derive(Debug)]
struct JsonMember {
    key: String,
    key_start: usize,
    value: Range<usize>,
    comma_after: Option<usize>,
}

#[derive(Debug)]
struct JsonObject {
    open: usize,
    close: usize,
    members: Vec<JsonMember>,
}

// serde_json validates the full document; this scanner records member spans so edits can retain
// every byte outside the managed properties.
struct JsonScanner<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> JsonScanner<'a> {
    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }

    fn parse_string(&mut self) -> Result<(Range<usize>, String), ComposeError> {
        let start = self.position;
        if self.bytes.get(self.position) != Some(&b'"') {
            return Err(ComposeError::InvalidDocument);
        }
        self.position += 1;
        let mut escaped = false;
        while let Some(byte) = self.bytes.get(self.position).copied() {
            self.position += 1;
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                let range = start..self.position;
                let value = serde_json::from_slice(&self.bytes[range.clone()])
                    .map_err(|_| ComposeError::InvalidDocument)?;
                return Ok((range, value));
            }
        }
        Err(ComposeError::InvalidDocument)
    }

    fn parse_value(&mut self) -> Result<Range<usize>, ComposeError> {
        self.skip_whitespace();
        let start = self.position;
        match self.bytes.get(self.position).copied() {
            Some(b'"') => {
                self.parse_string()?;
            }
            Some(b'{') => {
                self.parse_object()?;
            }
            Some(b'[') => {
                self.position += 1;
                self.skip_whitespace();
                if self.bytes.get(self.position) != Some(&b']') {
                    loop {
                        self.parse_value()?;
                        self.skip_whitespace();
                        match self.bytes.get(self.position) {
                            Some(b',') => {
                                self.position += 1;
                                self.skip_whitespace();
                            }
                            Some(b']') => break,
                            _ => return Err(ComposeError::InvalidDocument),
                        }
                    }
                }
                if self.bytes.get(self.position) != Some(&b']') {
                    return Err(ComposeError::InvalidDocument);
                }
                self.position += 1;
            }
            Some(_) => {
                while self.bytes.get(self.position).is_some_and(|byte| {
                    !byte.is_ascii_whitespace() && !matches!(byte, b',' | b']' | b'}')
                }) {
                    self.position += 1;
                }
                if self.position == start {
                    return Err(ComposeError::InvalidDocument);
                }
            }
            None => return Err(ComposeError::InvalidDocument),
        }
        Ok(start..self.position)
    }

    fn parse_object(&mut self) -> Result<JsonObject, ComposeError> {
        let open = self.position;
        if self.bytes.get(open) != Some(&b'{') {
            return Err(ComposeError::InvalidDocument);
        }
        self.position += 1;
        self.skip_whitespace();
        let mut members = Vec::new();
        if self.bytes.get(self.position) == Some(&b'}') {
            let close = self.position;
            self.position += 1;
            return Ok(JsonObject {
                open,
                close,
                members,
            });
        }
        loop {
            self.skip_whitespace();
            let key_start = self.position;
            let (key_range, key) = self.parse_string()?;
            self.skip_whitespace();
            if self.bytes.get(self.position) != Some(&b':') {
                return Err(ComposeError::InvalidDocument);
            }
            self.position += 1;
            let value = self.parse_value()?;
            self.skip_whitespace();
            let comma_after = if self.bytes.get(self.position) == Some(&b',') {
                let comma = self.position;
                self.position += 1;
                Some(comma)
            } else {
                None
            };
            members.push(JsonMember {
                key,
                key_start,
                value,
                comma_after,
            });
            if comma_after.is_some() {
                continue;
            }
            if self.bytes.get(self.position) != Some(&b'}') {
                return Err(ComposeError::InvalidDocument);
            }
            let close = self.position;
            self.position += 1;
            let _ = key_range;
            return Ok(JsonObject {
                open,
                close,
                members,
            });
        }
    }
}

fn parse_json_object_at(source: &[u8], position: usize) -> Result<JsonObject, ComposeError> {
    let mut scanner = JsonScanner {
        bytes: source,
        position,
    };
    scanner.skip_whitespace();
    scanner.parse_object()
}

fn compose_json(source: &[u8], writes: &[&ManagedWrite]) -> Result<Vec<u8>, ComposeError> {
    let mut deserializer = serde_json::Deserializer::from_slice(source);
    let document =
        Value::deserialize(&mut deserializer).map_err(|_| ComposeError::InvalidDocument)?;
    deserializer
        .end()
        .map_err(|_| ComposeError::InvalidDocument)?;
    if !document.is_object() {
        return Err(ComposeError::InvalidDocument);
    }
    let root = parse_json_object_at(source, 0)?;
    let tree = write_tree(writes);
    let mut patches = Vec::new();
    collect_json_patches(source, &root, &tree, &mut patches)?;
    let output = apply_patches(source, patches)?;
    let mut verified = serde_json::Deserializer::from_slice(&output);
    let value = Value::deserialize(&mut verified).map_err(|_| ComposeError::InvalidDocument)?;
    verified.end().map_err(|_| ComposeError::InvalidDocument)?;
    if !value.is_object() {
        return Err(ComposeError::InvalidDocument);
    }
    Ok(output)
}

fn collect_json_patches(
    source: &[u8],
    object: &JsonObject,
    node: &WriteNode<'_>,
    patches: &mut Vec<Patch>,
) -> Result<(), ComposeError> {
    let mut additions = Vec::<(String, Value)>::new();
    let mut clear_indices = Vec::new();
    for (key, child) in &node.children {
        let matches = object
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.key == *key)
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err(ComposeError::DuplicateManagedProperty);
        }
        if let Some((index, member)) = matches.first().copied() {
            if let Some(write) = child.operation {
                if !child.children.is_empty() {
                    return Err(ComposeError::OverlappingManagedPaths);
                }
                match &write.operation {
                    WriteOperation::Set(value) | WriteOperation::Reset(value) => {
                        patches.push(Patch {
                            range: member.value.clone(),
                            replacement: serde_json::to_vec(value)
                                .map_err(|_| ComposeError::InvalidValue)?,
                        })
                    }
                    WriteOperation::Clear => {
                        clear_indices.push(index);
                    }
                    WriteOperation::Omit => unreachable!("omitted writes are filtered"),
                }
            } else {
                let nested = parse_json_object_at(source, member.value.start)
                    .map_err(|_| ComposeError::UnsupportedPath)?;
                if source.get(member.value.start) != Some(&b'{') {
                    return Err(ComposeError::UnsupportedPath);
                }
                collect_json_patches(source, &nested, child, patches)?;
            }
        } else if let Some(value) = nested_write_value(child)? {
            additions.push((key.clone(), value));
        }
    }
    clear_indices.sort_unstable();
    push_json_clear_patches(object, &clear_indices, patches)?;
    if !additions.is_empty() {
        let (position, insertion) = json_insertion(
            source,
            object,
            additions,
            object.members.len().saturating_sub(clear_indices.len()) > 0,
        )?;
        patches.push(Patch {
            range: position..position,
            replacement: insertion,
        });
    }
    Ok(())
}

fn push_json_clear_patches(
    object: &JsonObject,
    clear_indices: &[usize],
    patches: &mut Vec<Patch>,
) -> Result<(), ComposeError> {
    let mut indices = clear_indices.iter().copied().peekable();
    while let Some(start_index) = indices.next() {
        let mut end_index = start_index;
        while indices.peek().copied() == Some(end_index + 1) {
            end_index = indices.next().expect("the next clear index was observed");
        }
        let start = if start_index == 0 {
            object.members[start_index].key_start
        } else if end_index + 1 == object.members.len() {
            object.members[start_index - 1]
                .comma_after
                .ok_or(ComposeError::InvalidDocument)?
        } else {
            object.members[start_index].key_start
        };
        let end = if end_index + 1 < object.members.len() {
            object.members[end_index]
                .comma_after
                .ok_or(ComposeError::InvalidDocument)?
                + 1
        } else {
            object.members[end_index].value.end
        };
        patches.push(Patch {
            range: start..end,
            replacement: Vec::new(),
        });
    }
    Ok(())
}

fn nested_write_value(node: &WriteNode<'_>) -> Result<Option<Value>, ComposeError> {
    if let Some(write) = node.operation {
        if !node.children.is_empty() {
            return Err(ComposeError::OverlappingManagedPaths);
        }
        return match &write.operation {
            WriteOperation::Set(value) | WriteOperation::Reset(value) => Ok(Some(value.clone())),
            WriteOperation::Clear | WriteOperation::Omit => Ok(None),
        };
    }
    let mut object = serde_json::Map::new();
    for (key, child) in &node.children {
        if let Some(value) = nested_write_value(child)? {
            object.insert(key.clone(), value);
        }
    }
    if object.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Object(object)))
    }
}

fn json_insertion(
    source: &[u8],
    object: &JsonObject,
    additions: Vec<(String, Value)>,
    has_existing_members: bool,
) -> Result<(usize, Vec<u8>), ComposeError> {
    let multiline = source[object.open..object.close].contains(&b'\n');
    let key_indent = if let Some(first) = object.members.first() {
        let line_start = source[..first.key_start]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|position| position + 1)
            .unwrap_or(object.open + 1);
        source[line_start..first.key_start]
            .iter()
            .copied()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .collect::<Vec<_>>()
    } else {
        let parent_indent_start = source[..object.open]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|position| position + 1)
            .unwrap_or(0);
        let mut indent = source[parent_indent_start..object.open]
            .iter()
            .copied()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .collect::<Vec<_>>();
        indent.extend(b"  ");
        indent
    };
    let newline = if source[object.open..object.close]
        .windows(2)
        .any(|pair| pair == b"\r\n")
    {
        b"\r\n".as_slice()
    } else {
        b"\n".as_slice()
    };
    let colon_space = if source[object.open..object.close]
        .windows(2)
        .any(|pair| pair == b": ")
    {
        b": ".as_slice()
    } else {
        b":".as_slice()
    };
    let mut insertion = Vec::new();
    for (index, (key, value)) in additions.iter().enumerate() {
        if index == 0 {
            if has_existing_members {
                insertion.push(b',');
            }
            if multiline {
                insertion.extend(newline);
                insertion.extend(&key_indent);
            } else if has_existing_members {
                insertion.push(b' ');
            }
        } else if multiline {
            insertion.push(b',');
            insertion.extend(newline);
            insertion.extend(&key_indent);
        } else {
            insertion.extend(b", ");
        }
        insertion.extend(serde_json::to_vec(key).map_err(|_| ComposeError::InvalidValue)?);
        insertion.extend(colon_space);
        insertion.extend(serde_json::to_vec(value).map_err(|_| ComposeError::InvalidValue)?);
    }
    let position = object
        .members
        .last()
        .map(|member| member.value.end)
        .unwrap_or(object.open + 1);
    Ok((position, insertion))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(
        id: &str,
        path: &[&str],
        priority: WritePriority,
        order: u64,
        operation: WriteOperation,
    ) -> ManagedWrite {
        ManagedWrite {
            property_id: id.to_owned(),
            path: path.iter().map(|part| (*part).to_owned()).collect(),
            priority,
            order,
            operation,
        }
    }

    #[test]
    fn explicit_user_beats_model_brand_and_generic_and_later_equal_tier_wins() {
        let writes = [
            write(
                "generic",
                &["mode"],
                WritePriority::Generic,
                8,
                WriteOperation::Set(json!("g")),
            ),
            write(
                "brand",
                &["mode"],
                WritePriority::Brand,
                2,
                WriteOperation::Set(json!("b")),
            ),
            write(
                "model-old",
                &["mode"],
                WritePriority::Model,
                1,
                WriteOperation::Set(json!("m1")),
            ),
            write(
                "model-new",
                &["mode"],
                WritePriority::Model,
                3,
                WriteOperation::Set(json!("m2")),
            ),
            write(
                "user",
                &["mode"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!("u")),
            ),
        ];
        let output =
            compose_document(ConfigurationFormat::JsonV1, br#"{"mode":"old"}"#, &writes).unwrap();
        assert_eq!(output, br#"{"mode":"u"}"#);
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"mode":"old"}"#,
            &writes[..4],
        )
        .unwrap();
        assert_eq!(output, br#"{"mode":"m2"}"#);
    }

    #[test]
    fn configuration_format_uses_the_supported_versioned_names() {
        assert_eq!(
            serde_json::from_str::<ConfigurationFormat>("\"key_value/v1\"").unwrap(),
            ConfigurationFormat::KeyValueV1
        );
        assert_eq!(
            serde_json::from_str::<ConfigurationFormat>("\"json/v1\"").unwrap(),
            ConfigurationFormat::JsonV1
        );
    }

    #[test]
    fn key_value_replacement_preserves_comments_order_crlf_and_missing_final_newline() {
        let source = b"# keep\r\nunknown = x\r\nvideo_threaded = false";
        let output = compose_document(
            ConfigurationFormat::KeyValueV1,
            source,
            &[write(
                "threaded",
                &["video_threaded"],
                WritePriority::User,
                1,
                WriteOperation::Set(json!(true)),
            )],
        )
        .unwrap();
        assert_eq!(output, b"# keep\r\nunknown = x\r\nvideo_threaded = true");
    }

    #[test]
    fn key_value_replacement_preserves_inline_comments_and_quoted_hashes() {
        let source = b"driver = \"old#driver\"   # keep managed comment\r\nunmanaged = bare # keep unmanaged comment\nquoted = \"left#right\" # keep quoted hash\nescaped = \"left\\\"#right\" # keep escaped quote\n";
        let writes = [write(
            "driver",
            &["driver"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!("new#driver")),
        )];
        let output = compose_document(ConfigurationFormat::KeyValueV1, source, &writes).unwrap();
        assert_eq!(
            output,
            b"driver = \"new#driver\"   # keep managed comment\r\nunmanaged = bare # keep unmanaged comment\nquoted = \"left#right\" # keep quoted hash\nescaped = \"left\\\"#right\" # keep escaped quote\n"
        );

        let changes = review_changes(
            ConfigurationFormat::KeyValueV1,
            source,
            &output,
            &writes,
            &[],
        )
        .unwrap();
        assert_eq!(changes[0].source.as_ref().unwrap().text, "\"old#driver\"");
        assert_eq!(changes[0].output.as_ref().unwrap().text, "\"new#driver\"");
    }

    #[test]
    fn required_properties_follow_the_composed_winner() {
        let required_path = vec!["video_threaded".to_owned()];
        let source = b"video_threaded=true\n";
        let clear_wins = [
            write(
                "VideoSetting",
                &["video_threaded"],
                WritePriority::Model,
                0,
                WriteOperation::Reset(json!(true)),
            ),
            write(
                "VideoSetting",
                &["video_threaded"],
                WritePriority::User,
                1,
                WriteOperation::Clear,
            ),
        ];
        let cleared = compose_document(ConfigurationFormat::KeyValueV1, source, &clear_wins)
            .expect("compose the higher-priority clear");
        assert_eq!(cleared, b"");
        assert_eq!(
            validate_required_properties(
                ConfigurationFormat::KeyValueV1,
                &cleared,
                std::slice::from_ref(&required_path),
            ),
            Err(ComposeError::RequiredPropertyMissing)
        );

        let reset_wins = [
            write(
                "VideoSetting",
                &["video_threaded"],
                WritePriority::Model,
                0,
                WriteOperation::Clear,
            ),
            write(
                "VideoSetting",
                &["video_threaded"],
                WritePriority::User,
                1,
                WriteOperation::Reset(json!(true)),
            ),
        ];
        let restored = compose_document(ConfigurationFormat::KeyValueV1, source, &reset_wins)
            .expect("compose the higher-priority reset");
        assert_eq!(restored, b"video_threaded = true\n");
        assert_eq!(
            validate_required_properties(
                ConfigurationFormat::KeyValueV1,
                &restored,
                std::slice::from_ref(&required_path),
            ),
            Ok(())
        );
    }

    #[test]
    fn key_value_clear_removes_only_the_managed_line_and_append_is_deterministic() {
        let source = b"a=1\nb=2\n";
        let output = compose_document(
            ConfigurationFormat::KeyValueV1,
            source,
            &[
                write("a", &["a"], WritePriority::User, 0, WriteOperation::Clear),
                write(
                    "c",
                    &["c"],
                    WritePriority::User,
                    2,
                    WriteOperation::Set(json!("")),
                ),
            ],
        )
        .unwrap();
        assert_eq!(output, b"b=2\nc = \"\"\n");
    }

    #[test]
    fn key_value_replaces_whitespace_only_values_and_rejects_unrepresentable_keys() {
        let output = compose_document(
            ConfigurationFormat::KeyValueV1,
            b"option=   \n",
            &[write(
                "option",
                &["option"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!("x")),
            )],
        )
        .unwrap();
        assert_eq!(output, b"option =   \"x\"\n");

        for key in [
            "#comment",
            "a=b",
            " spaced",
            "trailing ",
            "a\tb",
            "a/b",
            r"a\b",
        ] {
            let error = compose_document(
                ConfigurationFormat::KeyValueV1,
                b"",
                &[write(
                    "bad",
                    &[key],
                    WritePriority::User,
                    0,
                    WriteOperation::Set(json!(1)),
                )],
            )
            .unwrap_err();
            assert_eq!(error, ComposeError::UnsupportedPath);
        }
        let literal = write(
            "literal",
            &["video threaded"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!(true)),
        );
        assert_eq!(
            validate_required_properties(
                ConfigurationFormat::KeyValueV1,
                b"video threaded = true\n",
                std::slice::from_ref(&literal.path)
            ),
            Ok(())
        );
        assert_eq!(
            compose_document(
                ConfigurationFormat::JsonV1,
                br#"{"video threaded":false}"#,
                &[literal]
            )
            .unwrap(),
            br#"{"video threaded":true}"#
        );
    }

    #[test]
    fn key_value_uses_generic_key_contract_for_composition_and_review() {
        let unicode = write(
            "unicode",
            &["vidéo réglage"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!("new")),
        );
        let source = "# keep = comment\nvidéo réglage = old\n".as_bytes();
        let writes = [unicode];
        let output = compose_document(ConfigurationFormat::KeyValueV1, source, &writes).unwrap();
        assert_eq!(
            output,
            "# keep = comment\nvidéo réglage = \"new\"\n".as_bytes()
        );
        validate_required_properties(
            ConfigurationFormat::KeyValueV1,
            &output,
            &writes
                .iter()
                .map(|write| write.path.clone())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let changes = review_changes(
            ConfigurationFormat::KeyValueV1,
            source,
            &output,
            &writes,
            &[],
        )
        .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].source.as_ref().unwrap().text, "old");
        assert_eq!(changes[0].output.as_ref().unwrap().text, "\"new\"");
    }

    #[test]
    fn key_value_preserves_internal_hash_keys_and_comment_lines() {
        let hash_key = write(
            "hash",
            &["a#b"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!(1)),
        );
        let source = b"# keep = comment\na#b=0\n";
        let writes = [hash_key];
        let output = compose_document(ConfigurationFormat::KeyValueV1, source, &writes).unwrap();
        assert_eq!(output, b"# keep = comment\na#b = 1\n");
        validate_required_properties(
            ConfigurationFormat::KeyValueV1,
            &output,
            &[writes[0].path.clone()],
        )
        .unwrap();
        let changes = review_changes(
            ConfigurationFormat::KeyValueV1,
            source,
            &output,
            &writes,
            &[],
        )
        .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].source.as_ref().unwrap().text, "0");
        assert_eq!(changes[0].output.as_ref().unwrap().text, "1");
        assert!(!retroarch_key_is_representable("a#b"));
    }

    #[test]
    fn key_value_fills_an_empty_last_value_before_appending_a_missing_key() {
        let writes = [
            write(
                "a",
                &["a"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!("x")),
            ),
            write(
                "b",
                &["b"],
                WritePriority::User,
                1,
                WriteOperation::Set(json!(1)),
            ),
        ];
        for (source, expected) in [
            ("a=", "a = \"x\"\nb = 1"),
            ("a=  ", "a =  \"x\"\nb = 1"),
            ("a=\n", "a = \"x\"\nb = 1\n"),
            ("keep=1\r\na=  ", "keep=1\r\na =  \"x\"\r\nb = 1"),
            ("a\t=  old # keep", "a\t=  \"x\" # keep\nb = 1"),
        ] {
            let output =
                compose_document(ConfigurationFormat::KeyValueV1, source.as_bytes(), &writes)
                    .unwrap();
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn key_value_composer_accepts_json_encoded_strings_for_generic_targets() {
        for value in [r"a\b", "a\"b", "a\nb", "a\tb", "a\0b"] {
            for operation in [
                WriteOperation::Set(json!(value)),
                WriteOperation::Reset(json!(value)),
            ] {
                let writes = [write("a", &["a"], WritePriority::User, 0, operation)];
                for source in [b"a=old".as_slice(), b""] {
                    let output =
                        compose_document(ConfigurationFormat::KeyValueV1, source, &writes).unwrap();
                    let rendered = std::str::from_utf8(&output).unwrap();
                    let encoded = rendered
                        .split_once('=')
                        .expect("composed key-value assignment")
                        .1
                        .trim();
                    assert_eq!(
                        serde_json::from_str::<Value>(encoded).unwrap(),
                        json!(value)
                    );
                    assert_eq!(
                        review_changes(
                            ConfigurationFormat::KeyValueV1,
                            source,
                            &output,
                            &writes,
                            &[],
                        )
                        .unwrap()
                        .len(),
                        1
                    );
                }
                let json = compose_document(ConfigurationFormat::JsonV1, b"{}", &writes).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&json).unwrap()["a"], value);
            }
        }
        let source = br#"keep="a\\b""#;
        let writes = [write(
            "a",
            &["a"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!("café #1")),
        )];
        let output = compose_document(ConfigurationFormat::KeyValueV1, source, &writes).unwrap();
        assert_eq!(output, "keep=\"a\\\\b\"\na = \"café #1\"".as_bytes());
    }

    #[test]
    fn key_value_rejects_structured_set_and_reset_values_for_replace_and_append() {
        for source in [b"mode=true\n".as_slice(), b"# no managed value\n"] {
            for operation in [
                WriteOperation::Set(json!(["one", "two"])),
                WriteOperation::Set(json!({"enabled": true})),
                WriteOperation::Reset(json!(["one", "two"])),
                WriteOperation::Reset(json!({"enabled": true})),
            ] {
                let write = write("mode", &["mode"], WritePriority::User, 0, operation);
                assert_eq!(
                    compose_document(ConfigurationFormat::KeyValueV1, source, &[write]),
                    Err(ComposeError::InvalidValue)
                );
            }
        }
    }

    #[test]
    fn json_clear_and_insert_keeps_the_object_valid() {
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"a":1}"#,
            &[
                write(
                    "clear-a",
                    &["a"],
                    WritePriority::User,
                    0,
                    WriteOperation::Clear,
                ),
                write(
                    "set-b",
                    &["b"],
                    WritePriority::User,
                    1,
                    WriteOperation::Set(json!(2)),
                ),
            ],
        )
        .unwrap();
        assert_eq!(output, br#"{"b":2}"#);

        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"a":1,"b":2}"#,
            &[
                write(
                    "clear-a",
                    &["a"],
                    WritePriority::User,
                    0,
                    WriteOperation::Clear,
                ),
                write(
                    "clear-b",
                    &["b"],
                    WritePriority::User,
                    1,
                    WriteOperation::Clear,
                ),
                write(
                    "set-c",
                    &["c"],
                    WritePriority::User,
                    2,
                    WriteOperation::Set(json!(3)),
                ),
            ],
        )
        .unwrap();
        assert_eq!(output, br#"{"c":3}"#);
    }

    #[test]
    fn key_value_keeps_unmanaged_duplicates_but_rejects_duplicate_managed_keys() {
        let writes = [write(
            "managed",
            &["managed"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!(1)),
        )];
        let output = compose_document(
            ConfigurationFormat::KeyValueV1,
            b"u=1\nu=2\nmanaged=0\n",
            &writes,
        )
        .unwrap();
        assert!(output.starts_with(b"u=1\nu=2\n"));
        let error = compose_document(
            ConfigurationFormat::KeyValueV1,
            b"managed=0\nmanaged=1\n",
            &writes,
        )
        .unwrap_err();
        assert_eq!(error, ComposeError::DuplicateManagedProperty);
    }

    #[test]
    fn omit_does_not_replace_existing_value_and_empty_string_is_distinct_from_clear() {
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"empty":"old","kept":"yes"}"#,
            &[
                write(
                    "omit",
                    &["kept"],
                    WritePriority::User,
                    1,
                    WriteOperation::Omit,
                ),
                write(
                    "empty",
                    &["empty"],
                    WritePriority::User,
                    2,
                    WriteOperation::Set(json!("")),
                ),
                write(
                    "clear",
                    &["gone"],
                    WritePriority::User,
                    3,
                    WriteOperation::Clear,
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap(),
            json!({"empty":"", "kept":"yes"})
        );
    }

    #[test]
    fn json_replaces_nested_value_without_reformatting_other_bytes() {
        let source = b"{\r\n  \"other\":  [1,  2],\r\n  \"video\": { \"mode\" : \"old\" }\r\n}";
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            source,
            &[write(
                "mode",
                &["video", "mode"],
                WritePriority::User,
                1,
                WriteOperation::Set(json!("new")),
            )],
        )
        .unwrap();
        assert_eq!(
            output,
            b"{\r\n  \"other\":  [1,  2],\r\n  \"video\": { \"mode\" : \"new\" }\r\n}"
        );
    }

    #[test]
    fn json_inserts_nested_members_and_deletes_a_managed_member() {
        let source = b"{\n  \"remove\": true,\n  \"keep\": 1\n}";
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            source,
            &[
                write(
                    "remove",
                    &["remove"],
                    WritePriority::User,
                    0,
                    WriteOperation::Clear,
                ),
                write(
                    "new",
                    &["display", "mode"],
                    WritePriority::User,
                    1,
                    WriteOperation::Set(json!("fast")),
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap(),
            json!({"keep":1,"display":{"mode":"fast"}})
        );
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("\n  \"display\":"));
    }

    #[test]
    fn json_insertion_preserves_compact_layout_and_escaped_key_identity() {
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"a":1}"#,
            &[write(
                "escaped",
                &["a/b"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!(2)),
            )],
        )
        .unwrap();
        assert_eq!(output, br#"{"a":1, "a/b":2}"#);
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"a\/b":1}"#,
            &[write(
                "escaped",
                &["a/b"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!(2)),
            )],
        )
        .unwrap();
        assert_eq!(output, br#"{"a\/b":2}"#);
    }

    #[test]
    fn json_rejects_comments_trailing_data_and_duplicate_managed_members() {
        let managed = [write(
            "mode",
            &["mode"],
            WritePriority::User,
            0,
            WriteOperation::Set(json!(1)),
        )];
        for source in [b"{/* comment */}".as_slice(), b"{} trailing"] {
            assert_eq!(
                compose_document(ConfigurationFormat::JsonV1, source, &managed).unwrap_err(),
                ComposeError::InvalidDocument
            );
        }
        assert_eq!(
            compose_document(
                ConfigurationFormat::JsonV1,
                br#"{"mode":1,"mode":2}"#,
                &managed
            )
            .unwrap_err(),
            ComposeError::DuplicateManagedProperty
        );
        let unknown_duplicates = compose_document(
            ConfigurationFormat::JsonV1,
            br#"{"u":1,"u":2}"#,
            &[write(
                "mode",
                &["mode"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!(3)),
            )],
        )
        .unwrap();
        assert!(String::from_utf8(unknown_duplicates)
            .unwrap()
            .contains("\"u\":1,\"u\":2"));
    }

    #[test]
    fn overlapping_paths_and_equal_order_writers_are_rejected() {
        let overlap = [
            write(
                "parent",
                &["video"],
                WritePriority::User,
                0,
                WriteOperation::Set(json!({})),
            ),
            write(
                "child",
                &["video", "mode"],
                WritePriority::User,
                1,
                WriteOperation::Set(json!("fast")),
            ),
        ];
        assert_eq!(
            compose_document(ConfigurationFormat::JsonV1, b"{}", &overlap).unwrap_err(),
            ComposeError::OverlappingManagedPaths
        );
        let tied = [
            write(
                "a",
                &["mode"],
                WritePriority::Model,
                1,
                WriteOperation::Set(json!(1)),
            ),
            write(
                "b",
                &["mode"],
                WritePriority::Model,
                1,
                WriteOperation::Set(json!(2)),
            ),
        ];
        assert_eq!(
            compose_document(ConfigurationFormat::JsonV1, b"{}", &tied).unwrap_err(),
            ComposeError::AmbiguousWriterOrder
        );
    }

    #[test]
    fn strict_json_requires_a_top_level_object_and_key_value_requires_utf8() {
        assert_eq!(
            compose_document(ConfigurationFormat::JsonV1, b"[]", &[]).unwrap_err(),
            ComposeError::InvalidDocument
        );
        assert_eq!(
            compose_document(ConfigurationFormat::KeyValueV1, &[0xff], &[]).unwrap_err(),
            ComposeError::InvalidDocument
        );
    }

    #[test]
    fn review_spans_show_exact_key_value_change_and_redact_sensitive_values() {
        let write = write(
            "threaded_video",
            &["video_threaded"],
            WritePriority::User,
            0,
            WriteOperation::Set(Value::Bool(true)),
        );
        let source = b"video_threaded = false\nunmanaged = secret-marker\n";
        let output = compose_document(
            ConfigurationFormat::KeyValueV1,
            source,
            std::slice::from_ref(&write),
        )
        .unwrap();
        let visible = review_changes(
            ConfigurationFormat::KeyValueV1,
            source,
            &output,
            std::slice::from_ref(&write),
            &[],
        )
        .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].source.as_ref().unwrap().text, "false");
        assert_eq!(visible[0].output.as_ref().unwrap().text, "true");
        assert_eq!(
            &source[visible[0].source.as_ref().unwrap().start_byte
                ..visible[0].source.as_ref().unwrap().end_byte],
            b"false"
        );
        assert!(!format!("{visible:?}").contains("secret-marker"));

        let redacted = review_changes(
            ConfigurationFormat::KeyValueV1,
            source,
            &output,
            &[write],
            &[vec!["video_threaded".to_owned()]],
        )
        .unwrap();
        assert!(redacted[0].sensitive);
        assert_eq!(redacted[0].source.as_ref().unwrap().text, "false");
        assert_eq!(redacted[0].output.as_ref().unwrap().text, "true");
    }

    #[test]
    fn review_spans_preserve_nested_json_token_offsets() {
        let write = write(
            "gain",
            &["audio", "gain"],
            WritePriority::User,
            0,
            WriteOperation::Set(serde_json::json!(0.75)),
        );
        let source = b"{\n  \"audio\": { \"gain\": 0.5, \"secret\": \"secret-marker\" }\n}\n";
        let output = compose_document(
            ConfigurationFormat::JsonV1,
            source,
            std::slice::from_ref(&write),
        )
        .unwrap();
        let changes =
            review_changes(ConfigurationFormat::JsonV1, source, &output, &[write], &[]).unwrap();
        assert_eq!(changes[0].source.as_ref().unwrap().text, "0.5");
        assert_eq!(changes[0].output.as_ref().unwrap().text, "0.75");
        assert_eq!(
            &output[changes[0].output.as_ref().unwrap().start_byte
                ..changes[0].output.as_ref().unwrap().end_byte],
            b"0.75"
        );
        assert!(!format!("{changes:?}").contains("secret-marker"));
    }

    #[test]
    fn scalar_bindings_do_not_disclose_unclassified_json_members() {
        let clear = write(
            "audio",
            &["audio"],
            WritePriority::User,
            0,
            WriteOperation::Clear,
        );
        for old in [
            br#"{"audio":{"token":"secret-marker"}}"#.as_slice(),
            br#"{"audio":["secret-marker"]}"#,
        ] {
            let spans = review_changes(
                ConfigurationFormat::JsonV1,
                old,
                b"{}",
                std::slice::from_ref(&clear),
                &[],
            )
            .unwrap();
            assert!(spans[0].sensitive);
        }
    }

    #[test]
    fn document_and_inline_literal_limits_are_enforced() {
        assert_eq!(
            compose_document(
                ConfigurationFormat::JsonV1,
                &vec![b' '; MAX_DOCUMENT_BYTES + 1],
                &[]
            )
            .unwrap_err(),
            ComposeError::DocumentTooLarge
        );
        let large = Value::String("x".repeat(MAX_LITERAL_BYTES));
        let write = write(
            "large",
            &["large"],
            WritePriority::User,
            0,
            WriteOperation::Set(large),
        );
        assert_eq!(
            compose_document(ConfigurationFormat::JsonV1, b"{}", &[write]).unwrap_err(),
            ComposeError::InvalidValue
        );
    }
}
