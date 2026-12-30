//! This computer's sensors for imported iCUE widgets, in the terms iCUE's Sensors plugin uses.
//!
//! Three sources, each read only when a widget with the plugin asks, at most once a second:
//! - what Dashledge already reads for its own tiles: CPU, GPU and memory load, and a
//!   laptop's battery; on Linux and the Mac also the system's own temperatures;
//! - NVIDIA's driver library (NVML), where a card's driver installed it;
//! - LibreHardwareMonitor's web server on this computer, when the user runs it. Windows gives
//!   ordinary programs no CPU temperature, fan or voltage readings; that app has them.
//!
//! Sensor names never include a volume, host or user name.
use serde::Serialize;
use serde_json::Value;
use std::{
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Sensor {
    /// Letters, digits, `.`, `_`, `:`, `/` and `-`, so a setting can hold it.
    pub id: String,
    pub name: String,
    pub device: String,
    /// iCUE's type: `temperature`, `load`, `fan`, `pump`, `voltage`, `power`, `current` or
    /// `battery-charge`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// iCUE's kind: `package`, `core` or `default`.
    pub part: &'static str,
    pub units: &'static str,
    pub value: f64,
}

const FRESH: Duration = Duration::from_millis(950);
/// How long to leave LibreHardwareMonitor alone after it didn't answer: on Windows a
/// refused connection to this computer takes a couple of seconds to fail.
const ABSENT: Duration = Duration::from_secs(30);
const MONITOR: &str = "http://127.0.0.1:8085/data.json";
const MAX: usize = 400;

pub async fn all() -> Vec<Sensor> {
    static LAST: LazyLock<tokio::sync::Mutex<Option<(Instant, Vec<Sensor>)>>> = LazyLock::new(Default::default);
    let mut last = LAST.lock().await;
    if let Some((_, list)) = last.as_ref().filter(|(at, _)| at.elapsed() < FRESH) {
        return list.clone();
    }
    let mut list = monitor().await;
    let own = tauri::async_runtime::spawn_blocking(|| {
        let mut own = from_metrics(&crate::instruments::read_metrics());
        own.extend(system());
        own.extend(nvidia::read());
        own
    }).await.unwrap_or_default();
    // Its own readings of the same part come first, as the more detailed ones.
    for sensor in own {
        let covered = list.iter().any(|s| s.kind == sensor.kind && s.part == sensor.part && family(&s.device) == family(&sensor.device) && sensor.part == "package");
        if !covered {
            list.push(sensor);
        }
    }
    order(&mut list);
    list.truncate(MAX);
    *last = Some((Instant::now(), list.clone()));
    list
}

/// `cpu`, `gpu` or neither, from a device's name.
fn family(device: &str) -> &'static str {
    let name = device.to_ascii_lowercase();
    if ["geforce", "radeon", "rtx", "gtx", "gpu", "nvidia", "arc a", "arc b"].iter().any(|w| name.contains(w)) { "gpu" }
    else if ["ryzen", "core i", "core(tm)", "core ultra", "cpu", "xeon", "threadripper", "epyc", "apple m", "intel", "amd"].iter().any(|w| name.contains(w)) { "cpu" }
    else { "" }
}

/// iCUE hands a widget the first sensor of a type as its default: the CPU's, then the GPU's,
/// and a whole chip's before a core's.
fn order(list: &mut [Sensor]) {
    list.sort_by_key(|s| {
        let device = match family(&s.device) { "cpu" => 0, "gpu" => 1, _ => 2 };
        (device, match s.part { "package" => 0, "default" => 1, _ => 2 })
    });
}

/// An ID from a name: anything a setting can't hold becomes `-`.
fn slug(text: &str) -> String {
    let clean: String = text.chars().map(|c| if c.is_ascii_alphanumeric() || "._/".contains(c) { c.to_ascii_lowercase() } else { '-' }).collect();
    clean.trim_matches(['-', '/']).chars().take(110).collect()
}

