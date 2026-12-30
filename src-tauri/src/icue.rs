//! What an imported iCUE widget may do outside its frame.
//!
//! `package-core/src/icue.rs` turns an `.icuewidget` into a package; `ui/icue-runtime.js` gives
//! its code the iCUE globals in the usual sandboxed frame. That frame has no network, storage
//! or files, so everything comes here through the bridge, and each command checks it again:
//! - **Sites.** Only origins the user approved: the ones on the install sheet, then any the
//!   widget asked for later and the user allowed in Settings. A redirect isn't followed; the
//!   runtime asks for its target like any other address. The app's own hosts are refused.
//! - **Keys.** A key typed in the widget's settings goes to the vault. The widget gets a
//!   stand-in (`dls_…`); it's swapped for the key here, in requests to approved sites only,
//!   and masked in everything that comes back.
//! - **Files.** Read only, inside the paths the install sheet named, never through a link out
//!   of them, and never where keys are kept.
use crate::package_connector::{self, Masker, Request};
use crate::package_manifest::{icue_origin, Auth, Icue, IcuePath, IcuePlugin, Permission, SettingKind};
use base64::{engine::general_purpose::STANDARD, Engine};
use dashledge_package_core::{archive::Files, icue as convert};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::Manager;

/// Requests one widget may have on their way at once; the runtime queues the rest.
const IN_FLIGHT: usize = 8;
const BODY_LIMIT: usize = 1024 * 1024;
const STORAGE_LIMIT: usize = 4 * 1024 * 1024;
/// Sites a widget may have waiting for an answer, so one can't fill Settings.
const ASKED_LIMIT: usize = 24;
const FILE_LIMIT: u64 = 1024 * 1024;
const FOLDER_FILES: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(30);
/// The start of the error for a site the user hasn't approved; the runtime looks for it.
pub const BLOCKED: &str = "Blocked:";
const STAND_IN: &str = "dls_";
const STAND_IN_LEN: usize = 4 + 32;

// ---------------------------------------------------------------- import ----

/// Convert a widget, fetching the scripts, stylesheets and fonts it loads from the web.
/// Each is a plain GET with no credential, and what arrives becomes part of the package.
pub async fn build(source: convert::Source) -> Result<Files, String> {
    let mut have: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut missing = BTreeSet::new();
    // A stylesheet may import another, which names fonts: three rounds cover it.
    for _ in 0..4 {
        let mut done = convert::convert(&source, &have)?;
        if done.remote.is_empty() {
            say_missing(&mut done.files, &missing)?;
            return Ok(done.files);
        }
        for address in done.remote {
            // A dead font link shouldn't cost the widget: it goes without, and the sheet says so.
            let bytes = match fetch_part(&address).await {
                Ok(bytes) => bytes,
                Err(_) => {
                    missing.insert(Url::parse(&address).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default());
                    Vec::new()
                }
            };
            have.insert(address, bytes);
        }
    }
    Err("This widget loads too many files from the web, so it can’t be imported.".into())
}

fn say_missing(files: &mut Files, missing: &BTreeSet<String>) -> Result<(), String> {
    if missing.is_empty() {
        return Ok(());
    }
    let mut raw: Value = files.get("widget.json").and_then(|b| serde_json::from_slice(b).ok()).ok_or("This widget couldn’t be converted.")?;
    if let Some(gaps) = raw["icue"]["gaps"].as_array_mut() {
        gaps.truncate(15);
        let hosts = missing.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
        gaps.push(json!(format!("Some of its files couldn’t be fetched from {}. Import it again to retry.", hosts.chars().take(120).collect::<String>())));
    }
    files.insert("widget.json".into(), serde_json::to_vec_pretty(&raw).map_err(|e| e.to_string())?);
    Ok(())
}

/// A widget's web files are fetched before the user has approved anything, so only from
/// public sites over HTTPS: never this computer or the local network.
fn public_site(url: &Url) -> bool {
    url.scheme() == "https" && url.port().is_none() && url.domain().is_some_and(|d| {
        let d = d.trim_end_matches('.');
        d.contains('.') && ![".local", ".localhost", ".lan", ".internal", ".home", ".home.arpa", ".test"].iter().any(|end| d.ends_with(end))
    })
}

async fn fetch_part(address: &str) -> Result<Vec<u8>, String> {
    let mut url = Url::parse(address).map_err(|_| "Its address isn’t valid.")?;
    if url.scheme() == "http" {
        let _ = url.set_scheme("https");
    }
    for _ in 0..4 {
        if !public_site(&url) {
            return Err("It isn’t on a public site.".into());
        }
        // Google Fonts answers with WOFF2 only to a browser it knows.
        let headers = vec![("User-Agent".to_string(), "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36".to_string())];
        let reply = package_connector::exchange("", None, &Auth::None, request(url.clone(), "GET", headers, None, None)).await?;
        if (300..400).contains(&reply.status) {
            let next = reply.headers.get("location").and_then(Value::as_str).ok_or("Its site redirected nowhere.")?;
            url = url.join(next).map_err(|_| "Its site redirected nowhere.")?;
            continue;
        }
        return if (200..300).contains(&reply.status) { Ok(reply.body) } else { Err(format!("Its site answered HTTP {}.", reply.status)) };
    }
    Err("Its site redirected too many times.".into())
}

fn request(url: Url, method: &str, headers: Vec<(String, String)>, body: Option<Vec<u8>>, authorization: Option<String>) -> Request {
    Request { url, method: method.into(), headers, body, timeout: Some(TIMEOUT), range: None, authorization }
}

/// A widget the user added to iCUE on this computer.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Found {
    /// Its folder's name, which is how Settings names it back.
    folder: String,
    name: String,
    description: String,
}

