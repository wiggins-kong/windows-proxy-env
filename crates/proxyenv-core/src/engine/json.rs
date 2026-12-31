//! DTOs and JSON (de)serialization matching `AppJsonContext` in `ProxyEngine.cs`:
//! camelCase output, case-insensitive input, `WriteIndented = true` (CRLF on Windows), STJ default
//! encoder escaping, C# property-initializer defaults when omitted vs `null` when explicitly null.
//!
//! Input uses a strict JSON AST parser with:
//! - MaxDepth = 64 (same default as STJ `JsonSerializer` / `JsonDocument`, verified on .NET 10);
//! - document-order duplicate keys preserved for STJ assignment semantics (reference types allow
//!   `null` then overwrite later; value types reject `null`/wrong type immediately);
//! - raw number lexemes (never converted through `f64`, so unknown `1e400` is skipped safely while
//!   `long`/`int` fields reject `.` / `e`/`E` and accept `-0` as 0);
//! - no BOM stripping: a U+FEFF left inside the string (e.g. from a double-BOM file after `ReadAllText`
//!   consumed the first BOM) is invalid JSON and fails, matching C#.

use std::fmt;

#[derive(Clone)]
pub(super) struct ConfigDto {
    pub version: i32,
    pub enabled: bool,
    pub http: bool,
    pub http_host: Option<String>,
    pub http_port: Option<String>,
    pub socks: bool,
    pub scheme: Option<String>,
    pub reuse: bool,
    pub socks_host: Option<String>,
    pub socks_port: Option<String>,
    pub bypass: Option<String>,
    pub auth: bool,
    pub theme: Option<String>,
    pub auth_protected: Option<String>,
    pub username_plain: String,
    pub password_plain: String,
}

impl ConfigDto {
    pub fn new_default() -> Self {
        Self {
            version: 2,
            enabled: false,
            http: false,
            http_host: Some(String::new()),
            http_port: Some(String::new()),
            socks: false,
            scheme: Some("socks5h".to_string()),
            reuse: false,
            socks_host: Some(String::new()),
            socks_port: Some(String::new()),
            bypass: Some(String::new()),
            auth: false,
            theme: Some("system".to_string()),
            auth_protected: None,
            username_plain: String::new(),
            password_plain: String::new(),
        }
    }
}

impl Default for ConfigDto {
    fn default() -> Self { Self::new_default() }
}

