//! CPU, GPU and memory readings for macOS (Apple silicon) and Linux, without root.

use std::process::Command;
use std::time::Duration;

/// Percentages and degrees Celsius; None where a reading is unavailable.
#[derive(Default)]
struct Readings {
    gpu: Option<f64>,
    memory: Option<f64>,
    cpu_temperature: Option<f64>,
    gpu_temperature: Option<f64>,
}

fn run(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program).args(arguments).output();
    output.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

fn average(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

/// Takes half a second: CPU usage is the difference between two readings.
pub fn report() -> String {
    let before = system::cpu_ticks();
    let started = std::time::Instant::now();
    let readings = system::read();
    std::thread::sleep(Duration::from_millis(500).saturating_sub(started.elapsed()));
    let cpu = before.zip(system::cpu_ticks()).and_then(|((total, idle), (total_after, idle_after))| {
        let elapsed = total_after.wrapping_sub(total) as f64;
        (elapsed > 0.0).then(|| 100.0 * (1.0 - idle_after.wrapping_sub(idle) as f64 / elapsed))
    });
    let show = |value: Option<f64>, unit: &str| value.map_or("unavailable".into(), |v| format!("{v:.0}{unit}"));
    [
        format!("CPU usage: {}", show(cpu, "%")),
        format!("GPU usage: {}", show(readings.gpu, "%")),
        format!("Memory usage: {}", show(readings.memory, "%")),
        format!("CPU temperature: {}", show(readings.cpu_temperature, " °C")),
        format!("GPU temperature: {}", show(readings.gpu_temperature, " °C")),
    ]
    .join("\n")
}

#[cfg(target_os = "macos")]
mod system {
    use super::{Readings, average, run};
    use regex::Regex;
    use std::ffi::{c_char, c_int, c_uint, c_void};
    use std::sync::Mutex;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *const c_void;
        fn IOServiceGetMatchingService(port: c_uint, matching: *const c_void) -> c_uint;
        fn IOServiceOpen(service: c_uint, task: c_uint, kind: c_uint, connection: *mut c_uint) -> c_int;
        fn IOObjectRelease(object: c_uint) -> c_int;
        fn IOConnectCallStructMethod(
            connection: c_uint, selector: c_uint, input: *const c_void, input_size: usize,
            output: *mut c_void, output_size: *mut usize,
        ) -> c_int;
    }

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn mach_host_self() -> c_uint;
        fn host_statistics(host: c_uint, flavor: c_int, info: *mut c_uint, count: *mut c_uint) -> c_int;
    }

    /// The structure the SMC driver takes and returns.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Message {
        key: u32,
        version: [u8; 6],
        power_limits: [u32; 4],
        size: u32,
        kind: u32,
        attributes: u8,
        padding: [u8; 3],
        result: u8,
        status: u8,
        command: u8,
        index: u32,
        bytes: [u8; 32],
    }
    const _: () = assert!(size_of::<Message>() == 80);

    /// Reads temperature sensors, as Activity-Monitor-style tools do.
    struct Smc {
        connection: c_uint,
        cpu: Vec<u32>,
        gpu: Vec<u32>,
    }

    static SMC: Mutex<Option<Smc>> = Mutex::new(None);

    impl Smc {
        fn open() -> Option<Self> {
            let mut connection = 0;
            // SAFETY: documented IOKit calls; the service is released exactly once.
            let opened = unsafe {
                let service = IOServiceGetMatchingService(0, IOServiceMatching(c"AppleSMC".as_ptr()));
                if service == 0 {
                    return None;
                }
                let code = IOServiceOpen(service, mach_task_self_, 0, &mut connection);
                IOObjectRelease(service);
                code == 0
            };
            let mut smc = opened.then_some(Self { connection, cpu: vec![], gpu: vec![] })?;
            let count = smc.call(Message { command: 5, key: u32::from_be_bytes(*b"#KEY"), size: 4, ..Default::default() })?;
            for index in 0..u32::from_be_bytes(count.bytes[..4].try_into().ok()?) {
                let Some(entry) = smc.call(Message { command: 8, index, ..Default::default() }) else { continue };
                // Tp and Te are CPU cores, Tg is the GPU.
                let is_cpu = match &entry.key.to_be_bytes()[..2] {
                    b"Tp" | b"Te" => true,
                    b"Tg" => false,
                    _ => continue,
                };
                let info = smc.call(Message { command: 9, key: entry.key, ..Default::default() });
                if info.is_some_and(|i| i.size == 4 && i.kind == u32::from_be_bytes(*b"flt ")) {
                    if is_cpu { smc.cpu.push(entry.key) } else { smc.gpu.push(entry.key) }
                }
            }
            Some(smc)
        }

        fn call(&self, request: Message) -> Option<Message> {
            let mut reply = Message::default();
            let mut size = size_of::<Message>();
            // SAFETY: both structures are 80 bytes, as the driver expects.
            let code = unsafe {
                IOConnectCallStructMethod(self.connection, 2, (&raw const request).cast(), size, (&raw mut reply).cast(), &mut size)
            };
            (code == 0 && reply.result == 0).then_some(reply)
        }

        fn temperature(&self, sensors: &[u32]) -> Option<f64> {
            let values: Vec<f64> = sensors.iter()
                .filter_map(|key| self.call(Message { command: 5, key: *key, size: 4, ..Default::default() }))
                .map(|reply| f64::from(f32::from_le_bytes([reply.bytes[0], reply.bytes[1], reply.bytes[2], reply.bytes[3]])))
                .filter(|value| (10.0..130.0).contains(value)) // sleeping cores report 0
                .collect();
            average(&values)
        }
    }

    pub fn cpu_ticks() -> Option<(u32, u32)> {
        let (mut ticks, mut count) = ([0; 4], 4); // user, system, idle, nice
        // SAFETY: HOST_CPU_LOAD_INFO (3) fills four integers.
        let code = unsafe { host_statistics(mach_host_self(), 3, ticks.as_mut_ptr(), &mut count) };
        (code == 0).then(|| (ticks.iter().fold(0u32, |sum, t| sum.wrapping_add(*t)), ticks[2]))
    }

    /// Used memory as Activity Monitor counts it: app, wired and compressed.
    fn memory() -> Option<f64> {
        let text = run("/usr/bin/vm_stat", &[]);
        let number = |pattern: &str| -> Option<f64> { Regex::new(pattern).ok()?.captures(&text)?[1].parse().ok() };
        let pages = |name: &str| number(&format!(r#""?{name}"?:\s+(\d+)\."#)).unwrap_or(0.0);
        let used = pages("Anonymous pages") - pages("Pages purgeable") + pages("Pages wired down") + pages("Pages occupied by compressor");
        let total: f64 = run("/usr/sbin/sysctl", &["-n", "hw.memsize"]).trim().parse().ok()?;
        Some(100.0 * used * number(r"page size of (\d+)")? / total)
    }

    pub fn read() -> Readings {
        let gpu = run("/usr/sbin/ioreg", &["-r", "-d", "1", "-c", "IOAccelerator"]);
        let usage = Regex::new(r#""Device Utilization %"=(\d+)"#).expect("valid pattern");
        let mut smc = SMC.lock().unwrap_or_else(|e| e.into_inner());
        if smc.is_none() {
            *smc = Smc::open();
        }
        Readings {
            gpu: usage.captures_iter(&gpu).filter_map(|m| m[1].parse().ok()).reduce(f64::max),
            memory: memory(),
            cpu_temperature: smc.as_ref().and_then(|s| s.temperature(&s.cpu)),
            gpu_temperature: smc.as_ref().and_then(|s| s.temperature(&s.gpu)),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod system {
    use super::{Readings, average, run};
    use std::fs;
    use std::path::Path;

    pub fn cpu_ticks() -> Option<(u64, u64)> {
        let text = fs::read_to_string("/proc/stat").ok()?;
        let ticks: Vec<u64> = text.lines().next()?.split_whitespace().skip(1).take(8).filter_map(|t| t.parse().ok()).collect();
        Some((ticks.iter().sum(), ticks.get(3)? + ticks.get(4)?)) // idle + iowait
    }

    fn memory() -> Option<f64> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let field = |name: &str| -> Option<f64> {
            text.lines().find_map(|l| l.strip_prefix(name))?.split_whitespace().next()?.parse().ok()
        };
        Some(100.0 * (1.0 - field("MemAvailable:")? / field("MemTotal:")?))
    }

    fn number(path: &Path) -> Option<f64> {
        fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    fn temperature(chips: &[&str]) -> Option<f64> {
        let mut values = Vec::new();
        for chip in fs::read_dir("/sys/class/hwmon").ok()?.flatten() {
            if !fs::read_to_string(chip.path().join("name")).is_ok_and(|n| chips.contains(&n.trim())) {
                continue;
            }
            for file in fs::read_dir(chip.path()).ok()?.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if name.starts_with("temp") && name.ends_with("_input") {
                    values.extend(number(&file.path()).map(|v| v / 1000.0));
                }
            }
        }
        average(&values)
    }

    /// Usage and temperature of the busiest NVIDIA GPU.
    fn nvidia() -> Option<(f64, f64)> {
        let text = run("nvidia-smi", &["--query-gpu=utilization.gpu,temperature.gpu", "--format=csv,noheader,nounits"]);
        let rows = text.lines().filter_map(|l| l.split_once(", ")).filter_map(|(u, t)| Some((u.parse().ok()?, t.trim().parse().ok()?)));
        rows.reduce(|a: (f64, f64), b| if b.0 > a.0 { b } else { a })
    }

    fn other_gpu() -> Option<f64> {
        let cards = fs::read_dir("/sys/class/drm").ok()?.flatten();
        cards.filter_map(|c| number(&c.path().join("device/gpu_busy_percent"))).reduce(f64::max)
    }

    pub fn read() -> Readings {
        let (gpu, gpu_temperature) = match nvidia() {
            Some((usage, degrees)) => (Some(usage), Some(degrees)),
            None => (other_gpu(), temperature(&["amdgpu", "i915", "xe"])),
        };
        let cpu_temperature = temperature(&["coretemp", "k10temp", "zenpower", "cpu_thermal"]);
        Readings { gpu, memory: memory(), cpu_temperature, gpu_temperature }
    }
}