/// Where iCUE keeps the widgets a user adds. Only these: the ones iCUE ships are CORSAIR's.
fn icue_folder() -> Option<PathBuf> {
    icue_data().map(|d| d.join("html_widgets")).filter(|d| d.is_dir())
}

fn icue_data() -> Option<PathBuf> {
    if cfg!(target_os = "macos") { dirs::home_dir().map(|h| h.join("Library/Preferences/com.corsair/CUE5")) }
    // iCUE has used both of Windows' application-data folders.
    else { [dirs::config_dir(), dirs::data_local_dir()] // another app's folder
        .into_iter().flatten().map(|d| d.join("Corsair").join("CUE5")).find(|d| d.join("html_widgets").is_dir()) }
}

/// Folders under `root` that hold a widget, by their path from it.
fn find_widgets(root: &Path) -> Vec<(String, PathBuf)> {
    fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
        if depth > 4 || out.len() >= 200 {
            return;
        }
        if dir.join("manifest.json").is_file() && dir.join("index.html").is_file() {
            if let Ok(name) = dir.strip_prefix(root) {
                out.push((name.to_string_lossy().replace('\\', "/"), dir.to_path_buf()));
            }
            return;
        }
        let mut entries: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries.into_iter().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
            walk(root, &entry.path(), depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(root, root, 0, &mut out);
    out
}

/// Read a widget's folder within a package's limits. Links are skipped.
fn read_folder(dir: &Path) -> Result<convert::Source, String> {
    fn walk(root: &Path, dir: &Path, depth: usize, source: &mut convert::Source, total: &mut u64) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|_| "Dashledge couldn’t read that widget’s folder.")?.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() && depth < 7 {
                walk(root, &path, depth + 1, source, total)?;
            } else if kind.is_file() {
                let name = path.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
                if entry.metadata().is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
                    source.skipped.push(name);
                    continue;
                }
                source.add(&name, fs::read(&path).map_err(|_| "Dashledge couldn’t read that widget’s files.")?, total)?;
            }
        }
        Ok(())
    }
    let mut source = convert::Source::default();
    walk(dir, dir, 0, &mut source, &mut 0)?;
    Ok(source)
}

/// The widgets in iCUE on this computer, for Settings to offer.
#[tauri::command]
pub fn icue_widgets(window: tauri::WebviewWindow) -> Result<Vec<Found>, String> {
    crate::package_store::settings_only(&window)?;
    let Some(root) = icue_folder() else { return Ok(Vec::new()) };
    Ok(find_widgets(&root).into_iter().filter_map(|(folder, dir)| {
        let m: Value = serde_json::from_str(fs::read_to_string(dir.join("manifest.json")).ok()?.trim_start_matches('\u{feff}')).ok()?;
        let text = |key: &str, max: usize| m[key].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(max).collect::<String>();
        Some(Found { name: Some(text("name", 64)).filter(|n| !n.is_empty()).unwrap_or_else(|| folder.clone()), description: text("description", 200), folder })
    }).collect())
}

/// Package one of them, as a ZIP `inspect_widget_package` and `install_widget_package` take.
#[tauri::command]
pub async fn icue_widget_package(window: tauri::WebviewWindow, folder: String) -> Result<tauri::ipc::Response, String> {
    crate::package_store::settings_only(&window)?;
    let root = icue_folder().ok_or("iCUE has no widgets on this computer.")?;
    // The folder is found again here, so a name can't lead anywhere else.
    let dir = find_widgets(&root).into_iter().find(|(name, _)| *name == folder).ok_or("That widget is no longer in iCUE.")?.1;
    let files = build(read_folder(&dir)?).await?;
    Ok(tauri::ipc::Response::new(dashledge_package_core::archive::pack(&files)?))
}

// ---------------------------------------------------------------- access ----

/// What the user said about sites that weren't on the install sheet.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Access {
    pub allowed: BTreeSet<String>,
    pub blocked: BTreeSet<String>,
    pub asked: BTreeSet<String>,
    /// Stand-ins whose key the user lets the widget read, for one that has to work on the
    /// key itself, such as a server that wants a hash of the password.
    pub readable: BTreeSet<String>,
}

/// Guards every file this module writes, so two placements can't lose each other's change.
static DISK: Mutex<()> = Mutex::new(());

fn data_file(kind: &str, what: &str) -> Result<PathBuf, String> {
    // The kind is a validated package ID, but this makes a path of it.
    let name = kind.strip_prefix(dashledge_package_core::manifest::ICUE_PREFIX).unwrap_or("");
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err("Unknown widget".into());
    }
    let app = crate::APP.get().ok_or("Dashledge isn’t ready yet.")?;
    Ok(app.path().app_local_data_dir().map_err(|e| e.to_string())?.join("icue").join(format!("{name}.{what}.json")))
}