impl fmt::Debug for ConfigDto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print credential plaintext or ciphertext in Debug output.
        f.debug_struct("ConfigDto")
            .field("version", &self.version)
            .field("enabled", &self.enabled)
            .field("http", &self.http)
            .field("socks", &self.socks)
            .field("reuse", &self.reuse)
            .field("auth", &self.auth)
            .field("has_auth_protected", &self.auth_protected.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub(super) struct CredentialsDto {
    pub u: Option<String>,
    pub p: Option<String>,
}

impl Default for CredentialsDto {
    fn default() -> Self {
        Self { u: Some(String::new()), p: Some(String::new()) }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct StoredValueDto {
    pub exists: bool,
    pub kind: i32,
    pub protected_value: Option<String>,
}

/// Case-sensitive ordered string map like .NET `Dictionary<string, StoredValueDto>`:
/// keys are already decoded; exact duplicate keys overwrite value in place (keeping first
/// insertion position); keys differing only in case remain distinct until `ReadStoredMap`
/// canonicalizes them. A `None` value represents a JSON `null` map entry value (which STJ allows
/// temporarily in `Dictionary<string, StoredValueDto>` and a later duplicate key can overwrite;
/// `FromStoredDto` rejects any surviving null at `ReadStoredMap` time).
#[derive(Clone, Debug, Default)]
pub(super) struct RawMap(pub Vec<(String, Option<StoredValueDto>)>);

impl RawMap {
    pub fn insert(&mut self, key: String, value: Option<StoredValueDto>) {
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            self.0.push((key, value));
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct PendingDto {
    pub pre_batch: Option<RawMap>,
    pub planned: Option<RawMap>,
    pub attempted_items: Option<Vec<Option<String>>>,
    pub had_previous_config: bool,
    pub previous_config: Option<ConfigDto>,
    pub backup_name: Option<String>,
}

impl PendingDto {
    pub fn new_default() -> Self {
        Self {
            pre_batch: Some(RawMap::default()),
            planned: Some(RawMap::default()),
            attempted_items: Some(Vec::new()),
            had_previous_config: false,
            previous_config: None,
            backup_name: None,
        }
    }
}

impl Default for PendingDto {
    fn default() -> Self { Self::new_default() }
}

#[derive(Clone, Debug)]
pub(super) struct JournalDto {
    pub version: i32,
    pub revision: i64,
    pub owned: bool,
    pub snapshot: Option<RawMap>,
    pub last_written: Option<RawMap>,
    pub pending: Option<PendingDto>,
}

impl Default for JournalDto {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            owned: false,
            snapshot: None,
            last_written: Some(RawMap::default()),
            pending: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Strict JSON AST parser (RFC 8259 grammar + STJ MaxDepth = 64)
// ---------------------------------------------------------------------------

const MAX_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum JVal {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<JVal>),
    Object(Vec<(String, JVal)>),
}

pub(super) fn parse_json(text: &str) -> Result<JVal, ()> {
    let mut p = Parser { text, b: text.as_bytes(), pos: 0 };
    p.skip_ws();
    let v = p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.b.len() {
        return Err(());
    }
    Ok(v)
}

struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.b.len() {
            match self.b[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn parse_value(&mut self, container_depth: usize) -> Result<JVal, ()> {
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'{' => {
                if container_depth >= MAX_DEPTH {
                    return Err(());
                }
                self.pos += 1;
                let mut props: Vec<(String, JVal)> = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(JVal::Object(props));
                }
                loop {
                    self.skip_ws();
                    if self.peek() != Some(b'"') {
                        return Err(());
                    }
                    let key = self.parse_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err(());
                    }
                    self.pos += 1;
                    let val = self.parse_value(container_depth + 1)?;
                    props.push((key, val));
                    self.skip_ws();
                    match self.peek().ok_or(())? {
                        b',' => {
                            self.pos += 1;
                        }
                        b'}' => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err(()),
                    }
                }
                Ok(JVal::Object(props))
            }
            b'[' => {
                if container_depth >= MAX_DEPTH {
                    return Err(());
                }
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(JVal::Array(items));
                }
                loop {
                    let val = self.parse_value(container_depth + 1)?;
                    items.push(val);
                    self.skip_ws();
                    match self.peek().ok_or(())? {
                        b',' => {
                            self.pos += 1;
                        }
                        b']' => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err(()),
                    }
                }
                Ok(JVal::Array(items))
            }
            b'"' => Ok(JVal::Str(self.parse_string()?)),
            b't' => {
                self.expect_lit(b"true")?;
                Ok(JVal::Bool(true))
            }
            b'f' => {
                self.expect_lit(b"false")?;
                Ok(JVal::Bool(false))
            }
            b'n' => {
                self.expect_lit(b"null")?;
                Ok(JVal::Null)
            }
            b'-' | b'0'..=b'9' => Ok(JVal::Number(self.parse_number()?)),
            _ => Err(()),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), ()> {
        if self.b.len() - self.pos < lit.len() || &self.b[self.pos..self.pos + lit.len()] != lit {
            return Err(());
        }
        self.pos += lit.len();
        Ok(())
    }

    fn parse_number(&mut self) -> Result<String, ()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek().ok_or(())? {
            b'0' => {
                self.pos += 1;
                // Leading zero cannot be followed by another digit in JSON number syntax.
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(());
                }
            }
            b'1'..=b'9' => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(());
            }
        }
        Ok(self.text[start..self.pos].to_string())
    }

    /// Lexical-only JSON string token scan. Returns the RAW inner slice (without surrounding quotes,
    /// escapes still un-decoded). Validates closing quote, absence of unescaped control characters
    /// U+0000..U+001F, and escape syntax (`\" \\ \/ \b \f \n \r \t` or `\u` + 4 hex digits).
    /// Deliberately does NOT check surrogate pairing: STJ skips unknown string values without
    /// decoding surrogate pairs (verified on .NET 10: unknown field `"\\uD800"` is accepted).
    fn parse_string(&mut self) -> Result<String, ()> {
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.pos += 1;
        let start = self.pos;
        loop {
            let b0 = self.peek().ok_or(())?;
            match b0 {
                b'"' => {
                    let raw = self.text[start..self.pos].to_string();
                    self.pos += 1;
                    return Ok(raw);
                }
                0x00..=0x1F => return Err(()),
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or(())?;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            if self.b.len() - self.pos < 4
                                || !self.b[self.pos..self.pos + 4].iter().all(|c| c.is_ascii_hexdigit())
                            {
                                return Err(());
                            }
                            self.pos += 4;
                        }
                        _ => return Err(()),
                    }
                }
                b if b < 0x80 => {
                    self.pos += 1;
                }
                _ => {
                    let ch = self.text[self.pos..].chars().next().ok_or(())?;
                    self.pos += ch.len_utf8();
                }
            }
        }
    }
}

