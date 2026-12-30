//! Turns an iCUE widget (`.icuewidget`) into a Dashledge package.
//!
//! An iCUE widget is a zip of web files around `manifest.json` and `index.html`. Its code
//! isn't changed. What changes is how it's packaged, so it can run where every Dashledge
//! view runs, in a sandboxed frame with no inline code and no network:
//! - inline scripts and `onclick`-style attributes move into files of their own;
//! - scripts, stylesheets and fonts it loads from the web are fetched once, at import;
//! - its settings (`x-icue-property`) become the package's settings;
//! - the sites, files and iCUE plugins it uses become the grants the install sheet shows.
//!
//! `ui/icue-runtime.js` then gives it the globals and plugins iCUE would. The result goes
//! through `archive::check` like any package: this module is a source of packages, never a
//! way around the validator. It does no I/O.
//!
//! Written from Corsair's published widget documentation (MIT, Corsair-Labs/icue-widget-builder).
use crate::archive::{allowed_name, Files, MAX_FILE, MAX_FILES, MAX_PACKAGE};
use crate::manifest::{self, color, icue_origin, icue_path, IcuePath, IcuePlugin, ICUE_PREFIX, MAX_CONNECTOR_HOSTS, MAX_ICUE_SETTINGS};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read},
};
use zip::ZipArchive;

/// The most files an import fetches from the web.
pub const MAX_REMOTE: usize = 24;

const ICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#20231f"/><path d="M18 20h12v10H18zm16 0h12v24H34zM18 34h12v10H18z" fill="#b7e08f"/></svg>"##;

/// An iCUE widget's files, by path from its `manifest.json`, and the names of those a
/// package can't hold.
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub files: Files,
    pub skipped: Vec<String>,
}

/// A converted widget. `remote` lists what it still loads from the web: fetch each and
/// convert again with it.
#[derive(Clone, Debug)]
pub struct Converted {
    pub files: Files,
    pub remote: Vec<String>,
}

/// Where a zip's `manifest.json` is, if it holds an iCUE widget and not a Dashledge package.
fn root(names: &[String]) -> Option<String> {
    if names.iter().any(|n| n == "widget.json" || n.ends_with("/widget.json")) {
        return None;
    }
    names
        .iter()
        .filter(|n| !n.starts_with("__MACOSX/"))
        .filter_map(|n| n.strip_suffix("manifest.json").filter(|p| p.is_empty() || p.ends_with('/')))
        .filter(|prefix| names.iter().any(|n| *n == format!("{prefix}index.html")))
        .min_by_key(|p| p.len())
        .map(str::to_owned)
}

/// Whether these bytes are an iCUE widget.
pub fn is_icue(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_PACKAGE
        && ZipArchive::new(Cursor::new(bytes)).is_ok_and(|z| root(&z.file_names().map(str::to_owned).collect::<Vec<_>>()).is_some())
}

/// Read an `.icuewidget`. Links and paths outside the widget refuse it, as they do any
/// package; a file a package can't hold is left out and named.
pub fn read(bytes: &[u8]) -> Result<Source, String> {
    if bytes.len() > MAX_PACKAGE {
        return Err("Widgets must be 8 MiB or smaller.".into());
    }
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| "This isn’t an iCUE widget file.")?;
    let names: Vec<String> = zip.file_names().map(str::to_owned).collect();
    let prefix = root(&names).ok_or("This file has no iCUE widget in it: no manifest.json beside an index.html.")?;
    let mut source = Source::default();
    let mut total = 0;
    for index in 0..zip.len().min(2000) {
        let mut file = zip.by_index(index).map_err(|_| "This widget is encrypted or damaged, so it can’t be imported.")?;
        let name = file.name().to_string();
        if file.enclosed_name().is_none() || name.contains('\\') {
            return Err(format!("“{name}” points outside the widget."));
        }
        if file.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(format!("“{name}” is a link. Widgets can’t contain links."));
        }
        let Some(relative) = name.strip_prefix(&prefix).filter(|_| !file.is_dir() && !name.starts_with("__MACOSX/")) else { continue };
        if file.size() > MAX_FILE {
            source.skipped.push(relative.to_string());
            continue;
        }
        let mut data = Vec::new();
        (&mut file).take(MAX_FILE + 1).read_to_end(&mut data).map_err(|_| "This widget is damaged, so it can’t be imported.")?;
        source.add(relative, data, &mut total)?;
    }
    Ok(source)
}

impl Source {
    /// Add one file, within a package's limits. `total` counts the bytes so far.
    pub fn add(&mut self, relative: &str, data: Vec<u8>, total: &mut u64) -> Result<(), String> {
        let hidden = relative.split('/').any(|p| p.starts_with('.') || p == "node_modules");
        if hidden {
            return Ok(());
        }
        // `icue/` holds the files this module writes.
        if data.len() as u64 > MAX_FILE || !allowed_name(relative) || manifest::package_path(&format!("view/{relative}"), "File").is_err()
            || relative.to_ascii_lowercase().starts_with("icue/") {
            self.skipped.push(relative.to_string());
            return Ok(());
        }
        *total += data.len() as u64;
        // Leave room for what the import itself adds.
        if *total > MAX_PACKAGE as u64 || self.files.len() >= MAX_FILES - 48 {
            return Err(format!("This widget holds more than a package may: {MAX_FILES} files or 8 MiB."));
        }
        self.files.insert(relative.to_string(), data);
        Ok(())
    }
}

// ------------------------------------------------------------------- html ----

#[derive(Clone, Debug)]
struct Attr {
    name: String,
    value: Option<String>,
}

#[derive(Debug)]
enum Piece<'a> {
    Text(&'a str),
    /// A start tag and, for `script` and `style`, the text up to its end tag.
    Tag { name: String, attrs: Vec<Attr>, closed: bool, raw: Option<&'a str> },
}

fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';').filter(|e| *e <= 10);
        let found = end.and_then(|e| match &rest[1..e] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            n => n.strip_prefix("#x").or(n.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16))
                .or_else(|| n.strip_prefix('#').map(|d| d.parse()))
                .and_then(Result::ok).and_then(char::from_u32),
        });
        match (found, end) {
            (Some(c), Some(e)) => { out.push(c); rest = &rest[e + 1..]; }
            _ => { out.push('&'); rest = &rest[1..]; }
        }
    }
    out + rest
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}

/// Find `needle` (lowercase ASCII) in `text`, ignoring case.
fn find_ci(text: &str, needle: &str) -> Option<usize> {
    let (t, n) = (text.as_bytes(), needle.as_bytes());
    (0..(t.len() + 1).saturating_sub(n.len())).find(|&i| t[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Split a page into tags and the text between them, as a browser would for the parts that
/// matter here: comments and end tags stay text, and script and style bodies are raw.
fn pieces(html: &str) -> Vec<Piece<'_>> {
    let bytes = html.as_bytes();
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            i = html[i + 4..].find("-->").map_or(bytes.len(), |e| i + 4 + e + 3);
            continue;
        }
        if !bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        let tag_start = i;
        let mut j = i + 1;
        while j < bytes.len() && !bytes[j].is_ascii_whitespace() && !matches!(bytes[j], b'>' | b'/') {
            j += 1;
        }
        let name = html[i + 1..j].to_ascii_lowercase();
        let (mut attrs, mut closed) = (Vec::new(), false);
        loop {
            while j < bytes.len() && (bytes[j].is_ascii_whitespace() || bytes[j] == b'/') {
                closed = bytes[j] == b'/';
                j += 1;
            }
            if j >= bytes.len() || bytes[j] == b'>' {
                break;
            }
            closed = false;
            let from = j;
            j += 1; // A stray `=` starts a name, as browsers read it.
            while j < bytes.len() && !bytes[j].is_ascii_whitespace() && !matches!(bytes[j], b'>' | b'/' | b'=') {
                j += 1;
            }
            let attr = html[from..j].to_ascii_lowercase();
            let mut k = j;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            let mut value = None;
            if bytes.get(k) == Some(&b'=') {
                k += 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let end;
                if let Some(quote @ (b'"' | b'\'')) = bytes.get(k).copied() {
                    k += 1;
                    end = bytes[k..].iter().position(|b| *b == quote).map_or(bytes.len(), |e| k + e);
                    j = (end + 1).min(bytes.len());
                } else {
                    end = bytes[k..].iter().position(|b| b.is_ascii_whitespace() || *b == b'>').map_or(bytes.len(), |e| k + e);
                    j = end;
                }
                value = Some(unescape(&html[k..end]));
            }
            if !attrs.iter().any(|a: &Attr| a.name == attr) {
                attrs.push(Attr { name: attr, value });
            }
        }
        j = (j + 1).min(bytes.len());
        if start < tag_start {
            out.push(Piece::Text(&html[start..tag_start]));
        }
        let mut raw = None;
        if matches!(name.as_str(), "script" | "style" | "textarea" | "title") {
            let end = find_ci(&html[j..], &format!("</{name}")).map_or(bytes.len(), |e| j + e);
            raw = Some(&html[j..end]);
            j = html[end..].find('>').map_or(bytes.len(), |e| end + e + 1);
        }
        out.push(Piece::Tag { name, attrs, closed, raw });
        i = j;
        start = j;
    }
    if start < bytes.len() {
        out.push(Piece::Text(&html[start..]));
    }
    out
}