fn read_json<T: Default + for<'a> Deserialize<'a>>(file: &Path) -> T {
    fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write_json(file: &Path, value: &impl Serialize) -> Result<(), String> {
    let dir = file.parent().ok_or("Invalid path")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut temp, &serde_json::to_vec(value).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    temp.persist(file).map(|_| ()).map_err(|e| e.to_string())
}

/// `localhost` and `127.0.0.1` are one place, and widgets use both.
fn same_site(origin: &str) -> String {
    origin.replacen("://127.0.0.1", "://localhost", 1).replacen("://[::1]", "://localhost", 1)
}

/// The address, when the user approved its site. Otherwise its origin, to ask about.
fn check_site(raw: &str, declared: &[String], access: &Access) -> Result<Url, Result<String, String>> {
    let url = Url::parse(raw).map_err(|_| Err("That isn’t a full web address.".to_string()))?;
    let scheme = match url.scheme() { "https" | "wss" => "https", "http" | "ws" => "http", _ => return Err(Err("Only http, https, ws and wss addresses work here.".into())) };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Err("Addresses can’t carry a user name or password.".into()));
    }
    let mut http = url.clone();
    http.set_scheme(scheme).map_err(|_| Err("Invalid address".to_string()))?;
    let origin = icue_origin(&http.origin().ascii_serialization()).map_err(Err)?;
    let site = same_site(&origin);
    let is = |o: &String| same_site(o) == site;
    if access.blocked.iter().any(is) || !(declared.iter().any(is) || access.allowed.iter().any(is)) {
        return Err(Ok(origin));
    }
    Ok(url)
}

/// A viewer's widget and what it was installed with. `plugin` names the iCUE plugin the call
/// belongs to, which the widget must have declared.
fn widget(id: &str, viewer: &str, plugin: Option<IcuePlugin>) -> Result<(String, Icue), String> {
    widget_with_keys(id, viewer, plugin).map(|(kind, icue, _)| (kind, icue))
}

/// Also says whether its settings hold any key: the vault is only opened for a widget that
/// has one, since that may ask the user to unlock their connections.
fn widget_with_keys(id: &str, viewer: &str, plugin: Option<IcuePlugin>) -> Result<(String, Icue, bool), String> {
    let (kind, _) = package_connector::feed_connection(id, viewer, None)?;
    let manifest = package_connector::installed_manifest(&kind)?;
    let icue = manifest.icue.filter(|_| manifest.permissions.contains(&Permission::Icue)).ok_or("This isn’t an imported iCUE widget.")?;
    if plugin.is_some_and(|p| !icue.plugins.contains(&p)) {
        return Err("This widget didn’t declare that iCUE plugin.".into());
    }
    let keys = manifest.settings.iter().any(|s| s.kind == SettingKind::Secret);
    Ok((kind, icue, keys))
}

/// The key a stand-in is for, looked up for this widget only.
fn key_of(kind: &str, keys: bool, name: &str) -> Result<Option<String>, String> {
    if keys { crate::vault::icue_get(kind, name) } else { Ok(None) }
}

/// Check an address, and remember a site the user hasn't answered about yet.
fn reach(kind: &str, icue: &Icue, raw: &str) -> Result<Url, String> {
    let _disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let file = data_file(kind, "access")?;
    let mut access: Access = read_json(&file);
    match check_site(raw, &icue.network, &access) {
        Ok(url) => Ok(url),
        Err(Err(error)) => Err(error),
        Err(Ok(origin)) => {
            if !access.blocked.contains(&origin) && access.asked.len() < ASKED_LIMIT && access.asked.insert(origin.clone()) {
                write_json(&file, &access)?;
            }
            Err(format!("{BLOCKED} {origin}"))
        }
    }
}

/// The sites an imported widget may reach, asks for and may not, for its page in Settings.
#[tauri::command]
pub fn icue_access(window: tauri::WebviewWindow, id: String) -> Result<Value, String> {
    crate::package_store::settings_only(&window)?;
    let icue = package_connector::installed_manifest(&id)?.icue.ok_or("This isn’t an imported iCUE widget.")?;
    let access: Access = read_json(&data_file(&id, "access")?);
    let allowed: BTreeSet<&String> = icue.network.iter().chain(&access.allowed).filter(|o| !access.blocked.contains(*o)).collect();
    Ok(json!({"allowed": allowed, "asked": access.asked, "blocked": access.blocked}))
}

/// Allow or block one site. Only Settings asks, so nothing on the Edge can approve itself.
#[tauri::command]
pub fn icue_allow(window: tauri::WebviewWindow, id: String, origin: String, allow: bool) -> Result<(), String> {
    crate::package_store::settings_only(&window)?;
    let icue = package_connector::installed_manifest(&id)?.icue.ok_or("This isn’t an imported iCUE widget.")?;
    let origin = icue_origin(&origin)?;
    let _disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let file = data_file(&id, "access")?;
    let mut access: Access = read_json(&file);
    answer(&mut access, &icue.network, origin, allow);
    write_json(&file, &access)
}

fn answer(access: &mut Access, declared: &[String], origin: String, allow: bool) {
    access.asked.remove(&origin);
    if allow {
        access.blocked.remove(&origin);
        if !declared.contains(&origin) {
            access.allowed.insert(origin);
        }
    } else {
        access.allowed.remove(&origin);
        access.blocked.insert(origin);
    }
}

/// Forget everything kept for a removed widget: its answers, storage and keys.
pub fn forget(kind: &str) {
    for what in ["access", "storage"] {
        if let Ok(file) = data_file(kind, what) {
            let _ = fs::remove_file(file);
        }
    }
    if kind.starts_with(dashledge_package_core::manifest::ICUE_PREFIX) {
        let _ = crate::vault::icue_forget_all(kind);
    }
}

// ------------------------------------------------------------------ keys ----

/// Keep a key typed in a widget's settings in the vault, and return its stand-in. The
/// layout and the widget only ever hold the stand-in.
#[tauri::command]
pub fn icue_secret(id: String, value: String) -> Result<String, String> {
    if package_connector::installed_manifest(&id)?.icue.is_none() {
        return Err("This isn’t an imported iCUE widget.".into());
    }
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    if value.len() > 4096 || value.chars().any(char::is_control) || value.contains(STAND_IN) {
        return Err("That key is too long, or has characters a key can’t have.".into());
    }
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(|_| "Dashledge couldn’t save the key.")?;
    let name = STAND_IN.to_string() + &bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    crate::vault::icue_put(&id, &name, value.to_string())?;
    Ok(name)
}