fn read_hex4(b: &[u8], offset: usize) -> Result<u16, ()> {
    if b.len() - offset < 4 {
        return Err(());
    }
    let mut v: u16 = 0;
    for i in offset..offset + 4 {
        let d = match b[i] {
            b'0'..=b'9' => (b[i] - b'0') as u16,
            b'a'..=b'f' => (b[i] - b'a' + 10) as u16,
            b'A'..=b'F' => (b[i] - b'A' + 10) as u16,
            _ => return Err(()),
        };
        v = (v << 4) | d;
    }
    Ok(v)
}

/// Materialize a JSON string token value from its raw inner slice. Strictly validates surrogate
/// pairing on `\uXXXX` escapes (unpaired high or low surrogate -> Err, matching STJ string decode).
fn decode_json_string(raw: &str) -> Result<String, ()> {
    let b = raw.as_bytes();
    let mut i = 0usize;
    let mut out = String::with_capacity(raw.len());
    while i < b.len() {
        match b[i] {
            0x00..=0x1F => return Err(()),
            b'\\' => {
                if i + 1 >= b.len() {
                    return Err(());
                }
                let esc = b[i + 1];
                match esc {
                    b'"' => { out.push('"'); i += 2; }
                    b'\\' => { out.push('\\'); i += 2; }
                    b'/' => { out.push('/'); i += 2; }
                    b'b' => { out.push('\u{08}'); i += 2; }
                    b'f' => { out.push('\u{0C}'); i += 2; }
                    b'n' => { out.push('\n'); i += 2; }
                    b'r' => { out.push('\r'); i += 2; }
                    b't' => { out.push('\t'); i += 2; }
                    b'u' => {
                        let u1 = read_hex4(b, i + 2)?;
                        i += 6;
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if i + 6 > b.len() || b[i] != b'\\' || b[i + 1] != b'u' {
                                return Err(());
                            }
                            let u2 = read_hex4(b, i + 2)?;
                            if !(0xDC00..=0xDFFF).contains(&u2) {
                                return Err(());
                            }
                            i += 6;
                            let cp = 0x10000u32
                                + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                            out.push(char::from_u32(cp).ok_or(())?);
                        } else if (0xDC00..=0xDFFF).contains(&u1) {
                            return Err(());
                        } else {
                            out.push(char::from_u32(u1 as u32).ok_or(())?);
                        }
                    }
                    _ => return Err(()),
                }
            }
            c if c < 0x80 => {
                out.push(c as char);
                i += 1;
            }
            _ => {
                let ch = raw[i..].chars().next().ok_or(())?;
                i += ch.len_utf8();
                out.push(ch);
            }
        }
    }
    Ok(out)
}

fn prop_key_decoded(raw_key: &str) -> Result<std::borrow::Cow<'_, str>, ()> {
    if raw_key.contains('\\') {
        Ok(std::borrow::Cow::Owned(decode_json_string(raw_key)?))
    } else {
        Ok(std::borrow::Cow::Borrowed(raw_key))
    }
}

// STJ `long`/`int` integer token parsing: optional '-', integer digits only (no '.', no 'e'/'E');
// "-0" is valid and yields 0. JSON grammar (leading-zero rejection) already enforced by parser.
pub(super) fn parse_i64_lexeme(s: &str) -> Option<i64> {
    if s.is_empty() || s.contains('.') || s.contains('e') || s.contains('E') {
        return None;
    }
    s.parse::<i64>().ok()
}

fn req_bool(v: &JVal) -> Result<bool, ()> {
    match v {
        JVal::Bool(b) => Ok(*b),
        _ => Err(()),
    }
}

fn req_i32(v: &JVal) -> Result<i32, ()> {
    match v {
        JVal::Number(s) => {
            let n = parse_i64_lexeme(s).ok_or(())?;
            i32::try_from(n).map_err(|_| ())
        }
        _ => Err(()),
    }
}