fn attr<'a>(attrs: &'a [Attr], name: &str) -> Option<&'a str> {
    attrs.iter().find(|a| a.name == name).map(|a| a.value.as_deref().unwrap_or(""))
}

fn write_tag(out: &mut String, name: &str, attrs: &[Attr], closed: bool) {
    out.push('<');
    out.push_str(name);
    for a in attrs {
        out.push(' ');
        out.push_str(&a.name);
        if let Some(value) = &a.value {
            out.push_str("=\"");
            out.push_str(&escape(value));
            out.push('"');
        }
    }
    out.push_str(if closed { "/>" } else { ">" });
}

// ------------------------------------------------------------ expressions ----

/// iCUE settings are written as JavaScript expressions. Reads the plain ones: literals,
/// lists, objects, `tr('…')` and joined strings. `None` for anything that must run, which
/// the runtime then works out in the frame.
struct Literal<'a> {
    text: &'a [u8],
    at: usize,
    words: &'a Map<String, Value>,
}

impl Literal<'_> {
    fn space(&mut self) {
        while self.text.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }
    fn take(&mut self, byte: u8) -> bool {
        self.space();
        let found = self.text.get(self.at) == Some(&byte);
        self.at += found as usize;
        found
    }
    fn word(&mut self) -> Option<String> {
        self.space();
        let from = self.at;
        while self.text.get(self.at).is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$')) {
            self.at += 1;
        }
        (self.at > from).then(|| String::from_utf8_lossy(&self.text[from..self.at]).into_owned())
    }
    fn string(&mut self) -> Option<String> {
        self.space();
        let quote = *self.text.get(self.at).filter(|b| matches!(b, b'"' | b'\'' | b'`'))?;
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let byte = *self.text.get(self.at)?;
            self.at += 1;
            match byte {
                b if b == quote => return String::from_utf8(out).ok(),
                b'$' if quote == b'`' && self.text.get(self.at) == Some(&b'{') => return None,
                b'\\' => {
                    let escaped = *self.text.get(self.at)?;
                    self.at += 1;
                    match escaped {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.text.get(self.at..self.at + 4)?).ok()?;
                            let c = char::from_u32(u32::from_str_radix(hex, 16).ok()?)?;
                            out.extend(c.to_string().as_bytes());
                            self.at += 4;
                        }
                        b'x' | b'0'..=b'9' => return None,
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
    }
    fn value(&mut self, depth: usize) -> Option<Value> {
        let first = self.single(depth)?;
        // 'Size ' + tr('Large')
        let mut joined = first;
        while self.take(b'+') {
            let (Value::String(a), Value::String(b)) = (&joined, self.single(depth)?) else { return None };
            joined = Value::String(format!("{a}{b}"));
        }
        Some(joined)
    }
    fn single(&mut self, depth: usize) -> Option<Value> {
        if depth > 8 {
            return None;
        }
        self.space();
        match *self.text.get(self.at)? {
            b'"' | b'\'' | b'`' => self.string().map(Value::String),
            b'(' => {
                self.at += 1;
                let inner = self.value(depth + 1)?;
                self.take(b')').then_some(inner)
            }
            b'[' => {
                self.at += 1;
                let mut list = Vec::new();
                while !self.take(b']') {
                    list.push(self.value(depth + 1)?);
                    if !self.take(b',') {
                        return self.take(b']').then_some(Value::Array(list));
                    }
                }
                Some(Value::Array(list))
            }
            b'{' => {
                self.at += 1;
                let mut map = Map::new();
                while !self.take(b'}') {
                    self.space();
                    let key = if matches!(self.text.get(self.at)?, b'"' | b'\'') { self.string()? } else { self.word()? };
                    if !self.take(b':') {
                        return None;
                    }
                    map.insert(key, self.value(depth + 1)?);
                    if !self.take(b',') {
                        return self.take(b'}').then_some(Value::Object(map));
                    }
                }
                Some(Value::Object(map))
            }
            b'-' | b'+' | b'.' | b'0'..=b'9' => {
                let from = self.at;
                self.at += 1;
                while self.text.get(self.at).is_some_and(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E')) {
                    self.at += 1;
                }
                let text = std::str::from_utf8(&self.text[from..self.at]).ok()?;
                let number: f64 = text.trim_start_matches('+').parse().ok()?;
                serde_json::Number::from_f64(number).map(|n| if number.fract() == 0.0 && number.abs() < 1e15 { json!(number as i64) } else { Value::Number(n) })
            }
            _ => match self.word()?.as_str() {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                "null" | "undefined" => Some(Value::Null),
                "tr" | "qsTr" if self.take(b'(') => {
                    let key = self.string()?;
                    self.take(b')').then(|| self.words.get(&key).cloned().filter(Value::is_string).unwrap_or(Value::String(key)))
                }
                _ => None,
            },
        }
    }
}

fn literal(text: &str, words: &Map<String, Value>) -> Option<Value> {
    let mut reader = Literal { text: text.as_bytes(), at: 0, words };
    let value = reader.value(0)?;
    reader.space();
    (reader.at == text.len()).then_some(value)
}

/// A label or title: an expression, or plain text as authors often write it.
fn words_of(text: &str, words: &Map<String, Value>, max: usize) -> String {
    let value = match literal(text.trim(), words) {
        Some(Value::String(s)) => s,
        _ => text.trim().to_string(),
    };
    plain(&value, max)
}

fn plain(text: &str, max: usize) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clean.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect::<String>().trim().to_string()
}

// --------------------------------------------------------------- settings ----

/// Whether a text field holds a key or password, by its name and label.
fn is_secret(name: &str, label: &str) -> bool {
    let spaced: String = name.chars().flat_map(|c| if c.is_ascii_uppercase() { vec![' ', c.to_ascii_lowercase()] } else { vec![if c == '_' { ' ' } else { c }] }).collect();
    let text = format!(" {spaced} {} ", label.to_lowercase().replace(['(', ')', ':', '-', '_', '/', '.'], " "));
    [" token ", " secret ", " password ", " passwd ", " passcode ", " api key ", " apikey ", " access key ", " bearer ", " credential ", " pat ", " a p i key "]
        .iter().any(|w| text.contains(w))
        && !text.contains(" url ")
}

/// A choice's value as a setting can hold it: the key itself, or a stand-in for one that is
/// empty, too long or not text.
fn option_value(key: &Value, index: usize) -> String {
    match key {
        Value::String(s) if !s.trim().is_empty() && s.chars().count() <= 64 && s != "*" && !s.chars().any(char::is_control) => s.clone(),
        _ => format!("option-{index}"),
    }
}