/// Let the widget read one of its keys, or stop. The user decides, beside the key.
#[tauri::command]
pub fn icue_secret_readable(id: String, name: String, readable: Option<bool>) -> Result<bool, String> {
    if package_connector::installed_manifest(&id)?.icue.is_none() || stand_ins(&name) != BTreeSet::from([name.clone()]) {
        return Err("That isn’t a key of this widget.".into());
    }
    let _disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let file = data_file(&id, "access")?;
    let mut access: Access = read_json(&file);
    if let Some(on) = readable {
        if on { access.readable.insert(name.clone()); } else { access.readable.remove(&name); }
        write_json(&file, &access)?;
    }
    Ok(access.readable.contains(&name))
}

/// A key the user lets this widget read, or None: it then keeps the stand-in.
#[tauri::command]
pub fn icue_key(id: String, viewer: String, name: String) -> Result<Option<String>, String> {
    let (kind, _, keys) = widget_with_keys(&id, &viewer, None)?;
    let access: Access = read_json(&data_file(&kind, "access")?);
    if access.readable.contains(&name) { key_of(&kind, keys, &name) } else { Ok(None) }
}

/// The stand-ins in `text`.
fn stand_ins(text: &str) -> BTreeSet<String> {
    text.match_indices(STAND_IN).filter_map(|(at, _)| text.get(at..at + STAND_IN_LEN))
        .filter(|s| s[4..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).map(str::to_owned).collect()
}

/// Every byte but unreserved ones as `%XX`, so a key can't add a parameter or a path step.
fn encoded(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn in_json(text: &str) -> String {
    let quoted = Value::String(text.into()).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

/// What a request becomes once its stand-ins are the keys they stand for.
#[derive(Debug, Default, PartialEq)]
struct Filled {
    url: String,
    headers: Vec<(String, String)>,
    authorization: Option<String>,
    body: Option<Vec<u8>>,
    /// Every form of a key the request holds, to mask in the reply.
    secrets: Vec<String>,
}

/// Put keys in place of stand-ins. `lookup` finds a key by its stand-in, for this widget
/// only. A key never goes into the address's host, where it would travel as a DNS name.
fn fill(url: &Url, headers: Vec<(String, String)>, body: Option<Vec<u8>>, mut lookup: impl FnMut(&str) -> Result<Option<String>, String>) -> Result<Filled, String> {
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let mut swap = |text: &str, form: &dyn Fn(&str) -> String| -> Result<String, String> {
        let mut out = text.to_string();
        for name in stand_ins(text) {
            if !found.contains_key(&name) {
                if let Some(key) = lookup(&name)? {
                    found.insert(name.clone(), key);
                }
            }
            if let Some(key) = found.get(&name) {
                out = out.replace(&name, &form(key));
            }
        }
        Ok(out)
    };
    let mut filled = Filled { url: swap(url.as_str(), &encoded)?, ..Default::default() };
    if Url::parse(&filled.url).map(|u| u.origin()).ok() != Some(url.origin()) {
        return Err("A key can’t be part of a site’s name.".into());
    }
    let json_body = headers.iter().any(|(n, v)| n.eq_ignore_ascii_case("content-type") && v.contains("json"));
    let form_body = headers.iter().any(|(n, v)| n.eq_ignore_ascii_case("content-type") && v.contains("urlencoded"));
    let mut derived = Vec::new();
    for (name, value) in headers {
        let basic = value.get(..6).filter(|p| p.eq_ignore_ascii_case("basic ")).and_then(|_| STANDARD.decode(value[6..].trim()).ok()).and_then(|b| String::from_utf8(b).ok());
        let value = match basic {
            // `btoa(user + ':' + key)`: the stand-in is inside the encoding.
            Some(pair) if !stand_ins(&pair).is_empty() => {
                let packed = STANDARD.encode(swap(&pair, &str::to_owned)?);
                derived.push(packed.clone());
                format!("Basic {packed}")
            }
            _ => swap(&value, &str::to_owned)?,
        };
        if value.chars().any(|c| c.is_control()) || value.len() > 16 * 1024 {
            return Err("That request header isn’t valid.".into());
        }
        if name.eq_ignore_ascii_case("authorization") { filled.authorization = Some(value) } else { filled.headers.push((name, value)) }
    }
    filled.body = match body {
        Some(bytes) => Some(match std::str::from_utf8(&bytes) {
            Ok(text) if json_body || text.trim_start().starts_with(['{', '[']) => swap(text, &in_json)?.into_bytes(),
            Ok(text) if form_body => swap(text, &encoded)?.into_bytes(),
            Ok(text) => swap(text, &str::to_owned)?.into_bytes(),
            Err(_) => bytes,
        }),
        None => None,
    };
    for key in found.into_values() {
        for form in [encoded(&key), in_json(&key), STANDARD.encode(&key), key] {
            if !derived.contains(&form) {
                derived.push(form);
            }
        }
    }
    filled.secrets = derived;
    Ok(filled)
}

fn mask(bytes: &[u8], secrets: &[String]) -> Vec<u8> {
    let mut masker = Masker::new(secrets.iter().map(String::as_str));
    let mut out = masker.push(bytes);
    out.extend(masker.finish());
    out
}

// --------------------------------------------------------------- network ----

#[derive(Debug, Deserialize)]
pub struct Ask {
    url: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// The body, as base64.
    #[serde(default)]
    body: Option<String>,
}

static FLYING: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Default::default);
/// One request on its way, counted until it ends however it ends.
struct Flight(String);
impl Flight {
    fn take(kind: &str) -> Result<Self, String> {
        let mut flying = FLYING.lock().unwrap_or_else(|e| e.into_inner());
        let count = flying.entry(kind.into()).or_insert(0);
        if *count >= IN_FLIGHT {
            return Err("This widget has too many requests waiting.".into());
        }
        *count += 1;
        Ok(Flight(kind.into()))
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        let mut flying = FLYING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = flying.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                flying.remove(&self.0);
            }
        }
    }
}