fn req_i64(v: &JVal) -> Result<i64, ()> {
    match v {
        JVal::Number(s) => parse_i64_lexeme(s).ok_or(()),
        _ => Err(()),
    }
}

fn opt_str(v: &JVal) -> Result<Option<String>, ()> {
    match v {
        JVal::Null => Ok(None),
        // Known string value -> materialize (decode escapes + strict surrogate pairing).
        JVal::Str(raw) => Ok(Some(decode_json_string(raw)?)),
        _ => Err(()),
    }
}

fn opt_raw_map(v: &JVal) -> Result<Option<RawMap>, ()> {
    match v {
        JVal::Null => Ok(None),
        JVal::Object(props) => {
            let mut map = RawMap::default();
            for (raw_k, val) in props {
                // Dictionary keys are always materialized by STJ (strict surrogate decode).
                let key = decode_json_string(raw_k)?;
                // Map entry values: JSON null is a legal transient entry value (can be overwritten by
                // an exact later duplicate key); non-null non-object fails immediately like STJ.
                let entry: Option<StoredValueDto> = match val {
                    JVal::Null => None,
                    JVal::Object(o) => Some(stored_from_props(o)?),
                    _ => return Err(()),
                };
                map.insert(key, entry);
            }
            Ok(Some(map))
        }
        _ => Err(()),
    }
}

fn stored_from_props(props: &[(String, JVal)]) -> Result<StoredValueDto, ()> {
    let mut out = StoredValueDto::default();
    for (raw_k, v) in props {
        let k = prop_key_decoded(raw_k)?;
        match k.to_ascii_lowercase().as_str() {
            "exists" => out.exists = req_bool(v)?,
            "kind" => out.kind = req_i32(v)?,
            "protectedvalue" => out.protected_value = opt_str(v)?,
            // Unknown field value not decoded (skipped lexically in parser).
            _ => {}
        }
    }
    Ok(out)
}

fn opt_config_dto(v: &JVal) -> Result<Option<ConfigDto>, ()> {
    match v {
        JVal::Null => Ok(None),
        JVal::Object(props) => Ok(Some(config_from_props(props)?)),
        _ => Err(()),
    }
}

fn config_from_props(props: &[(String, JVal)]) -> Result<ConfigDto, ()> {
    let mut dto = ConfigDto::default();
    for (raw_k, v) in props {
        let k = prop_key_decoded(raw_k)?;
        match k.to_ascii_lowercase().as_str() {
            "version" => dto.version = req_i32(v)?,
            "enabled" => dto.enabled = req_bool(v)?,
            "http" => dto.http = req_bool(v)?,
            "httphost" => dto.http_host = opt_str(v)?,
            "httpport" => dto.http_port = opt_str(v)?,
            "socks" => dto.socks = req_bool(v)?,
            "scheme" => dto.scheme = opt_str(v)?,
            "reuse" => dto.reuse = req_bool(v)?,
            "sockshost" => dto.socks_host = opt_str(v)?,
            "socksport" => dto.socks_port = opt_str(v)?,
            "bypass" => dto.bypass = opt_str(v)?,
            "auth" => dto.auth = req_bool(v)?,
            "theme" => dto.theme = opt_str(v)?,
            "authprotected" => dto.auth_protected = opt_str(v)?,
            _ => {}
        }
    }
    Ok(dto)
}

fn credentials_from_val(v: &JVal) -> Result<CredentialsDto, ()> {
    let JVal::Object(props) = v else { return Err(()) };
    let mut dto = CredentialsDto::default();
    for (raw_k, v) in props {
        let k = prop_key_decoded(raw_k)?;
        match k.to_ascii_lowercase().as_str() {
            "u" => dto.u = opt_str(v)?,
            "p" => dto.p = opt_str(v)?,
            _ => {}
        }
    }
    Ok(dto)
}