/// A list's choices as (key, label): `['a', 'b']`, `[{key, value}]` or `{key: label}`.
fn choices(values: &Value) -> Option<Vec<(Value, String)>> {
    let text = |v: &Value| match v { Value::String(s) => Some(s.clone()), Value::Number(n) => Some(n.to_string()), Value::Bool(b) => Some(b.to_string()), _ => None };
    match values {
        Value::Array(list) => list.iter().map(|item| match item {
            Value::Object(o) => {
                let key = o.get("key").or(o.get("id")).or(o.get("value"))?;
                Some((key.clone(), text(o.get("value").or(o.get("label")).or(o.get("name")).unwrap_or(key))?))
            }
            other => Some((other.clone(), text(other)?)),
        }).collect(),
        Value::Object(map) => map.iter().map(|(k, v)| Some((Value::String(k.clone()), text(v)?))).collect(),
        _ => None,
    }
}

/// One `x-icue-property` as a package setting, and what the runtime needs to turn the
/// setting's value back into the variable the widget reads.
fn property(attrs: &[Attr], words: &Map<String, Value>) -> Option<(Value, Value)> {
    let name = attr(attrs, "content")?.trim().to_string();
    let valid = name.len() <= 60 && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$'))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'));
    if !valid {
        return None;
    }
    let kind = attr(attrs, "data-type")?.trim().to_ascii_lowercase();
    let label = Some(words_of(attr(attrs, "data-label").unwrap_or(""), words, 48)).filter(|l| !l.is_empty()).unwrap_or_else(|| plain(&name, 48));
    let data = |key: &str| attr(attrs, key).map(str::trim).filter(|v| !v.is_empty());
    let read = |key: &str| data(key).and_then(|v| literal(v, words));
    let default = read("data-default");
    let mut setting = json!({"id": name, "label": label});
    let mut prop = json!({"name": name, "type": kind});
    // An expression that has to run, with the setting's own default standing for "not changed".
    let mut dynamic_default = data("data-default").is_some() && default.is_none();
    match kind.as_str() {
        "switch" | "checkbox" => {
            setting["type"] = json!("toggle");
            setting["default"] = json!(matches!(&default, Some(Value::Bool(true))) || default.as_ref().and_then(Value::as_f64).is_some_and(|n| n != 0.0));
        }
        "slider" | "spinbox" => {
            let number = |key: &str| read(key).and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
            let (mut min, mut max) = (number("data-min"), number("data-max"));
            if min.zip(max).is_some_and(|(a, b)| a > b) {
                (min, max) = (max, min);
            }
            let start = default.as_ref().and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(min.unwrap_or(0.0));
            setting["type"] = json!("number");
            setting["default"] = json!(start.max(min.unwrap_or(f64::MIN)).min(max.unwrap_or(f64::MAX)));
            for (key, value) in [("min", min), ("max", max), ("step", number("data-step").filter(|s| *s > 0.0))] {
                if let Some(value) = value {
                    setting[key] = json!(value);
                }
            }
            if let Some(Value::String(unit)) = read("data-unit-label") {
                let unit = plain(&unit, 12);
                if !unit.is_empty() && label.chars().count() + unit.chars().count() < 45 {
                    setting["label"] = json!(format!("{label} ({unit})"));
                }
            }
        }
        "color" => {
            let hex = default.as_ref().and_then(Value::as_str).and_then(hex_color);
            dynamic_default = data("data-default").is_some() && hex.is_none();
            setting["type"] = json!("color");
            setting["default"] = json!(hex.unwrap_or_else(|| "#ffffff".into()));
        }
        "combobox" | "tab-buttons" => {
            let listed = read("data-values").as_ref().and_then(choices).filter(|l| (2..=24).contains(&l.len()));
            let options: Vec<(String, Value, String)> = listed.unwrap_or_default().into_iter().enumerate()
                .map(|(i, (key, text))| (option_value(&key, i), key, plain(&text, 48))).collect();
            let distinct = options.iter().map(|o| &o.0).collect::<BTreeSet<_>>().len() == options.len();
            setting["type"] = json!("choice");
            if options.is_empty() || !distinct {
                setting["dynamic"] = json!(true);
                prop["values"] = json!(data("data-values").unwrap_or("[]"));
            } else {
                setting["options"] = options.iter().map(|(value, _, text)| json!({"value": value, "label": if text.is_empty() { value } else { text }})).collect();
                let chosen = options.iter().find(|o| Some(&o.1) == default.as_ref()).unwrap_or(&options[0]);
                setting["default"] = json!(chosen.0);
                prop["keys"] = Value::Object(options.iter().map(|(value, key, _)| (value.clone(), key.clone())).collect());
            }
        }
        "search-combobox" => {
            setting["type"] = json!("text");
            setting["maxLength"] = json!(120);
            setting["help"] = json!("Type a name to search for. The widget uses the best match.");
            prop["values"] = json!(data("data-values").unwrap_or(""));
        }
        "sensors-combobox" => {
            setting["type"] = json!("choice");
            setting["dynamic"] = json!(true);
        }
        "sensors-factory" => {
            setting["type"] = json!("multi");
            setting["dynamic"] = json!(true);
            setting["ordered"] = json!(true);
            setting["default"] = json!([]);
        }
        "media-selector" => setting["type"] = json!("image"),
        "textfield" | "text" => {
            let start = match &default { Some(Value::String(s)) => s.clone(), Some(Value::Number(n)) => n.to_string(), _ => String::new() };
            // A key the author shipped as the default stays an ordinary field: it's public.
            if start.is_empty() && is_secret(&name, &label) {
                setting["type"] = json!("secret");
            } else {
                setting["type"] = json!("text");
                setting["maxLength"] = json!(1024);
                let clean: String = start.chars().filter(|c| !c.is_control()).take(1024).collect();
                setting["default"] = json!(clean);
            }
        }
        _ => {
            prop["unsupported"] = json!(true);
            prop["default"] = json!(data("data-default").unwrap_or(""));
            return Some((Value::Null, prop));
        }
    }
    if dynamic_default || kind.starts_with("sensors-") || kind == "search-combobox" || setting["dynamic"] == true {
        prop["default"] = json!(data("data-default").unwrap_or(""));
    }
    Some((setting, prop))
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa` as `#rrggbb`.
fn hex_color(text: &str) -> Option<String> {
    let digits = text.trim().strip_prefix('#')?;
    let full = match digits.len() {
        3 | 4 if digits.is_ascii() => digits[..3].chars().flat_map(|c| [c, c]).collect(),
        6 | 8 if digits.is_ascii() => digits[..6].to_string(),
        _ => return None,
    };
    Some(format!("#{}", full.to_ascii_lowercase())).filter(|c| color(c))
}

// ---------------------------------------------------------------- network ----