fn from_metrics(raw: &Value) -> Vec<Sensor> {
    let cpu = raw["model"].as_str().filter(|m| !m.trim().is_empty()).unwrap_or("CPU").trim().to_string();
    let gpu = raw["extra"]["gpuName"].as_str().unwrap_or("GPU").to_string();
    // A chip with both would make its GPU look like a CPU: say which part it is.
    let gpu = if family(&gpu) == "gpu" { gpu } else { format!("{gpu} GPU") };
    let load = |id: String, name: String, device: &str, part, value: f64| Sensor { id, name, device: device.into(), kind: "load", part, units: "%", value };
    let mut out = Vec::new();
    if let Some(v) = raw["cpu"].as_f64() {
        out.push(load("cpu/load".into(), "CPU Load".into(), &cpu, "package", v));
    }
    for (i, v) in raw["perCore"].as_array().into_iter().flatten().filter_map(Value::as_f64).take(128).enumerate() {
        out.push(load(format!("cpu/load/{}", i + 1), format!("CPU Core #{} Load", i + 1), &cpu, "core", v));
    }
    if let Some(v) = raw["gpu"].as_f64() {
        out.push(load("gpu/load".into(), "GPU Load".into(), &gpu, "package", v));
    }
    if let Some((used, total)) = raw["memory"].as_f64().zip(raw["capacity"].as_f64()).filter(|(_, t)| *t > 0.0) {
        out.push(load("memory/load".into(), "Memory Load".into(), "Memory", "default", 100.0 * used / total));
    }
    if let Some(v) = raw["extra"]["battery"].as_f64() {
        out.push(Sensor { id: "battery/charge".into(), name: "Battery".into(), device: "Battery".into(), kind: "battery-charge", part: "default", units: "%", value: v });
    }
    out
}

/// Temperatures the system itself lists: Linux's hwmon and the Mac's sensors. Windows lists
/// only a board zone, and only to an administrator.
#[cfg(unix)]
fn system() -> Vec<Sensor> {
    use sysinfo::{ComponentExt, System, SystemExt};
    static SYSTEM: LazyLock<Mutex<Option<System>>> = LazyLock::new(Default::default);
    let mut held = SYSTEM.lock().unwrap_or_else(|e| e.into_inner());
    let sys = held.get_or_insert_with(|| {
        let mut sys = System::new();
        sys.refresh_components_list();
        sys
    });
    sys.refresh_components();
    components(sys.components().iter().map(|c| (c.label().to_string(), f64::from(c.temperature()))))
}
#[cfg(not(unix))]
fn system() -> Vec<Sensor> {
    Vec::new()
}

#[cfg_attr(not(unix), allow(dead_code))]
fn components(list: impl Iterator<Item = (String, f64)>) -> Vec<Sensor> {
    let mut out: Vec<Sensor> = Vec::new();
    let mut dies = Vec::new();
    for (label, value) in list.filter(|(_, v)| v.is_finite() && *v > 0.0 && *v < 150.0) {
        let name = label.to_ascii_lowercase();
        // Apple silicon lists a dozen unnamed die sensors: one reading, the hottest, stands for them.
        if name.starts_with("pmu tdie") || name.starts_with("pacc") || name.starts_with("eacc") {
            dies.push(value);
            continue;
        }
        if name.starts_with("pmu") {
            continue;
        }
        let cpu = ["coretemp", "k10temp", "zenpower", "cpu", "package id", "tctl"].iter().any(|w| name.contains(w));
        let gpu = ["amdgpu", "nouveau", "radeon", "gpu"].iter().any(|w| name.contains(w));
        let whole = ["package", "tctl", "tdie", "edge"].iter().any(|w| name.contains(w));
        let id = format!("temperature/{}", slug(&label));
        if out.iter().any(|s| s.id == id) {
            continue;
        }
        out.push(Sensor { id, device: if cpu { "CPU".into() } else if gpu { "GPU".into() } else { "System".into() }, name: label, kind: "temperature",
            part: if whole { "package" } else if cpu { "core" } else { "default" }, units: "°C", value });
    }
    if let Some(hottest) = dies.into_iter().reduce(f64::max) {
        out.push(Sensor { id: "cpu/temperature".into(), name: "CPU Temperature".into(), device: "CPU".into(), kind: "temperature", part: "package", units: "°C", value: hottest });
    }
    out
}