fn pending_from_props(props: &[(String, JVal)]) -> Result<PendingDto, ()> {
    let mut p = PendingDto::default();
    for (raw_k, v) in props {
        let k = prop_key_decoded(raw_k)?;
        match k.to_ascii_lowercase().as_str() {
            "prebatch" => p.pre_batch = opt_raw_map(v)?,
            "planned" => p.planned = opt_raw_map(v)?,
            "attempteditems" => {
                p.attempted_items = match v {
                    JVal::Null => None,
                    JVal::Array(items) => {
                        let mut out = Vec::with_capacity(items.len());
                        for it in items {
                            out.push(opt_str(it)?);
                        }
                        Some(out)
                    }
                    _ => return Err(()),
                };
            }
            "hadpreviousconfig" => p.had_previous_config = req_bool(v)?,
            "previousconfig" => p.previous_config = opt_config_dto(v)?,
            "backupname" => p.backup_name = opt_str(v)?,
            _ => {}
        }
    }
    Ok(p)
}

pub(super) fn parse_config_dto(text: &str) -> Result<ConfigDto, ()> {
    let v = parse_json(text)?;
    match &v {
        JVal::Object(props) => config_from_props(props),
        _ => Err(()),
    }
}

pub(super) fn parse_credentials_dto(text: &str) -> Result<CredentialsDto, ()> {
    let v = parse_json(text)?;
    credentials_from_val(&v)
}

pub(super) fn parse_journal_dto(text: &str) -> Result<JournalDto, ()> {
    let v = parse_json(text)?;
    let JVal::Object(props) = &v else { return Err(()) };
    let mut dto = JournalDto::default();
    for (raw_k, val) in props {
        let k = prop_key_decoded(raw_k)?;
        match k.to_ascii_lowercase().as_str() {
            "version" => dto.version = req_i32(val)?,
            "revision" => dto.revision = req_i64(val)?,
            "owned" => dto.owned = req_bool(val)?,
            "snapshot" => dto.snapshot = opt_raw_map(val)?,
            "lastwritten" => dto.last_written = opt_raw_map(val)?,
            "pending" => {
                dto.pending = match val {
                    JVal::Null => None,
                    JVal::Object(op) => Some(pending_from_props(op)?),
                    _ => return Err(()),
                };
            }
            _ => {}
        }
    }
    Ok(dto)
}