/// Every http(s) or ws(s) address written out in `code`, as an http(s) origin.
fn origins_in(code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (at, _) in code.match_indices("://") {
        let before = &code[..at];
        let scheme = ["https", "http", "wss", "ws"].iter().find(|s| {
            before.ends_with(**s) && !before[..before.len() - s.len()].ends_with(|c: char| c.is_ascii_alphanumeric())
        });
        let Some(scheme) = scheme else { continue };
        let host: String = code[at + 3..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')).collect();
        let host = host.trim_end_matches(['.', ':', '-']);
        // `https://${sub}.example.com` starts with nothing; `https://api.` + x has no end.
        let whole = host.contains('.') || host.starts_with("localhost") || host.starts_with('[');
        let next = code[at + 3..].as_bytes().get(host.len()).copied();
        if !whole || matches!(next, Some(b'$' | b'.')) || matches!(host, "www.w3.org" | "example.com" | "www.example.com") {
            continue;
        }
        let http = if scheme.ends_with('s') && *scheme != "ws" { "https" } else { "http" };
        if let Ok(origin) = icue_origin(&url_origin(&format!("{http}://{host}"))) {
            out.insert(origin);
        }
    }
    out
}

fn url_origin(raw: &str) -> String {
    url::Url::parse(raw).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// The functions named in `onclick="…"`-style attributes inside `code`, as dotted paths. The
/// runtime carries out a call to one of these from markup the widget adds, and no other.
fn markup_calls(code: &str) -> BTreeSet<String> {
    let ident = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'.');
    let bytes = code.as_bytes();
    let mut out = BTreeSet::new();
    for (at, _) in code.match_indices("on") {
        if at == 0 || !(bytes[at - 1].is_ascii_whitespace() || matches!(bytes[at - 1], b'"' | b'\'')) {
            continue;
        }
        let mut i = at + 2;
        while bytes.get(i).is_some_and(u8::is_ascii_lowercase) {
            i += 1;
        }
        if i == at + 2 || bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while bytes.get(i) == Some(&b'\\') {
            i += 1;
        }
        let Some(quote @ (b'"' | b'\'')) = bytes.get(i).copied() else { continue };
        let body = &bytes[i + 1..(i + 401).min(bytes.len())];
        let body = &body[..body.iter().position(|b| *b == quote || *b == b'\n').unwrap_or(body.len())];
        for (open, _) in body.iter().enumerate().filter(|(_, b)| **b == b'(') {
            let start = body[..open].iter().rposition(|b| !ident(*b)).map_or(0, |p| p + 1);
            let path = String::from_utf8_lossy(&body[start..open]).trim_start_matches("window.").to_string();
            let good = !path.is_empty() && path.split('.').count() <= 5
                && path.split('.').all(|p| p.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$')));
            // What a word means to JavaScript, or a way to run text as code, is not a function to call.
            let word = path.split('.').next().unwrap_or("");
            if good && out.len() < 100 && !["if", "for", "while", "switch", "return", "function", "this", "event", "eval", "Function", "setTimeout", "setInterval", "document", "window", "parent", "top", "import", "new", "typeof", "location"].contains(&word) {
                out.insert(path);
            }
        }
    }
    out
}

/// The origins its manifest asks for by name.
fn declared(permissions: &[Value]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in permissions.iter().filter(|p| p["type"] == "url") {
        let Some(domain) = p["domain"].as_str().map(str::trim).filter(|d| !d.eq_ignore_ascii_case("any")) else { continue };
        let port = p["port"].as_u64().or_else(|| p["port"].as_str()?.parse().ok());
        let local = matches!(domain, "localhost" | "127.0.0.1" | "::1");
        let host = if domain.contains(':') { format!("[{domain}]") } else { domain.to_string() };
        let suffix = port.filter(|p| *p != 443 && *p != 80).map(|p| format!(":{p}")).unwrap_or_default();
        let schemes: &[&str] = if local { &["http"] } else if port == Some(80) { &["http"] } else { &["https"] };
        for scheme in schemes {
            if let Ok(origin) = icue_origin(&url_origin(&format!("{scheme}://{host}{suffix}"))) {
                out.insert(origin);
            }
        }
    }
    out
}

/// Where a CSS rule such as `@import url(…;…);` ends: the first `;` outside quotes and
/// brackets, since Google Fonts puts semicolons in its addresses.
fn rule_end(css: &str) -> usize {
    let (mut quote, mut depth) = (None, 0usize);
    for (at, c) in css.char_indices() {
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ';') if depth == 0 => return at,
            _ => {}
        }
    }
    css.len()
}

/// Whether a relative path leads out of the widget's folder. Widgets share iCUE's own
/// `../../common/` tools this way; the runtime has the one they use, so the tag is dropped.
fn outside(path: &str) -> bool {
    let mut depth = 0i32;
    path.split(['?', '#']).next().unwrap_or("").split('/').any(|part| {
        match part { ".." => depth -= 1, "" | "." => {} , _ => depth += 1 }
        depth < 0
    }) || path.starts_with('/')
}

/// A web address a page loads a file from.
fn remote_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let full = if raw.starts_with("//") { format!("https:{raw}") } else { raw.to_string() };
    url::Url::parse(&full).ok().filter(|u| matches!(u.scheme(), "https" | "http")).map(|u| u.to_string())
}

// ---------------------------------------------------------------- convert ----

struct Vendor<'a> {
    have: &'a BTreeMap<String, Vec<u8>>,
    wanted: BTreeSet<String>,
    files: Files,
    gaps: Vec<String>,
}

impl Vendor<'_> {
    /// The package file for a web address, or None while it still has to be fetched.
    fn file(&mut self, url: &str, extension: &str) -> Option<String> {
        self.wanted.insert(url.to_string());
        let index = self.have.keys().position(|k| k == url)?;
        let name = format!("icue/web-{index}.{extension}");
        if !self.files.contains_key(&name) {
            self.files.insert(name.clone(), Vec::new()); // Taken, before a stylesheet that names itself.
            let bytes = &self.have[url];
            let bytes = match (extension, std::str::from_utf8(bytes)) {
                ("css", Ok(css)) => self.css(css, Some(url), "../").into_bytes(),
                _ => bytes.clone(),
            };
            self.files.insert(name.clone(), bytes);
        }
        Some(name)
    }

    /// Point a stylesheet's web imports and fonts at files in the package. `base` is the
    /// address the stylesheet came from; `up` leads from its folder to the view's.
    fn css(&mut self, css: &str, base: Option<&str>, up: &str) -> String {
        let base = base.and_then(|b| url::Url::parse(b).ok());
        let resolve = |raw: &str| -> Option<String> {
            let raw = raw.trim().trim_matches(['"', '\'']);
            if raw.starts_with("data:") || raw.starts_with('#') || raw.is_empty() {
                return None;
            }
            match &base {
                Some(base) => base.join(raw).ok().map(|u| u.to_string()),
                None => remote_url(raw),
            }
        };
        let mut out = String::new();
        let mut rest = css;
        loop {
            let import = find_ci(rest, "@import");
            let url = find_ci(rest, "url(");
            let Some(at) = import.into_iter().chain(url).min() else { break };
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            if import == Some(at) {
                let end = rule_end(rest);
                let rule = &rest[7..end];
                let quoted = rule.find(['"', '\'']).and_then(|q| {
                    let mark = rule.as_bytes()[q] as char;
                    rule[q + 1..].find(mark).map(|e| rule[q + 1..q + 1 + e].to_string())
                });
                let named = quoted.or_else(|| rule.split_once("url(").and_then(|(_, r)| r.split_once(')')).map(|(u, _)| u.to_string()));
                match named.as_deref().and_then(resolve) {
                    Some(url) => {
                        if let Some(file) = self.file(&url, "css") {
                            out.push_str(&format!("@import url(\"{up}{file}\")"));
                        }
                    }
                    None => out.push_str(&rest[..end]),
                }
                rest = &rest[end..];
                continue;
            }
            let end = rest.find(')').map_or(rest.len(), |e| e + 1);
            // A font built into iCUE: this computer's own sans, not the browser's serif.
            if rest[4..end].trim_start_matches(['"', '\'', ' ']).starts_with("qrc:") {
                out.push_str("local(\"Helvetica Neue\"),local(\"Segoe UI\"),local(\"DejaVu Sans\"),url(\"data:,\")");
                rest = &rest[end..];
                continue;
            }
            let target = resolve(rest[4..end].trim_end_matches(')'));
            let font = target.as_deref().and_then(|t| {
                let path = t.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
                ["woff2", "woff", "ttf", "otf", "png", "jpg", "jpeg", "gif", "webp", "svg"].into_iter().find(|e| path.ends_with(&format!(".{e}")))
            });
            match (target, font) {
                (Some(url), Some(extension)) => match self.file(&url, extension) {
                    Some(file) => out.push_str(&format!("url(\"{up}{file}\")")),
                    None => out.push_str("url(\"\")"),
                },
                _ => out.push_str(&rest[..end]),
            }
            rest = &rest[end..];
        }
        out + rest
    }
}