/// LibreHardwareMonitor's readings, or none. A fixed address on this computer; nothing a
/// widget says changes it.
async fn monitor() -> Vec<Sensor> {
    static AWAY: Mutex<Option<Instant>> = Mutex::new(None);
    if AWAY.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|at| at.elapsed() < ABSENT) {
        return Vec::new();
    }
    let read = async {
        let mut reply = crate::connections::plain_client().get(MONITOR).timeout(Duration::from_secs(3)).send().await.ok()?;
        let mut body = Vec::new();
        while let Some(piece) = reply.chunk().await.ok()? {
            body.extend_from_slice(&piece);
            if body.len() > 4 * 1024 * 1024 {
                return None;
            }
        }
        serde_json::from_slice::<Value>(&body).ok()
    };
    match read.await {
        Some(tree) => from_monitor(&tree),
        None => {
            *AWAY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            Vec::new()
        }
    }
}

/// Its tree is computer → hardware → group ("Temperatures") → reading ("45.0 °C").
fn from_monitor(tree: &Value) -> Vec<Sensor> {
    fn walk(node: &Value, above: &[&str], out: &mut Vec<Sensor>) {
        let text = node["Text"].as_str().unwrap_or("");
        let children = node["Children"].as_array().map(Vec::as_slice).unwrap_or_default();
        if !children.is_empty() {
            let mut path = above.to_vec();
            path.push(text);
            if path.len() < 12 {
                children.iter().for_each(|c| walk(c, &path, out));
            }
            return;
        }
        let Some((value, unit)) = node["Value"].as_str().and_then(|v| v.trim().rsplit_once([' ', '\u{a0}'])) else { return };
        // Written the way the user's Windows writes numbers: `45,0`.
        let Ok(value) = value.replace(',', ".").parse::<f64>() else { return };
        let [.., device, group] = above else { return };
        let name = text.to_ascii_lowercase();
        let (kind, units) = match unit {
            "°C" => ("temperature", "°C"),
            "°F" => ("temperature", "°F"),
            "RPM" if name.contains("pump") => ("pump", "RPM"),
            "RPM" => ("fan", "RPM"),
            "V" => ("voltage", "V"),
            "W" => ("power", "W"),
            "A" => ("current", "A"),
            "%" if group.starts_with("Load") => ("load", "%"),
            _ => return,
        };
        let whole = ["package", "tctl", "cpu total", "gpu core", "average"].iter().any(|w| name.contains(w));
        let part = if whole { "package" } else if name.contains("core") { "core" } else { "default" };
        let id = node["SensorId"].as_str().map(slug).filter(|s| !s.is_empty()).unwrap_or_else(|| slug(&format!("{device}/{group}/{text}")));
        let id = format!("lhm/{id}");
        if out.len() < MAX && !out.iter().any(|s| s.id == id) {
            out.push(Sensor { id, name: text.chars().take(64).collect(), device: device.chars().take(64).collect(), kind, part, units, value });
        }
    }
    let mut out = Vec::new();
    // The root's own name is this computer's, and stays out of every reading.
    for hardware in tree["Children"].as_array().into_iter().flatten().flat_map(|c| c["Children"].as_array().into_iter().flatten()) {
        walk(hardware, &[], &mut out);
    }
    out
}

/// NVIDIA cards, through the driver's own library. Loaded from where the driver puts it,
/// never by name from a folder a program could write to.
#[cfg(not(target_os = "macos"))]
mod nvidia {
    use super::Sensor;
    use libloading::{Library, Symbol};
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
    use std::sync::LazyLock;

    #[repr(C)]
    #[derive(Default)]
    struct Use { gpu: c_uint, memory: c_uint }
    #[repr(C)]
    #[derive(Default)]
    struct Memory { total: u64, free: u64, used: u64 }