/// Port of `TryReadJournalRevisionQuietly` (`JsonDocument.Parse` + case-sensitive `TryGetProperty("revision")`
/// + `TryGetInt64` with `rev >= 0`). MaxDepth=64 applies to `JsonDocument.Parse` too; unknown numeric
/// fields such as `1e400` do not affect reading `revision`. Duplicate exact keys: last wins like STJ.
pub(super) fn parse_journal_revision_quiet(text: &str) -> i64 {
    let Ok(v) = parse_json(text) else { return 0 };
    let JVal::Object(props) = v else { return 0 };
    // Exact model of JsonDocument.TryGetNamedPropertyValue for target "revision" (8 UTF-8 bytes),
    // reverse order, verified against .NET 10 JsonDocument.TryGetProperty.cs source & live probes:
    // - non-escaped key (row.HasComplexChildren == false): match iff raw bytes == b"revision";
    // - escaped key: candidate iff raw UTF-8 byte length > 8 AND first backslash index idx < 8 AND
    //   raw bytes before first backslash == b"revision"[..idx]. Only then Unescape remainder:
    //   * Unescape failure (lone surrogate) throws InvalidOperationException -> outer catch -> 0
    //     (does NOT continue scanning earlier properties!).
    //   * Unescaped remainder equals b"revision"[idx..] -> match!
    //   * Otherwise -> continue to previous property.
    const TARGET: &[u8] = b"revision";
    for (raw_k, rv) in props.iter().rev() {
        let kb = raw_k.as_bytes();
        let mut matched = false;
        if !raw_k.contains('\\') {
            if kb == TARGET {
                matched = true;
            }
        } else if kb.len() > TARGET.len() {
            let idx = raw_k.find('\\').unwrap_or(0);
            if idx < TARGET.len() && kb[..idx] == TARGET[..idx] {
                match decode_json_string(&raw_k[idx..]) {
                    Ok(unescaped_rest) => {
                        if unescaped_rest.as_bytes() == &TARGET[idx..] {
                            matched = true;
                        }
                    }
                    Err(_) => return 0,
                }
            }
        }
        if matched {
            if let JVal::Number(s) = rv {
                if let Some(rev) = parse_i64_lexeme(s) {
                    if rev >= 0 {
                        return rev;
                    }
                }
            }
            // TryGetInt64 non-number throws InvalidOperationException (caught -> 0);
            // non-integer / out-of-range returns false (-> 0); negative rev -> 0.
            return 0;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Serialization (STJ WriteIndented, CRLF on Windows, exact DTO field order)
// ---------------------------------------------------------------------------

pub(super) fn serialize_credentials(u: &str, p: &str) -> String {
    let mut w = Jw::new();
    w.begin_obj();
    w.field_prefix("u");
    w.str_value(u);
    w.field_prefix("p");
    w.str_value(p);
    w.end_obj();
    w.s
}

pub(super) fn serialize_config(dto: &ConfigDto) -> String {
    let mut w = Jw::new();
    write_config(&mut w, dto);
    w.s
}

pub(super) fn serialize_journal(dto: &JournalDto) -> String {
    let mut w = Jw::new();
    write_journal(&mut w, dto);
    w.s
}

fn write_config(w: &mut Jw, dto: &ConfigDto) {
    w.begin_obj();
    w.field_prefix("version");
    w.num(dto.version);
    w.field_prefix("enabled");
    w.boolean(dto.enabled);
    w.field_prefix("http");
    w.boolean(dto.http);
    w.field_prefix("httpHost");
    w.opt_str(&dto.http_host);
    w.field_prefix("httpPort");
    w.opt_str(&dto.http_port);
    w.field_prefix("socks");
    w.boolean(dto.socks);
    w.field_prefix("scheme");
    w.opt_str(&dto.scheme);
    w.field_prefix("reuse");
    w.boolean(dto.reuse);
    w.field_prefix("socksHost");
    w.opt_str(&dto.socks_host);
    w.field_prefix("socksPort");
    w.opt_str(&dto.socks_port);
    w.field_prefix("bypass");
    w.opt_str(&dto.bypass);
    w.field_prefix("auth");
    w.boolean(dto.auth);
    w.field_prefix("theme");
    w.opt_str(&dto.theme);
    w.field_prefix("authProtected");
    w.opt_str(&dto.auth_protected);
    w.end_obj();
}

fn write_stored(w: &mut Jw, dto: &StoredValueDto) {
    w.begin_obj();
    w.field_prefix("exists");
    w.boolean(dto.exists);
    w.field_prefix("kind");
    w.num(dto.kind);
    w.field_prefix("protectedValue");
    w.opt_str(&dto.protected_value);
    w.end_obj();
}

fn write_map(w: &mut Jw, map: &Option<RawMap>) {
    match map {
        None => w.s.push_str("null"),
        Some(m) => {
            w.begin_obj();
            for (k, v) in &m.0 {
                w.field_prefix(k);
                match v {
                    Some(sv) => write_stored(w, sv),
                    None => w.s.push_str("null"),
                }
            }
            w.end_obj();
        }
    }
}

fn write_journal(w: &mut Jw, dto: &JournalDto) {
    w.begin_obj();
    w.field_prefix("version");
    w.num(dto.version);
    w.field_prefix("revision");
    w.num(dto.revision);
    w.field_prefix("owned");
    w.boolean(dto.owned);
    w.field_prefix("snapshot");
    write_map(w, &dto.snapshot);
    w.field_prefix("lastWritten");
    write_map(w, &dto.last_written);
    w.field_prefix("pending");
    match &dto.pending {
        None => w.s.push_str("null"),
        Some(p) => {
            w.begin_obj();
            w.field_prefix("preBatch");
            write_map(w, &p.pre_batch);
            w.field_prefix("planned");
            write_map(w, &p.planned);
            w.field_prefix("attemptedItems");
            match &p.attempted_items {
                None => w.s.push_str("null"),
                Some(items) => {
                    w.begin_arr();
                    for item in items {
                        w.item_prefix();
                        w.opt_str(item);
                    }
                    w.end_arr();
                }
            }
            w.field_prefix("hadPreviousConfig");
            w.boolean(p.had_previous_config);
            w.field_prefix("previousConfig");
            match &p.previous_config {
                None => w.s.push_str("null"),
                Some(c) => write_config(w, c),
            }
            w.field_prefix("backupName");
            w.opt_str(&p.backup_name);
            w.end_obj();
        }
    }
    w.end_obj();
}

struct Jw {
    s: String,
    depth: usize,
    stack: Vec<usize>,
}

// System.Text.Json WriteIndented emits Environment.NewLine (CRLF on Windows, LF elsewhere).
const JSON_NEWLINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

impl Jw {
    fn new() -> Self { Self { s: String::new(), depth: 0, stack: Vec::new() } }

    fn push_indent(&mut self) {
        for _ in 0..self.depth * 2 {
            self.s.push(' ');
        }
    }

    fn begin_obj(&mut self) {
        self.s.push('{');
        self.depth += 1;
        self.stack.push(0);
    }

    fn end_obj(&mut self) {
        self.depth -= 1;
        let count = self.stack.pop().unwrap_or(0);
        if count > 0 {
            self.s.push_str(JSON_NEWLINE);
            self.push_indent();
        }
        self.s.push('}');
    }

    fn begin_arr(&mut self) {
        self.s.push('[');
        self.depth += 1;
        self.stack.push(0);
    }

    fn end_arr(&mut self) {
        self.depth -= 1;
        let count = self.stack.pop().unwrap_or(0);
        if count > 0 {
            self.s.push_str(JSON_NEWLINE);
            self.push_indent();
        }
        self.s.push(']');
    }

    fn field_prefix(&mut self, name: &str) {
        if let Some(c) = self.stack.last_mut() {
            if *c > 0 {
                self.s.push(',');
            }
            *c += 1;
        }
        self.s.push_str(JSON_NEWLINE);
        self.push_indent();
        self.str_value(name);
        self.s.push_str(": ");
    }

    fn item_prefix(&mut self) {
        if let Some(c) = self.stack.last_mut() {
            if *c > 0 {
                self.s.push(',');
            }
            *c += 1;
        }
        self.s.push_str(JSON_NEWLINE);
        self.push_indent();
    }

    fn num(&mut self, n: impl std::fmt::Display) {
        self.s.push_str(&n.to_string());
    }

    fn boolean(&mut self, b: bool) {
        self.s.push_str(if b { "true" } else { "false" });
    }

    fn opt_str(&mut self, s: &Option<String>) {
        match s {
            Some(v) => self.str_value(v),
            None => self.s.push_str("null"),
        }
    }

    fn str_value(&mut self, value: &str) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        self.s.push('"');
        for ch in value.chars() {
            let code = ch as u32;
            match ch {
                '\u{08}' => self.s.push_str("\\b"),
                '\t' => self.s.push_str("\\t"),
                '\n' => self.s.push_str("\\n"),
                '\u{0C}' => self.s.push_str("\\f"),
                '\r' => self.s.push_str("\\r"),
                '\\' => self.s.push_str("\\\\"),
                c if (0x20..0x7F).contains(&code)
                    && !matches!(c, '"' | '&' | '\'' | '+' | '<' | '>' | '`') =>
                {
                    self.s.push(c);
                }
                _ if code <= 0xFFFF => {
                    self.s.push_str("\\u");
                    self.s.push(HEX[((code >> 12) & 0xF) as usize] as char);
                    self.s.push(HEX[((code >> 8) & 0xF) as usize] as char);
                    self.s.push(HEX[((code >> 4) & 0xF) as usize] as char);
                    self.s.push(HEX[(code & 0xF) as usize] as char);
                }
                _ => {
                    let v = code - 0x10000;
                    let hi = 0xD800 + ((v >> 10) & 0x3FF);
                    let lo = 0xDC00 + (v & 0x3FF);
                    for unit in [hi, lo] {
                        self.s.push_str("\\u");
                        self.s.push(HEX[((unit >> 12) & 0xF) as usize] as char);
                        self.s.push(HEX[((unit >> 8) & 0xF) as usize] as char);
                        self.s.push(HEX[((unit >> 4) & 0xF) as usize] as char);
                        self.s.push(HEX[(unit & 0xF) as usize] as char);
                    }
                }
            }
        }
        self.s.push('"');
    }
}

#[cfg(test)]
mod json_unit_tests {
    use super::*;

    #[test]
    fn ast_depth_64_boundary_strings_and_feoffs() {
        for depth in [62usize, 63, 64] {
            // root '{' at depth 1, so (depth - 1) nested '[' puts innermost '[' at `depth`.
            let s = format!(
                "{{\"lastWritten\":{{}},\"extra\":{}{}}}",
                "[".repeat(depth - 1),
                "]".repeat(depth - 1)
            );
            assert!(parse_journal_dto(&s).is_ok(), "depth {depth} must be accepted");
            assert_eq!(parse_journal_revision_quiet(&s), 0); // no revision -> 0, parse ok
        }
        let s65 = format!(
            "{{\"revision\":3,\"extra\":{}{}}}",
            "[".repeat(64),
            "]".repeat(64)
        );
        assert!(parse_journal_dto(&s65).is_err(), "depth 65 must be rejected");
        assert_eq!(parse_journal_revision_quiet(&s65), 0, "JsonDocument MaxDepth 64 also applies to quiet revision");

        // 200 brackets inside a string with escaped quotes do not count toward depth.
        let s_str = "{\"revision\":7,\"extra\":\""
            .to_string()
            + &"[".repeat(200)
            + "\\\"}]"
            + "\"}";
        assert_eq!(parse_journal_revision_quiet(&s_str), 7);
        assert!(parse_journal_dto(&s_str).is_ok());

        // Leading or trailing U+FEFF inside string must fail (C# does not strip string BOM).
        assert!(parse_journal_dto("\u{FEFF}{\"revision\":1,\"lastWritten\":{}}").is_err());
        assert!(parse_journal_dto("{\"revision\":1,\"lastWritten\":{}}\u{FEFF}").is_err());
        assert_eq!(parse_journal_revision_quiet("\u{FEFF}{\"revision\":5}"), 0);
        assert_eq!(parse_journal_revision_quiet("{\"revision\":5}"), 5);
    }

    #[test]
    fn ast_numbers_duplicates_and_surrogates() {
        // -0 accepted -> 0; 1.0 / 1e2 rejected; 1e400 unknown ignored; quiet revision case-sensitive.
        assert_eq!(parse_journal_revision_quiet("{\"revision\":-0}"), 0);
        assert_eq!(parse_journal_revision_quiet("{\"revision\":1e2}"), 0);
        assert_eq!(parse_journal_revision_quiet("{\"revision\":1.0}"), 0);
        assert_eq!(parse_journal_revision_quiet("{\"Revision\":9}"), 0);
        assert_eq!(parse_journal_revision_quiet("{\"Revision\":9,\"revision\":4,\"ignored\":1e400}"), 4);
        let neg = "{\"version\":1,\"revision\":-0,\"lastWritten\":{}}";
        assert_eq!(parse_journal_dto(neg).unwrap().revision, 0);
        assert!(parse_journal_dto("{\"version\":1,\"revision\":1e2,\"lastWritten\":{}}").is_err());

        // Duplicate reference field null-then-object vs object-then-null.
        let ok1 = "{\"lastWritten\":null,\"lastWritten\":{}}";
        assert!(parse_journal_dto(ok1).unwrap().last_written.is_some());
        let bad2 = "{\"lastWritten\":{},\"lastWritten\":null}";
        assert!(parse_journal_dto(bad2).unwrap().last_written.is_none());
        // Duplicate value-type with null or wrong type fails immediately even if later valid.
        assert!(parse_journal_dto("{\"owned\":null,\"owned\":false}").is_err());
        assert!(parse_journal_dto("{\"version\":\"bad\",\"version\":1}").is_err());
        assert!(parse_journal_dto("{\"lastWritten\":5,\"lastWritten\":{}}").is_err());
        // Case-distinct map keys both kept until ReadStoredMap; exact duplicates overwrite in place.
        let m = parse_journal_dto("{\"lastWritten\":{\"HTTP_PROXY\":{\"kind\":1},\"http_proxy\":{\"kind\":2},\"HTTP_PROXY\":{\"kind\":1}}}")
            .unwrap();
        assert_eq!(m.last_written.unwrap().0.len(), 2);

        // Surrogate pair valid, lone surrogates and bad escapes rejected, raw control chars rejected.
        let ok_s = "{\"version\":2,\"httpHost\":\"\\uD83D\\uDE00\"}";
        assert_eq!(parse_config_dto(ok_s).unwrap().http_host.unwrap(), "😀");
        assert!(parse_config_dto("{\"httpHost\":\"\\uD83Dx\"}").is_err());
        assert!(parse_config_dto("{\"httpHost\":\"\\uDC00\"}").is_err());
        assert!(parse_config_dto("{\"httpHost\":\"\\x\"}").is_err());
        assert!(parse_config_dto("{\"httpHost\":\"\t\"}").is_err());
        // -0 quiet value numeric equality and positive revision
        assert_eq!(parse_journal_revision_quiet("{\"revision\":9223372036854775807}"), i64::MAX);
    }
}