/// Convert a widget. `remote` holds the web files fetched so far, by address.
pub fn convert(source: &Source, remote: &BTreeMap<String, Vec<u8>>) -> Result<Converted, String> {
    let text = |name: &str| source.files.get(name).map(|b| String::from_utf8_lossy(b).trim_start_matches('\u{feff}').to_string());
    let icue: Value = text("manifest.json").and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object)
        .ok_or("This widget’s manifest.json can’t be read.")?;
    let html = text("index.html").ok_or("This widget has no index.html.")?;
    let translations: Value = text("translation.json").and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let empty = Map::new();
    let words = translations["en"]["translation"].as_object().unwrap_or(&empty);
    let list = |key: &str| icue[key].as_array().cloned().unwrap_or_default();

    let id = icue["id"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or("This widget’s manifest.json has no id.")?;
    let slug: String = id.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let slug = slug.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if slug.is_empty() {
        return Err("This widget’s ID has no letters or digits in it.".into());
    }
    // Two long IDs that share a start stay two packages.
    let slug = if slug.len() > 56 { format!("{}-{:08x}", &slug[..47], fnv(id.as_bytes())) } else { slug };

    let mut vendor = Vendor { have: remote, wanted: BTreeSet::new(), files: Files::new(), gaps: Vec::new() };
    let mut files = Files::new();
    let (mut page, mut code) = (String::new(), String::new());
    let (mut settings, mut properties, mut groups, mut handlers) = (Vec::new(), Vec::new(), Value::Null, Vec::new());
    let (mut inline, mut title, mut head_done) = (0, String::new(), false);
    let head = "<head><script src=\"icue/env.js\"></script><script src=\"/icue-runtime.js\"></script><script src=\"icue/handlers.js\"></script>";

    for piece in pieces(&html) {
        let (name, mut attrs, closed, raw) = match piece {
            Piece::Text(text) => { page.push_str(text); continue }
            Piece::Tag { name, attrs, closed, raw } => (name, attrs, closed, raw),
        };
        // iCUE's globals must exist before anything of the widget's runs, so they go first in
        // the head, or in one of our own when the page left it out.
        if name == "head" {
            page.push_str(head);
            head_done = true;
            continue;
        }
        if !head_done && name != "html" && name != "!doctype" {
            page.push_str(head);
            page.push_str("</head>");
            head_done = true;
        }
        let of = |key: &str| attr(&attrs, key).map(str::to_owned);
        match name.as_str() {
            "base" => continue,
            "meta" if attr(&attrs, "http-equiv").is_some_and(|v| v.eq_ignore_ascii_case("content-security-policy") || v.eq_ignore_ascii_case("refresh")) => continue,
            "meta" if attr(&attrs, "name") == Some("x-icue-property") => {
                if let Some((setting, prop)) = property(&attrs, words) {
                    if prop["unsupported"] == true {
                        vendor.gaps.push(format!("A setting of the type “{}” isn’t available.", plain(prop["type"].as_str().unwrap_or(""), 40)));
                    }
                    if !properties.iter().any(|p: &Value| p["name"] == prop["name"]) {
                        properties.push(prop);
                        if !setting.is_null() {
                            settings.push(setting);
                        }
                    }
                }
            }
            "title" => title = words_of(&unescape(raw.unwrap_or("")), words, 64),
            "link" => {
                let sheet = of("rel").is_some_and(|r| r.to_ascii_lowercase().split_whitespace().any(|r| r == "stylesheet"));
                if let Some(url) = of("href").as_deref().and_then(remote_url) {
                    if !sheet {
                        continue; // preconnect, a web icon, a manifest
                    }
                    let Some(file) = vendor.file(&url, "css") else { continue };
                    attrs.iter_mut().filter(|a| a.name == "href").for_each(|a| a.value = Some(file.clone()));
                    attrs.retain(|a| !matches!(a.name.as_str(), "integrity" | "crossorigin"));
                } else if of("href").is_some_and(|h| outside(h.trim())) {
                    continue;
                }
            }
            "iframe" | "webview" | "object" | "embed" => vendor.gaps.push("Pages inside the widget (iframes) don’t show.".into()),
            _ => {}
        }
        // `onclick="…"`: the code goes to a file, and the runtime listens in its place.
        let mut bound = Vec::new();
        attrs.retain(|a| {
            let event = a.name.strip_prefix("on").filter(|e| !e.is_empty() && e.bytes().all(|b| b.is_ascii_lowercase()));
            let Some(event) = event else { return true };
            bound.push(handlers.len().to_string());
            handlers.push((event.to_string(), a.value.clone().unwrap_or_default()));
            false
        });
        if !bound.is_empty() {
            attrs.push(Attr { name: "data-icue-on".into(), value: Some(bound.join(" ")) });
        }
        if name == "script" {
            let raw = raw.unwrap_or("");
            let kind = attr(&attrs, "type").unwrap_or("").trim().to_ascii_lowercase();
            if attr(&attrs, "id") == Some("x-icue-groups") {
                groups = serde_json::from_str(raw).unwrap_or(Value::Null);
            }
            let module = kind == "module";
            if !(kind.is_empty() || module || kind.contains("javascript") || kind.contains("ecmascript")) {
                write_tag(&mut page, &name, &attrs, false);
                page.push_str(raw);
                page.push_str("</script>");
                continue;
            }
            let file = match attr(&attrs, "src").map(str::trim).filter(|s| !s.is_empty()) {
                Some(src) => match remote_url(src) {
                    Some(url) => match vendor.file(&url, "js") { Some(file) => file, None => continue },
                    None if outside(src) => continue,
                    None => src.trim_start_matches("./").to_string(),
                },
                None if raw.trim().is_empty() => continue,
                None => {
                    inline += 1;
                    code.push_str(raw);
                    code.push('\n');
                    let file = format!("icue/inline-{inline}.js");
                    files.insert(file.clone(), raw.as_bytes().to_vec());
                    file
                }
            };
            let mut held = vec![
                Attr { name: "type".into(), value: Some("text/icue".into()) },
                Attr { name: "data-icue-src".into(), value: Some(file) },
            ];
            if module {
                held.push(Attr { name: "data-icue-module".into(), value: None });
            }
            held.extend(attrs.into_iter().filter(|a| a.name == "id" || a.name.starts_with("data-")));
            write_tag(&mut page, "script", &held, false);
            page.push_str("</script>");
            continue;
        }
        write_tag(&mut page, &name, &attrs, closed);
        if let Some(raw) = raw {
            if name == "style" { page.push_str(&vendor.css(raw, None, "")) } else { page.push_str(raw) }
            page.push_str(&format!("</{name}>"));
        }
    }
    if !head_done {
        page = format!("{head}</head>{page}");
    }

    for (name, bytes) in &source.files {
        if matches!(name.as_str(), "index.html" | "manifest.json" | "translation.json") {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let mut bytes = bytes.clone();
        if lower.ends_with(".css") {
            let up = "../".repeat(name.matches('/').count());
            bytes = vendor.css(&String::from_utf8_lossy(&bytes), None, &up).into_bytes();
        } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
            code.push_str(&String::from_utf8_lossy(&bytes));
            code.push('\n');
        }
        files.insert(name.clone(), bytes);
    }

    // ---- What it may use ----
    let permissions = list("permissions");
    let mut network = declared(&permissions);
    network.extend(origins_in(&code));
    // A declared domain only stands for its subdomains when the code names those.
    let named: Vec<String> = network.iter().cloned().collect();
    network.retain(|o| {
        let host = o.split_once("://").map_or("", |(_, h)| h);
        !named.iter().any(|other| other.ends_with(&format!(".{host}")) && !code.contains(&format!("//{host}")))
    });
    let network: Vec<String> = network.into_iter().take(MAX_CONNECTOR_HOSTS).collect();
    let mut paths = Vec::new();
    for p in permissions.iter().filter(|p| p["type"] == "file" || p["type"] == "folder") {
        let path = p["path"].as_str().unwrap_or("").to_string();
        if icue_path(&path).is_ok() && paths.len() < 16 {
            paths.push(IcuePath { path, folder: p["type"] == "folder" });
        } else {
            vendor.gaps.push(format!("It can’t read “{}”: that’s too broad or not a folder Dashledge knows.", plain(&path, 80)));
        }
    }
    for (kind, what) in [("microphone", "the microphone"), ("camera", "the camera"), ("screen", "the screen"), ("clipboard_read_write", "the clipboard"),
        ("self_signed_certificate", "servers with a self-signed certificate")] {
        if permissions.iter().any(|p| p["type"] == kind) {
            vendor.gaps.push(format!("It can’t use {what}."));
        }
    }
    let (mut plugins, mut globals) = (Vec::new(), Vec::new());
    for entry in list("required_plugins").iter().filter_map(Value::as_str) {
        let module = entry.split(':').next().unwrap_or("").trim_start_matches("widgetbuilder.").to_ascii_lowercase();
        let plugin = match module.as_str() {
            "sensorsdataprovider" => Some(IcuePlugin::Sensors),
            "mediadataprovider" => Some(IcuePlugin::Media),
            "linkprovider" => Some(IcuePlugin::Links),
            "filesystemprovider" => Some(IcuePlugin::Files),
            other => {
                vendor.gaps.push(match other {
                    "fpsdataprovider" => "Game frame rates aren’t available.".into(),
                    "notificationsprovider" => "The notification count stays at zero.".into(),
                    "streamdeck" => "Stream Deck keys aren’t available.".into(),
                    "deviceactionprovider" => "Dials and keys on CORSAIR devices aren’t available.".into(),
                    _ => format!("The iCUE plugin “{}” isn’t available.", plain(other, 60)),
                });
                None
            }
        };
        if let Some(plugin) = plugin.filter(|p| !plugins.contains(p)) {
            plugins.push(plugin);
        }
        let mut chars = module.chars();
        let global = chars.next().map(|c| c.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default();
        if !global.is_empty() && global.bytes().all(|b| b.is_ascii_alphanumeric()) && !globals.contains(&global) {
            globals.push(global);
        }
    }
    // Plugins used without being declared still get their object, as widgets test for them.
    if code.contains("new Function(") || code.contains("eval(") {
        vendor.gaps.push("It builds some of its code while it runs, which Dashledge doesn’t allow. Parts of it may not work.".into());
    }
    // Only the ones it names: authors ship sources, servers and spare icons alongside.
    let styles: String = files.iter().filter(|(n, _)| n.ends_with(".css")).map(|(_, b)| String::from_utf8_lossy(b).into_owned()).collect();
    let left: Vec<&String> = source.skipped.iter().filter(|n| {
        let file = n.rsplit('/').next().unwrap_or(n);
        [html.as_str(), &code, &styles].iter().any(|text| text.contains(file) || text.contains(&file.replace(' ', "%20")))
    }).collect();
    if !left.is_empty() {
        vendor.gaps.push(plain(&format!("Left out {}: {}.", if left.len() == 1 { "a file a widget can’t hold".into() } else { format!("{} files a widget can’t hold", left.len()) },
            left.iter().take(4).map(|s| s.as_str()).collect::<Vec<_>>().join(", ")), 200));
    }

    // ---- Settings, in the order its groups show them ----
    let order: Vec<String> = groups.as_array().into_iter().flatten().flat_map(|g| g["properties"].as_array().cloned().unwrap_or_default())
        .filter_map(|p| p.as_str().map(str::to_owned)).collect();
    settings.sort_by_key(|s| order.iter().position(|o| s["id"] == **o).unwrap_or(usize::MAX));
    if settings.len() > MAX_ICUE_SETTINGS {
        vendor.gaps.push(format!("Only its first {MAX_ICUE_SETTINGS} settings are shown."));
        settings.truncate(MAX_ICUE_SETTINGS);
    }
    // Setting IDs have their own rules, so each gets a plain one and the runtime maps it back.
    for (index, setting) in settings.iter_mut().enumerate() {
        let property = properties.iter_mut().find(|p| p["name"] == setting["id"]).unwrap();
        let id = format!("p{index}");
        property["setting"] = json!(id);
        property["fallback"] = setting["default"].clone();
        setting["id"] = json!(id);
    }

    // ---- The package ----
    let name = icue["name"].as_str().map(|n| words_of(n, words, 64)).filter(|n| !n.is_empty())
        .or(Some(title).filter(|t| !t.is_empty())).unwrap_or_else(|| plain(&id, 64));
    let icon_from = icue["preview_icon"].as_str().map(|p| p.trim_start_matches("./").to_string());
    let icon = icon_from.and_then(|p| {
        let bytes = source.files.get(&p)?;
        crate::archive::icon_data(&p, bytes)?;
        Some((if bytes.starts_with(b"\x89PNG") { "icon.png" } else { "icon.svg" }, bytes.clone()))
    }).unwrap_or(("icon.svg", ICON.into()));
    let mut granted = vec!["icue"];
    if !settings.is_empty() {
        granted.push("settings");
    }
    if settings.iter().any(|s| s["dynamic"] == true) {
        granted.push("settings.choices");
    }
    let mut gaps: Vec<String> = Vec::new();
    for gap in vendor.gaps.iter().map(|g| plain(g, 200)) {
        if !gaps.contains(&gap) && gaps.len() < 32 {
            gaps.push(gap);
        }
    }
    let mut package = json!({
        "apiVersion": 2, "id": format!("{ICUE_PREFIX}{slug}"), "title": name, "category": "iCUE", "icon": icon.0,
        "view": {"entry": "view/index.html", "viewport": "native"},
        "permissions": granted, "settings": settings,
        "icue": {"source": plain(&id, 200), "network": network, "files": paths, "plugins": plugins, "gaps": gaps},
    });
    if let Some(description) = icue["description"].as_str().map(|d| words_of(d, words, 240)).filter(|d| !d.is_empty()) {
        package["description"] = json!(description);
    }
    if let Some(version) = icue["version"].as_str().map(|v| plain(v, 32)).filter(|v| !v.is_empty()) {
        package["version"] = json!(version);
    }
    let modules: Vec<Value> = list("modules").iter().filter_map(Value::as_str).map(|m| m.trim_start_matches("./"))
        .filter(|m| source.files.contains_key(*m)).map(|m| json!(m)).collect();
    let env = json!({"id": id, "properties": properties, "plugins": globals, "modules": modules, "translations": translations,
        "device": format!("{:08x}-0000-4000-8000-{:012x}", fnv(id.as_bytes()), fnv(slug.as_bytes()))});
    // `</` can't end a script in a file, but U+2028 once ended a line in one.
    let env = env.to_string().replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029");
    // Settings written as code become code, each in a file of its own: one that doesn't parse
    // can't take the others with it.
    let mut expressions = Vec::new();
    for property in &properties {
        for what in ["default", "values"] {
            if let Some(code) = property[what].as_str().map(str::trim).filter(|c| !c.is_empty()) {
                if expressions.len() < 40 {
                    let key = format!("{}.{what}", property["name"].as_str().unwrap_or(""));
                    expressions.push(format!("(window.__icueExpressions??={{}})[{}]=()=>(\n{code}\n);\n", json!(key)));
                }
            }
        }
    }
    let bodies: Vec<String> = handlers.iter().map(|(event, body)| format!("[{},function(event){{\n{body}\n}}]", json!(event))).collect();

    let mut out = Files::new();
    for (name, bytes) in files.into_iter().chain(vendor.files) {
        out.insert(format!("view/{name}"), bytes);
    }
    let tags: String = (0..expressions.len()).map(|i| format!("<script src=\"icue/setting-{i}.js\"></script>")).collect();
    let page = page.replacen("<script src=\"icue/handlers.js\"></script>", &format!("<script src=\"icue/handlers.js\"></script>{tags}"), 1);
    for (i, code) in expressions.into_iter().enumerate() {
        out.insert(format!("view/icue/setting-{i}.js"), code.into_bytes());
    }
    // The functions its own code calls from markup it writes, `'<b onclick="pick(3)">'`.
    let calls: Vec<String> = markup_calls(&code).into_iter().map(|path| {
        let owner = path.rsplit_once('.').map_or("this", |(owner, _)| owner);
        format!("{}:function(){{return {path}.apply({owner},arguments)}}", json!(path))
    }).collect();
    out.insert("view/index.html".into(), page.into_bytes());
    out.insert("view/icue/env.js".into(), format!("window.__icue={env};\n").into_bytes());
    out.insert("view/icue/handlers.js".into(), format!("window.__icueCalls={{{}}};\nwindow.__icueHandlers=[{}];\n", calls.join(","), bodies.join(",\n")).into_bytes());
    out.insert(icon.0.into(), icon.1);
    out.insert("widget.json".into(), serde_json::to_vec_pretty(&package).map_err(|e| e.to_string())?);
    let remote: Vec<String> = vendor.wanted.into_iter().filter(|u| !vendor.have.contains_key(u)).collect();
    if vendor.have.len() + remote.len() > MAX_REMOTE {
        return Err(format!("This widget loads more than {MAX_REMOTE} files from the web, so it can’t be imported."));
    }
    if out.len() > MAX_FILES || out.values().map(Vec::len).sum::<usize>() > MAX_PACKAGE {
        return Err(format!("This widget holds more than a package may: {MAX_FILES} files or 8 MiB."));
    }
    Ok(Converted { files: out, remote })
}

/// FNV-1a: a short, stable name for a longer one. Not a secret and not a check.
fn fnv(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |h, b| (h ^ u32::from(*b)).wrapping_mul(0x0100_0193))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{check, pack};

    fn source(manifest: Value, html: &str, more: &[(&str, &str)]) -> Source {
        let mut s = Source::default();
        s.files.insert("manifest.json".into(), manifest.to_string().into_bytes());
        s.files.insert("index.html".into(), html.as_bytes().to_vec());
        for (name, text) in more {
            s.files.insert(name.to_string(), text.as_bytes().to_vec());
        }
        s
    }
    fn base() -> Value {
        json!({"id": "com.acme.Clock", "name": "Clock", "version": "1.2.0", "description": "Shows the time"})
    }
    fn run(s: &Source) -> (Value, crate::manifest::Manifest, Files) {
        let done = convert(s, &BTreeMap::new()).unwrap();
        let raw: Value = serde_json::from_slice(&done.files["widget.json"]).unwrap();
        let manifest = check(&raw, &done.files).unwrap();
        (raw, manifest, done.files)
    }
    fn page(files: &Files) -> String {
        String::from_utf8(files["view/index.html"].clone()).unwrap()
    }

    #[test]
    fn no_inline_code_is_left_and_scripts_keep_their_order() {
        let html = r#"<!DOCTYPE html><html><head><title>tr('Clock')</title><!-- <script>no()</script> -->
<script>class A { x() { return "</div>" + (1 < 2) } }</script><script src="./scripts/main.js"></script></head>
<body onload="start()"><button onclick='go("a")' ONMOUSEDOWN=x()>Go</button><script type="module">import "./m.mjs"</script>
<script type="application/json" id="data">{"a": 1}</script></body></html>"#;
        let (_, manifest, files) = run(&source(base(), html, &[("scripts/main.js", "main()"), ("m.mjs", "1")]));
        let page = page(&files);
        assert!(!page.contains("onclick") && !page.to_lowercase().contains("onmousedown") && !page.contains("onload="), "{page}");
        assert_eq!(files["view/icue/inline-1.js"], br#"class A { x() { return "</div>" + (1 < 2) } }"#);
        let order: Vec<usize> = ["icue/env.js", "/icue-runtime.js", "icue/inline-1.js", "scripts/main.js", "icue/inline-2.js"].iter().map(|f| page.find(f).unwrap_or_else(|| panic!("{f} in {page}"))).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        assert!(page.contains("data-icue-module") && page.contains(r#"<script type="application/json" id="data">{"a": 1}</script>"#));
        assert!(page.contains("<!-- <script>no()</script> -->"), "a comment stays a comment");
        let handlers = String::from_utf8(files["view/icue/handlers.js"].clone()).unwrap();
        assert!(handlers.contains("go(\"a\")") && handlers.contains("\"load\"") && handlers.contains("\"mousedown\""));
        assert_eq!(manifest.id, "plugin.icue.com-acme-clock");
    }

    #[test]
    fn a_page_without_a_head_still_gets_the_runtime_first() {
        for html in ["<script>a()</script>", "<html><body><script>a()</script></body></html>", "just text"] {
            let (_, _, files) = run(&source(base(), html, &[]));
            let page = page(&files);
            assert!(page.contains("<head><script src=\"icue/env.js\">"), "{page}");
            assert!(page.find("icue-runtime").unwrap() < page.find("inline-1").unwrap_or(usize::MAX));
        }
    }

    #[test]
    fn settings_come_from_icue_properties_in_their_groups_order() {
        let html = r##"<head>
<meta name="x-icue-property" content="textColor" data-label="tr('Text')" data-type="color" data-default="'#FFF'">
<meta name="x-icue-property" content="size" data-label="Size" data-type="slider" data-default="40" data-min="10" data-max="90" data-step="0.5" data-unit-label="'%'" />
<meta name="x-icue-property" content="on" data-label="'On'" data-type="switch" data-default="true">
<meta name="x-icue-property" content="face" data-label="'Face'" data-type="combobox" data-default="'b'" data-values="[{'key':'a','value':tr('Round')},{'key':'b','value':'Square'},]">
<meta name="x-icue-property" content="zone" data-label="'Zone'" data-type="combobox" data-default="Zones.here()" data-values="Zones.all()">
<meta name="x-icue-property" content="apiToken" data-label="'API token'" data-type="textfield" data-default="''">
<meta name="x-icue-property" content="author" data-label="'Author'" data-type="textfield" data-default="'Me'">
<meta name="x-icue-property" content="bg" data-label="'Background'" data-type="media-selector">
<meta name="x-icue-property" content="temps" data-label="'Sensors'" data-type="sensors-factory" data-default="plugins.Sensorsdataprovider.getDefaultSensorIdBlock('temperature')">
<script type="application/json" id="x-icue-groups">[{"title":"x","properties":["face","size"]}]</script></head>"##;
        let (raw, manifest, files) = run(&source(base(), html, &[("translation.json", r#"{"en":{"translation":{"Text":"Text colour","Round":"Circle"}}}"#)]));
        let of = |label: &str| raw["settings"].as_array().unwrap().iter().find(|s| s["label"] == label).unwrap_or_else(|| panic!("{label}: {raw}")).clone();
        assert_eq!(raw["settings"][0]["label"], "Face");
        assert_eq!(raw["settings"][1]["label"], "Size (%)");
        assert_eq!(of("Text colour")["default"], "#ffffff");
        assert_eq!((of("Size (%)")["min"].clone(), of("Size (%)")["step"].clone()), (json!(10.0), json!(0.5)));
        assert_eq!(of("On")["default"], true);
        assert_eq!(of("Face")["options"][0], json!({"value": "a", "label": "Circle"}));
        assert_eq!(of("Face")["default"], "b");
        assert_eq!(of("Zone")["dynamic"], true, "a list that has to run is offered by the view");
        assert_eq!(of("API token")["type"], "secret");
        assert_eq!(of("Author")["type"], "text");
        assert_eq!(of("Background")["type"], "image");
        assert_eq!(of("Sensors")["type"], "multi");
        assert_eq!(manifest.settings.len(), 9);
        let code: String = files.iter().filter(|(n, _)| n.starts_with("view/icue/setting-")).map(|(_, b)| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(code.contains("[\"zone.default\"]=()=>(\nZones.here()\n)") && code.contains("Zones.all()") && code.contains("getDefaultSensorIdBlock"));
        assert!(page(&files).contains("icue/setting-0.js"));
    }

    #[test]
    fn only_plain_expressions_are_read_and_nothing_runs() {
        let words = Map::new();
        for (text, value) in [("'a\\'b'", json!("a'b")), ("-1.5", json!(-1.5)), ("['x', \"y\"]", json!(["x", "y"])), ("{a: 1, 'b': [true]}", json!({"a": 1, "b": [true]})), ("'A' + tr('B')", json!("AB")), ("(3)", json!(3))] {
            assert_eq!(literal(text, &words), Some(value), "{text}");
        }
        for text in ["alert(1)", "a.b", "1 + 1", "`${x}`", "'a", "[1", "x => x", "", "'a' 'b'"] {
            assert_eq!(literal(text, &words), None, "{text}");
        }
        assert_eq!(literal(&"[".repeat(5000), &words), None, "deep nesting stops");
    }

    #[test]
    fn sites_come_from_the_code_and_the_manifest() {
        let mut m = base();
        m["permissions"] = json!([{"type": "url", "domain": "open-meteo.com"}, {"type": "url", "domain": "any"}, {"type": "url", "domain": "localhost", "port": 8765}]);
        let html = r#"<a href="https://github.com/acme">me</a><script>fetch('https://api.open-meteo.com/v1?x=1'); new WebSocket("wss://live.example.org/ws");
 fetch(`https://${host}/x`); fetch('http://127.0.0.1:8080/levels'); const ns='http://www.w3.org/2000/svg'; const u='https://app.localhost/x'</script>"#;
        let (raw, _, _) = run(&source(m, html, &[]));
        assert_eq!(raw["icue"]["network"], json!(["http://127.0.0.1:8080", "http://localhost:8765", "https://api.open-meteo.com", "https://live.example.org"]));
    }

    #[test]
    fn web_scripts_and_fonts_are_fetched_once_and_kept_in_the_package() {
        let html = r#"<head><link rel="preconnect" href="https://fonts.gstatic.com"><link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=A&amp;display=swap">
<script src="//cdn.example.org/lib.js" integrity="sha384-x"></script><style>@import url('https://fonts.googleapis.com/b.css'); a{background:url(img/x.png)}</style></head>"#;
        let s = source(base(), html, &[]);
        let mut have = BTreeMap::new();
        let first = convert(&s, &have).unwrap();
        assert_eq!(first.remote, ["https://cdn.example.org/lib.js", "https://fonts.googleapis.com/b.css", "https://fonts.googleapis.com/css2?family=A&display=swap"]);
        have.insert(first.remote[0].clone(), b"lib()".to_vec());
        have.insert(first.remote[1].clone(), b"".to_vec());
        have.insert(first.remote[2].clone(), b"@font-face{src:url(https://fonts.gstatic.com/a.woff2) format('woff2')}".to_vec());
        let second = convert(&s, &have).unwrap();
        assert_eq!(second.remote, ["https://fonts.gstatic.com/a.woff2"]);
        have.insert(second.remote[0].clone(), b"wOF2".to_vec());
        let done = convert(&s, &have).unwrap();
        assert!(done.remote.is_empty());
        let page = page(&done.files);
        assert!(!page.contains("https://") && !page.contains("cdn.example"), "{page}");
        assert!(page.contains("url(img/x.png)"), "its own files keep their paths");
        let css = done.files.iter().find(|(n, b)| n.ends_with(".css") && b.starts_with(b"@font-face")).unwrap();
        assert!(String::from_utf8_lossy(css.1).contains("url(\"../icue/web-"));
    }

    #[test]
    fn what_wont_work_is_named() {
        let mut m = base();
        m["required_plugins"] = json!(["widgetbuilder.fpsdataprovider:Fps:1.0", "widgetbuilder.sensorsdataprovider:Sensors:1.0", "widgetbuilder.streamdeck:StreamDeck:1.2"]);
        m["permissions"] = json!([{"type": "folder", "path": "<Home>"}, {"type": "file", "path": "<Documents>/a.txt"}, {"type": "file", "path": "<Documents>/../.ssh/id"}, {"type": "camera"}]);
        let mut s = source(m, "<iframe src='https://x.org'></iframe><video src='media/intro.mp4'></video><script>eval('1')</script>", &[]);
        s.skipped.extend(["media/intro.mp4".into(), "tools/build.sh".into()]);
        let (raw, _, _) = run(&s);
        let gaps = raw["icue"]["gaps"].to_string();
        for part in ["frame rates", "Stream Deck", "<Home>", ".ssh", "camera", "iframes", "builds some of its code", "intro.mp4"] {
            assert!(gaps.contains(part), "{part} in {gaps}");
        }
        assert!(!gaps.contains("build.sh"), "a file it never uses isn't missed");
        assert_eq!(raw["icue"]["plugins"], json!(["sensors"]));
        assert_eq!(raw["icue"]["files"], json!([{"path": "<Documents>/a.txt"}]));
    }

    #[test]
    fn an_icuewidget_is_read_from_its_zip_and_a_dashledge_package_is_not_one() {
        let s = source(base(), "<p>hi</p>", &[("resources/a b.png", "x")]);
        let zip = pack(&s.files).unwrap();
        assert!(is_icue(&zip));
        let read = read(&zip).unwrap();
        assert_eq!(read.skipped, ["resources/a b.png"]);
        let done = convert(&read, &BTreeMap::new()).unwrap();
        assert!(!is_icue(&pack(&done.files).unwrap()));
        assert!(!is_icue(b"PK nothing"));
        // Paths that leave the widget refuse it.
        let mut away = s.files.clone();
        away.insert("../evil.js".into(), b"x".to_vec());
        assert!(super::read(&pack(&away).unwrap()).unwrap_err().contains("outside"));
    }

    #[test]
    fn the_icue_section_is_only_for_imported_widgets() {
        let (raw, _, files) = run(&source(base(), "<p>hi</p>", &[]));
        let mut other = raw.clone();
        other["id"] = json!("plugin.alice.clock");
        assert!(check(&other, &files).is_err(), "another package can't take the permission");
        let mut bare = raw.clone();
        bare.as_object_mut().unwrap().remove("icue");
        assert!(check(&bare, &files).is_err(), "nor the ID without what it declares");
        for permission in ["links", "ui", "mac.metrics", "speech"] {
            let mut more = raw.clone();
            more["permissions"].as_array_mut().unwrap().push(json!(permission));
            assert!(check(&more, &files).is_err(), "{permission}");
        }
        let mut wide = raw;
        wide["icue"]["files"] = json!([{"path": "/", "folder": true}]);
        assert!(check(&wide, &files).is_err());
    }

    #[test]
    fn only_functions_its_own_markup_calls_are_listed() {
        let code = r#"el.innerHTML = '<b onclick="pick(3)">' + "<i onclick=\"ui.close(this)\">" + `<u onerror='eval(x)' onclick='if(a) go()'>`; const only = 'on'; on("x"); button.onclick=start;"#;
        assert_eq!(markup_calls(code).into_iter().collect::<Vec<_>>(), ["go", "pick", "ui.close"]);
    }

    #[test]
    fn a_semicolon_inside_an_import_doesnt_end_it() {
        assert_eq!(rule_end("@import url('https://f.example/css2?w=400;600');a{}"), 47);
        assert_eq!(rule_end("@import url(https://f.example/css2?w=400;600);a{}"), 45);
        assert!(outside("../../common/x.js") && outside("/x.js") && outside("a/../../x.js") && !outside("a/../x.js") && !outside("./a/x.js"));
    }

    #[test]
    fn broad_folders_are_refused() {
        for bad in ["<Home>", "<Home>/", "<AppData>", "/", "/Users/me", "C:/", "C:/Users/me", "<Other>/x", "relative/x", "<Documents>/../x", "<Documents>x"] {
            assert!(icue_path(bad).is_err(), "{bad}");
        }
        for good in ["<Documents>", "<Documents>/a.txt", "<Home>/notes/a.txt", "/Users/me/notes/a.txt", "C:\\Users\\me\\a.json", "<AppData>/logs"] {
            assert!(icue_path(good).is_ok(), "{good}");
        }
    }
}