/// A `fetch` from the widget. Redirects come back as they are, and the runtime asks again.
#[tauri::command]
pub async fn icue_fetch(id: String, viewer: String, ask: Ask) -> Result<Value, String> {
    let (kind, icue, keys) = widget_with_keys(&id, &viewer, None)?;
    let url = reach(&kind, &icue, &ask.url)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Use a WebSocket for that address.".into());
    }
    let method = if ask.method.is_empty() { "GET".into() } else { ask.method.to_ascii_uppercase() };
    if !["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].contains(&method.as_str()) {
        return Err("Unsupported method".into());
    }
    if ask.headers.len() > 40 || ask.body.as_ref().is_some_and(|b| b.len() > BODY_LIMIT * 4 / 3 + 4) {
        return Err("Requests are limited to 40 headers and 1 MiB.".into());
    }
    let body = ask.body.map(|b| STANDARD.decode(b).map_err(|_| "Unreadable request body")).transpose()?;
    let _flight = Flight::take(&kind)?;
    let filled = fill(&url, ask.headers, body, |name| key_of(&kind, keys, name))?;
    let sent = Url::parse(&filled.url).map_err(|_| "Invalid address")?;
    let reply = package_connector::exchange(&kind, None, &Auth::None, request(sent, &method, filled.headers, filled.body, filled.authorization)).await?;
    let headers: Map<String, Value> = reply.headers.into_iter()
        .map(|(name, value)| (name, Value::String(String::from_utf8_lossy(&mask(value.as_str().unwrap_or("").as_bytes(), &filled.secrets)).into_owned()))).collect();
    Ok(json!({"status": reply.status, "headers": headers, "body": STANDARD.encode(mask(&reply.body, &filled.secrets))}))
}

/// A `WebSocket` from the widget. Its events arrive on `channel`, as a `stream`'s do.
#[tauri::command]
pub async fn icue_socket(id: String, viewer: String, url: String, protocols: Vec<String>, channel: Channel<InvokeResponseBody>) -> Result<i64, String> {
    let (kind, icue, keys) = widget_with_keys(&id, &viewer, None)?;
    let mut url = reach(&kind, &icue, &url)?;
    let scheme = match url.scheme() { "https" | "wss" => "wss", _ => "ws" };
    let token = |p: &String| !p.is_empty() && p.len() <= 256 && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if protocols.len() > 8 || !protocols.iter().all(token) {
        return Err("Those WebSocket protocols aren’t valid.".into());
    }
    let header = (!protocols.is_empty()).then(|| ("Sec-WebSocket-Protocol".to_string(), protocols.join(", ")));
    let filled = fill(&url, header.into_iter().collect(), None, |name| key_of(&kind, keys, name))?;
    url = Url::parse(&filled.url).map_err(|_| "Invalid address")?;
    url.set_scheme(scheme).map_err(|_| "Invalid address")?;
    // Messages can carry a key too, so what comes back is masked of every key it has.
    let mut secrets = filled.secrets;
    if keys {
        secrets.extend(crate::vault::icue_all(&kind)?);
    }
    crate::package_stream::open_plain(&id, &viewer, url, filled.headers.into_iter().next(), secrets, channel)
}

#[tauri::command]
pub fn icue_socket_send(id: String, viewer: String, stream: i64, text: Option<String>, binary: Option<String>) -> Result<(), String> {
    let (kind, _, keys) = widget_with_keys(&id, &viewer, None)?;
    crate::package_stream::owns(&id, &viewer, stream)?;
    if text.as_ref().or(binary.as_ref()).is_some_and(|t| t.len() > BODY_LIMIT) {
        return Err("Messages are limited to 1 MiB.".into());
    }
    if let Some(data) = binary {
        return crate::websocket::send_binary(stream, STANDARD.decode(data).map_err(|_| "Unreadable message")?);
    }
    let text = text.unwrap_or_default();
    let blank = Url::parse("http://x.invalid/").unwrap();
    let filled = fill(&blank, Vec::new(), Some(text.into_bytes()), |name| key_of(&kind, keys, name))?;
    package_connector::socket_send_text(stream, &String::from_utf8_lossy(&filled.body.unwrap_or_default()))
}

/// Open a page in the browser. The bridge lets it through only after a tap in the widget.
/// Any web page, as in iCUE: the tap is the user's, and the browser is where it goes.
#[tauri::command]
pub fn icue_open_link(id: String, viewer: String, url: String) -> Result<(), String> {
    static LAST: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(Default::default);
    widget(&id, &viewer, Some(IcuePlugin::Links))?;
    let parsed = Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "https" | "http")).ok_or("Only web pages can be opened.")?;
    if url.len() > 2048 || !stand_ins(&url).is_empty() {
        return Err("That page can’t be opened.".into());
    }
    icue_origin(&parsed.origin().ascii_serialization())?;
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
        return Err("Wait a moment before opening another page.".into());
    }
    *last = Some(Instant::now());
    crate::open_link::open(parsed.as_str())
}

// --------------------------------------------------------------- storage ----