    /// Started once and kept: starting NVML takes longer than all its readings.
    static LIBRARY: LazyLock<Option<Library>> = LazyLock::new(|| {
        #[cfg(windows)]
        let paths = [std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32").join("nvml.dll")];
        #[cfg(not(windows))]
        let paths = ["/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1", "/usr/lib64/libnvidia-ml.so.1", "/usr/lib/libnvidia-ml.so.1", "/usr/lib/aarch64-linux-gnu/libnvidia-ml.so.1"].map(std::path::PathBuf::from);
        let path = paths.into_iter().find(|p| p.is_file())?;
        unsafe {
            let library = Library::new(path).ok()?;
            let init: Symbol<unsafe extern "C" fn() -> c_int> = library.get(b"nvmlInit_v2\0").ok()?;
            (init() == 0).then_some(())?;
            Some(library)
        }
    });

    type Device = *mut c_void;

    pub fn read() -> Vec<Sensor> {
        LIBRARY.as_ref().map(|library| unsafe { cards(library) }).unwrap_or_default().unwrap_or_default()
    }

    unsafe fn cards(library: &Library) -> Option<Vec<Sensor>> {
        let count_of: Symbol<unsafe extern "C" fn(*mut c_uint) -> c_int> = library.get(b"nvmlDeviceGetCount_v2\0").ok()?;
        let handle_of: Symbol<unsafe extern "C" fn(c_uint, *mut Device) -> c_int> = library.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
        let name_of: Symbol<unsafe extern "C" fn(Device, *mut c_char, c_uint) -> c_int> = library.get(b"nvmlDeviceGetName\0").ok()?;
        let temperature_of: Symbol<unsafe extern "C" fn(Device, c_int, *mut c_uint) -> c_int> = library.get(b"nvmlDeviceGetTemperature\0").ok()?;
        let use_of: Symbol<unsafe extern "C" fn(Device, *mut Use) -> c_int> = library.get(b"nvmlDeviceGetUtilizationRates\0").ok()?;
        let memory_of: Symbol<unsafe extern "C" fn(Device, *mut Memory) -> c_int> = library.get(b"nvmlDeviceGetMemoryInfo\0").ok()?;
        let fan_of: Symbol<unsafe extern "C" fn(Device, *mut c_uint) -> c_int> = library.get(b"nvmlDeviceGetFanSpeed\0").ok()?;
        let power_of: Symbol<unsafe extern "C" fn(Device, *mut c_uint) -> c_int> = library.get(b"nvmlDeviceGetPowerUsage\0").ok()?;
        let mut count = 0;
        (count_of(&mut count) == 0).then_some(())?;
        let mut out = Vec::new();
        for index in 0..count.min(8) {
            let mut device: Device = std::ptr::null_mut();
            if handle_of(index, &mut device) != 0 {
                continue;
            }
            let mut name = [0 as c_char; 96];
            let named = name_of(device, name.as_mut_ptr(), name.len() as c_uint) == 0;
            name[95] = 0;
            let card = if named { CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned() } else { "NVIDIA GPU".into() };
            let mut add = |what: &str, label: &str, kind, part, units, value: f64| out.push(Sensor {
                id: format!("nvidia/{index}/{what}"), name: label.into(), device: card.clone(), kind, part, units, value });
            let mut n = 0;
            if temperature_of(device, 0, &mut n) == 0 {
                add("temperature", "GPU Temperature", "temperature", "package", "°C", n.into());
            }
            let mut busy = Use::default();
            if use_of(device, &mut busy) == 0 {
                add("load", "GPU Load", "load", "package", "%", busy.gpu.into());
            }
            let mut memory = Memory::default();
            if memory_of(device, &mut memory) == 0 && memory.total > 0 {
                add("memory", "GPU Memory Load", "load", "default", "%", 100.0 * memory.used as f64 / memory.total as f64);
            }
            if fan_of(device, &mut n) == 0 {
                add("fan", "GPU Fan", "fan", "default", "%", n.into());
            }
            if power_of(device, &mut n) == 0 {
                add("power", "GPU Power", "power", "package", "W", f64::from(n) / 1000.0);
            }
        }
        Some(out)
    }
}
#[cfg(target_os = "macos")]
mod nvidia {
    pub fn read() -> Vec<super::Sensor> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_cpu_comes_first_and_no_private_name_is_in_a_reading() {
        let list = from_metrics(&json!({"model": "Apple M4 Max", "cpu": 12.5, "perCore": [10.0, 15.0], "gpu": 40.0, "memory": 8.0, "capacity": 32.0,
            "host": "davids-mac", "disks": [{"name": "Tax 2026"}], "extra": {"gpuName": "Apple M4 Max", "battery": 80.0}}));
        let mut sorted = list.clone();
        sorted.reverse();
        order(&mut sorted);
        assert_eq!(sorted[0].id, "cpu/load");
        assert_eq!(list.iter().find(|s| s.id == "gpu/load").map(|s| family(&s.device)), Some("gpu"));
        assert_eq!(list.iter().find(|s| s.id == "memory/load").unwrap().value, 25.0);
        let text = serde_json::to_string(&list).unwrap();
        assert!(!text.contains("davids-mac") && !text.contains("Tax"), "{text}");
    }