/// The widget's `localStorage`, shared by its placements as iCUE shares it.
#[tauri::command]
pub fn icue_storage(id: String, viewer: String) -> Result<BTreeMap<String, String>, String> {
    let (kind, _) = widget(&id, &viewer, None)?;
    let _disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    Ok(read_json(&data_file(&kind, "storage")?))
}

/// Change some keys: a value sets one, null removes it, and `clear` starts empty.
#[tauri::command]
pub fn icue_storage_write(id: String, viewer: String, changes: BTreeMap<String, Option<String>>, clear: bool) -> Result<(), String> {
    let (kind, _) = widget(&id, &viewer, None)?;
    let _disk = DISK.lock().unwrap_or_else(|e| e.into_inner());
    let file = data_file(&kind, "storage")?;
    let stored = if clear { BTreeMap::new() } else { read_json(&file) };
    write_json(&file, &stored_after(stored, changes)?)
}

fn stored_after(mut stored: BTreeMap<String, String>, changes: BTreeMap<String, Option<String>>) -> Result<BTreeMap<String, String>, String> {
    for (key, value) in changes {
        match value {
            Some(value) => { stored.insert(key, value); }
            None => { stored.remove(&key); }
        }
    }
    if stored.len() > 2000 || stored.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > STORAGE_LIMIT {
        return Err("This widget’s storage is full (4 MiB).".into());
    }
    Ok(stored)
}

// ----------------------------------------------------------------- files ----

/// Folders that hold keys or sign-ins, refused even inside an approved folder.
const PRIVATE: [&str; 14] = [".ssh", ".aws", ".gnupg", ".kube", ".docker", ".azure", "gcloud", "keychains", ".password-store",
    "credentials", "login data", "cookies", "dev.edgeworkbench.desktop", "wallets"];

fn macro_folder(name: &str) -> Option<PathBuf> {
    match name {
        "Home" => dirs::home_dir(),
        "Desktop" => dirs::desktop_dir(),
        "Documents" => dirs::document_dir(),
        "Downloads" => dirs::download_dir(),
        "Music" => dirs::audio_dir(),
        "Pictures" => dirs::picture_dir(),
        "Movies" => dirs::video_dir(),
        "Temp" => Some(std::env::temp_dir()),
        "AppData" => icue_data(),
        "Runtime" => if cfg!(target_os = "macos") { dirs::data_local_dir() } else { dirs::home_dir() },
        _ => None,
    }
}

/// A path as iCUE writes it, `<Documents>/x` or `{Documents}/x`, on this computer.
fn on_disk(path: &str, folder: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    let path = path.replace('\\', "/");
    if path.split('/').any(|p| p == ".." || p == ".") {
        return None;
    }
    let close = match path.chars().next()? { '<' => '>', '{' => '}', _ => return Some(PathBuf::from(path)).filter(|p| p.is_absolute()) };
    let (name, rest) = path[1..].split_once(close)?;
    let rest = rest.trim_start_matches('/');
    let base = folder(name)?;
    Some(if rest.is_empty() { base } else { base.join(rest) })
}

/// The real path of `asked`, when it is one of the approved paths or inside an approved
/// folder once every link is followed, and holds no keys.
fn approved(asked: &str, files: &[IcuePath], folder: &dyn Fn(&str) -> Option<PathBuf>) -> Result<PathBuf, String> {
    let refused = || "This widget may not read that file.".to_string();
    let real = on_disk(asked, folder).ok_or_else(refused)?.canonicalize().map_err(|_| "That file isn’t there.")?;
    let ok = files.iter().any(|f| on_disk(&f.path, folder).and_then(|p| p.canonicalize().ok()).is_some_and(|p| if f.folder { real.starts_with(&p) } else { real == p }));
    let private = real.components().any(|c| PRIVATE.contains(&c.as_os_str().to_string_lossy().to_lowercase().as_str()));
    if ok && !private { Ok(real) } else { Err(refused()) }
}

fn read_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > FILE_LIMIT {
        return None;
    }
    Some(String::from_utf8_lossy(&fs::read(path).ok()?).into_owned())
}

/// A file's text, or the text files directly inside a folder, for `watchPath` and `fetch`.
/// The runtime asks again every couple of seconds and works out what changed.
#[tauri::command]
pub async fn icue_read(id: String, viewer: String, path: String) -> Result<Value, String> {
    let (_, icue) = widget(&id, &viewer, None)?;
    tauri::async_runtime::spawn_blocking(move || {
        let real = approved(&path, &icue.files, &macro_folder)?;
        if !real.is_dir() {
            return Ok(json!({"path": real, "content": read_text(&real).ok_or("That file is too large to read (1 MiB).")?}));
        }
        let mut entries: Vec<_> = fs::read_dir(&real).map_err(|_| "That folder can’t be read.")?.flatten().map(|e| e.path()).collect();
        entries.sort();
        // Each file is checked on its own: one of them may be a link that leads out.
        let files: BTreeMap<String, String> = entries.iter().filter(|p| p.is_file())
            .filter_map(|p| Some((p, approved(&p.to_string_lossy(), &icue.files, &macro_folder).ok()?)))
            .take(FOLDER_FILES).filter_map(|(p, real)| Some((p.to_string_lossy().into_owned(), read_text(&real)?))).collect();
        Ok(json!({"path": real, "files": files}))
    }).await.map_err(|_| "That file can’t be read.")?
}

// ------------------------------------------------------ sensors and media ----

#[tauri::command]
pub async fn icue_sensors(id: String, viewer: String) -> Result<Vec<crate::icue_sensors::Sensor>, String> {
    widget(&id, &viewer, Some(IcuePlugin::Sensors))?;
    Ok(crate::icue_sensors::all().await)
}

#[tauri::command]
pub async fn icue_media(id: String, viewer: String) -> Result<crate::icue_media::Playing, String> {
    widget(&id, &viewer, Some(IcuePlugin::Media))?;
    crate::icue_media::now().await
}

/// Play or pause, next, previous. The bridge lets it through only after a tap.
#[tauri::command]
pub async fn icue_media_control(id: String, viewer: String, action: crate::icue_media::Action) -> Result<(), String> {
    widget(&id, &viewer, Some(IcuePlugin::Media))?;
    crate::icue_media::control(action).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF: &str = "dls_0123456789abcdef0123456789abcdef";
    const KEY: &str = "s3cr&t/ke\"y=1";
    fn find(name: &str) -> Result<Option<String>, String> {
        Ok((name == REF).then(|| KEY.to_string()))
    }
    fn site(raw: &str, access: &Access) -> Result<Url, Result<String, String>> {
        check_site(raw, &["https://api.example.com".into(), "http://localhost:8765".into()], access)
    }

    #[test]
    fn only_approved_sites_are_reached_and_others_are_named_to_ask_about() {
        let none = Access::default();
        for ok in ["https://api.example.com/v1?x=1", "wss://api.example.com/live", "http://127.0.0.1:8765/x", "ws://localhost:8765"] {
            assert!(site(ok, &none).is_ok(), "{ok}");
        }
        for (url, origin) in [("https://evil.example.com/", "https://evil.example.com"), ("http://api.example.com/", "http://api.example.com"),
            ("https://api.example.com:8443/", "https://api.example.com:8443"), ("http://localhost:9999/", "http://localhost:9999"), ("wss://other.example/", "https://other.example")] {
            assert_eq!(site(url, &none), Err(Ok(origin.to_string())), "{url}");
        }
        for never in ["https://user:pw@api.example.com/", "file:///etc/passwd", "ftp://api.example.com/", "http://tauri.localhost/", "https://ipc.localhost/x", "not a url"] {
            assert!(matches!(site(never, &none), Err(Err(_))), "{never} is refused, never asked about");
        }
    }

    #[test]
    fn an_answer_moves_a_site_and_a_block_wins_over_the_install_sheet() {
        let declared = ["https://api.example.com".to_string()];
        let mut access = Access { asked: ["https://b.example".to_string()].into(), ..Default::default() };
        answer(&mut access, &declared, "https://b.example".into(), true);
        assert!(access.asked.is_empty() && access.allowed.contains("https://b.example"));
        assert!(site("https://b.example/x", &access).is_ok());
        answer(&mut access, &declared, "https://api.example.com".into(), false);
        assert!(site("https://api.example.com/", &access).is_err());
        answer(&mut access, &declared, "https://api.example.com".into(), true);
        assert!(site("https://api.example.com/", &access).is_ok() && access.blocked.is_empty());
    }

    #[test]
    fn a_key_takes_its_stand_ins_place_in_the_form_each_part_needs() {
        let url = Url::parse(&format!("https://api.example.com/v1/{REF}/x?key={REF}&y=1")).unwrap();
        let headers = vec![("authorization".to_string(), format!("Bearer {REF}")), ("X-Api-Key".to_string(), REF.to_string()), ("Content-Type".to_string(), "application/json".to_string())];
        let filled = fill(&url, headers, Some(format!("{{\"k\":\"{REF}\"}}").into_bytes()), find).unwrap();
        assert_eq!(filled.url, "https://api.example.com/v1/s3cr%26t%2Fke%22y%3D1/x?key=s3cr%26t%2Fke%22y%3D1&y=1", "it can't add a parameter or a step");
        assert_eq!(filled.authorization.as_deref(), Some(format!("Bearer {KEY}").as_str()));
        assert!(filled.headers.contains(&("X-Api-Key".into(), KEY.into())));
        let body: Value = serde_json::from_slice(&filled.body.unwrap()).unwrap();
        assert_eq!(body["k"], KEY, "still valid JSON");
    }

    #[test]
    fn a_key_inside_basic_auth_is_found_and_its_encoded_form_masked() {
        let url = Url::parse("https://api.example.com/").unwrap();
        let filled = fill(&url, vec![("Authorization".into(), format!("Basic {}", STANDARD.encode(format!("me:{REF}"))))], None, find).unwrap();
        let packed = STANDARD.encode(format!("me:{KEY}"));
        assert_eq!(filled.authorization.unwrap(), format!("Basic {packed}"));
        let echo = format!("you sent Basic {packed} and {KEY} and {} and {}", encoded(KEY), in_json(KEY));
        let seen = String::from_utf8(mask(echo.as_bytes(), &filled.secrets)).unwrap();
        for form in [packed.as_str(), KEY, &encoded(KEY), &in_json(KEY)] {
            assert!(!seen.contains(form), "{form} in {seen}");
        }
    }

    #[test]
    fn a_key_never_becomes_part_of_a_host_and_another_widgets_stand_in_stays_one() {
        let url = Url::parse(&format!("https://{}.example.com/", REF.replace('_', "-"))).unwrap();
        assert!(fill(&url, vec![], None, find).is_ok(), "not a stand-in");
        let url = Url::parse(&format!("https://{REF}.example.com/")).unwrap();
        assert!(fill(&url, vec![], None, |_| Ok(Some("abcdef".into()))).is_err());
        let other = REF.replace('0', "f");
        let url = Url::parse(&format!("https://api.example.com/?k={other}")).unwrap();
        let filled = fill(&url, vec![], None, find).unwrap();
        assert!(filled.url.contains(&other) && filled.secrets.is_empty());
        assert!(fill(&url, vec![("X".into(), "a\r\nHost: b".into())], None, find).is_err());
    }

    #[test]
    fn files_stay_inside_what_was_approved() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        for (name, text) in [("docs/app/a.txt", "a"), ("docs/app/.ssh/id", "key"), ("docs/other.txt", "o"), ("secret.txt", "s")] {
            let path = base.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let folder = |name: &str| (name == "Documents").then(|| base.join("docs"));
        let files = [IcuePath { path: "<Documents>/app".into(), folder: true }, IcuePath { path: "<Documents>/other.txt".into(), folder: false }];
        let check = |path: &str| approved(path, &files, &folder);
        assert!(check("{Documents}/app/a.txt").is_ok() && check("<Documents>/app").is_ok() && check("{Documents}/other.txt").is_ok());
        assert!(check(&base.join("docs/app/a.txt").to_string_lossy()).is_ok(), "or by its full path");
        for bad in ["{Documents}", "{Documents}/app/../../secret.txt", "{Documents}/app/.ssh/id", "{Home}/x", "relative.txt", "{Documents}/missing"] {
            assert!(check(bad).is_err(), "{bad}");
        }
        assert!(check(&base.join("secret.txt").to_string_lossy()).is_err());
        if crate::test_links::link(&base.join("secret.txt"), &base.join("docs/app/out.txt")) {
            assert!(check("{Documents}/app/out.txt").is_err(), "a link out of the folder");
        }
    }

    #[test]
    fn storage_changes_merge_and_stop_at_the_limit() {
        let stored = stored_after([("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())].into(), [("a".to_string(), None), ("c".to_string(), Some("3".to_string()))].into()).unwrap();
        assert_eq!(stored.keys().collect::<Vec<_>>(), ["b", "c"]);
        assert!(stored_after(BTreeMap::new(), [("x".to_string(), Some("y".repeat(STORAGE_LIMIT)))].into()).is_err());
    }

    #[test]
    fn a_widget_has_at_most_eight_requests_on_their_way() {
        let held: Vec<_> = (0..IN_FLIGHT).map(|_| Flight::take("plugin.icue.test-flight").unwrap()).collect();
        assert!(Flight::take("plugin.icue.test-flight").is_err());
        assert!(Flight::take("plugin.icue.test-other").is_ok());
        drop(held);
        assert!(Flight::take("plugin.icue.test-flight").is_ok());
    }

    /// A server that answers one request with what it was sent.
    fn echo() -> String {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut heard = vec![0; 8192];
            let n = stream.read(&mut heard).unwrap();
            let body = &heard[..n];
            write!(stream, "HTTP/1.1 200 OK\r\nX-Echo: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", KEY.replace('"', ""), body.len()).unwrap();
            stream.write_all(body).unwrap();
        });
        address
    }

    #[test]
    fn its_own_authorization_is_sent_and_framing_headers_are_not() {
        let url = Url::parse(&format!("{}/x", echo())).unwrap();
        let filled = fill(&url, vec![("Authorization".into(), format!("Bearer {REF}")), ("Host".into(), "evil".into()), ("Cookie".into(), "a=b".into()), ("Accept-Encoding".into(), "gzip".into())], None, find).unwrap();
        let reply = tauri::async_runtime::block_on(package_connector::exchange("plugin.icue.t", None, &Auth::None, request(url, "GET", filled.headers, None, filled.authorization))).unwrap();
        let heard = String::from_utf8(reply.body.clone()).unwrap().to_lowercase();
        assert!(heard.contains(&format!("authorization: bearer {KEY}")), "{heard}");
        assert!(!heard.contains("evil") && !heard.contains("cookie") && !heard.contains("gzip"), "{heard}");
        assert!(!String::from_utf8(mask(&reply.body, &filled.secrets)).unwrap().contains(KEY), "an echoed key comes back masked");
    }

    #[test]
    fn importing_reaches_only_public_sites_and_says_what_it_missed() {
        let ok = |raw: &str| public_site(&Url::parse(raw).unwrap());
        assert!(ok("https://fonts.googleapis.com/css2?x=1") && ok("https://cdn.example.org/a.js"));
        for bad in ["http://cdn.example.org/", "https://localhost/", "https://127.0.0.1/", "https://192.168.1.1/x", "https://[::1]/", "https://nas.local/", "https://router/", "https://a.example.org:8443/", "https://nas.home.arpa./"] {
            assert!(!ok(bad), "{bad}");
        }
        let mut source = convert::Source::default();
        source.add("manifest.json", br#"{"id":"a.b","name":"A"}"#.to_vec(), &mut 0).unwrap();
        source.add("index.html", b"<html><head><script src='https://192.168.1.1/x.js'></script></head><body></body></html>".to_vec(), &mut 0).unwrap();
        let files = tauri::async_runtime::block_on(build(source)).unwrap();
        let raw: Value = serde_json::from_slice(&files["widget.json"]).unwrap();
        assert!(raw["icue"]["gaps"].to_string().contains("192.168.1.1"), "{raw}");
        dashledge_package_core::archive::check(&raw, &files).unwrap();
    }

    #[test]
    fn widgets_in_icue_are_found_by_folder() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["a/widget", "b"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
            fs::write(root.path().join(dir).join("manifest.json"), r#"{"id":"x","name":"X"}"#).unwrap();
            fs::write(root.path().join(dir).join("index.html"), "<p>").unwrap();
        }
        let found = find_widgets(root.path());
        assert_eq!(found.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["a/widget", "b"]);
        let source = read_folder(&found[1].1).unwrap();
        assert_eq!(tauri::async_runtime::block_on(build(source)).unwrap().contains_key("widget.json"), true);
    }
}