    #[test]
    fn librehardwaremonitors_tree_becomes_sensors() {
        let reading = |text: &str, value: &str, id: Option<&str>| {
            let mut node = json!({"Text": text, "Value": value, "Children": []});
            if let Some(id) = id { node["SensorId"] = json!(id) }
            node
        };
        let tree = json!({"Text": "Sensor", "Children": [{"Text": "MY-DESKTOP", "Children": [
            {"Text": "NVIDIA GeForce RTX 4080", "Children": [{"Text": "Temperatures", "Children": [reading("GPU Core", "51.0 °C", None)]}]},
            {"Text": "Board", "Children": [{"Text": "Nuvoton", "Children": [{"Text": "Fans", "Children": [reading("Pump Fan", "2410 RPM", None), reading("Fan #1", "900 RPM", None)]}]}]},
            {"Text": "AMD Ryzen 7 7800X3D", "Children": [
                {"Text": "Temperatures", "Children": [reading("Core (Tctl/Tdie)", "45,5 °C", Some("/amdcpu/0/temperature/2"))]},
                {"Text": "Load", "Children": [reading("CPU Total", "7.1 %", Some("/amdcpu/0/load/0"))]},
                {"Text": "Clocks", "Children": [reading("Core #1", "4800.0 MHz", None)]}]}]}]});
        let mut list = from_monitor(&tree);
        order(&mut list);
        let cpu = list.iter().find(|s| s.kind == "temperature").unwrap();
        assert_eq!((cpu.id.as_str(), cpu.value, cpu.part), ("lhm/amdcpu/0/temperature/2", 45.5, "package"), "the CPU's is the default temperature");
        assert_eq!(list.iter().find(|s| s.name == "Pump Fan").unwrap().kind, "pump");
        assert_eq!(list.len(), 5, "clocks aren't one of iCUE's types");
        assert!(!serde_json::to_string(&list).unwrap().contains("MY-DESKTOP"));
        for s in &list {
            assert!(dashledge_package_core::manifest::choice_value(&s.id), "{}", s.id);
        }
        for odd in [json!(null), json!([]), json!({"Children": [{"Children": [{"Text": "x", "Children": [{"Text": "y", "Value": "5"}]}]}]})] {
            assert!(from_monitor(&odd).is_empty());
        }
    }

    #[test]
    fn a_macs_many_die_sensors_are_one_reading() {
        let list = components([("PMU tdie1".to_string(), 50.0), ("PMU tdie2".to_string(), 61.0), ("PMU tcal".to_string(), 52.0), ("NAND CH0 temp".to_string(), 33.0), ("bad".to_string(), f64::NAN)].into_iter());
        assert_eq!(list.iter().map(|s| (s.name.as_str(), s.value)).collect::<Vec<_>>(), [("NAND CH0 temp", 33.0), ("CPU Temperature", 61.0)]);
        let linux = components([("coretemp Package id 0".to_string(), 48.0), ("coretemp Core 0".to_string(), 46.0)].into_iter());
        assert_eq!(linux.iter().map(|s| s.part).collect::<Vec<_>>(), ["package", "core"]);
    }

    /// `cargo test --lib icue_sensors::tests::this_computer -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn this_computer() {
        for s in tauri::async_runtime::block_on(all()) {
            println!("{:<34} {:<12} {:<8} {:>8.1} {}  ({})", s.name, s.kind, s.part, s.value, s.units, s.device);
        }
    }
}
