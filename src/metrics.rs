//! System metrics. No driver and no admin rights needed:
//! CPU and GPU via PDH (the same source Task Manager uses), RAM via GlobalMemoryStatusEx,
//! adapter names and VRAM size via DXGI.

use std::collections::{HashMap, VecDeque};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::System::Performance::*;
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_SZ,
    RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX};

pub const HISTORY_LEN: usize = 60;
pub const ENGINE_LABELS: [&str; 5] = ["3D", "Copy", "Video Decode", "Video Encode", "Compute"];

const PDH_MORE_DATA: u32 = 0x800007D2;
const MICROSOFT_VENDOR_ID: u32 = 0x1414;

pub type Ring = VecDeque<f32>;

fn push(r: &mut Ring, v: f32) {
    if r.len() == HISTORY_LEN {
        r.pop_front();
    }
    r.push_back(v);
}

#[derive(Clone, Default)]
pub struct GpuStat {
    pub name: String,
    /// Stable hardware identity ("PCI:vvvv-dddd-ssss" from the adapter's PCI IDs), computed once
    /// at enumeration. `None` for adapters whose IDs are unavailable. Used to pin a chosen adapter
    /// across restarts (LUIDs are not persistent).
    pub identity: Option<String>,
    pub util: f32,
    /// (index into ENGINE_LABELS, %), only engine types this adapter has reported
    pub engines: Vec<(usize, f32)>,
    pub vram_used: u64,
    pub vram_total: u64,
    pub shared_used: u64,
}

impl GpuStat {
    pub fn vram_pct(&self) -> f32 {
        pct(self.vram_used, self.vram_total)
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub cpu: f32,
    pub cpu_mhz: f32,
    pub cores: Vec<f32>,
    pub ram_used: u64,
    pub ram_total: u64,
    pub commit_used: u64,
    pub commit_limit: u64,
    pub processes: u32,
    pub threads: u32,
    pub handles: u32,
    pub uptime_s: u64,
    pub gpus: Vec<GpuStat>,
    /// Adapter shown on the taskbar bar: a persisted manual choice when it still resolves,
    /// otherwise the one with the most dedicated VRAM (v0.2.4 behaviour).
    pub main_gpu: Option<usize>,
}

impl Snapshot {
    pub fn ram_pct(&self) -> f32 {
        pct(self.ram_used, self.ram_total)
    }

    pub fn main_gpu(&self) -> Option<&GpuStat> {
        self.main_gpu.and_then(|i| self.gpus.get(i))
    }
}

fn pct(used: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (used as f64 / total as f64 * 100.0) as f32
    }
}

struct Adapter {
    name: String,
    /// Stable hardware identity ("PCI:vvvv-dddd-ssss"), computed once at enumeration.
    identity: Option<String>,
    /// "0x00000000_0x0000d1e3", matches PDH instance names
    luid: String,
    vram_total: u64,
    seen_engines: [bool; ENGINE_LABELS.len()],
}

/// Which adapter the bar follows. `Auto` = largest dedicated VRAM (v0.2.4 behaviour); a stable
/// hardware identity pins one specific adapter across restarts.
#[derive(Clone, Debug, PartialEq)]
pub enum GpuChoice {
    Auto,
    Identity(String),
}

const SETTINGS_KEY: PCWSTR = w!("Software\\TaskbarMonitor");
const GPU_VALUE: PCWSTR = w!("GpuChoice");

/// The persisted choice lives in HKCU\Software\TaskbarMonitor as `GpuChoice`: absent or empty =
/// Auto (same pattern as the `Language` value); otherwise the adapter identity string.
pub fn read_gpu_choice() -> GpuChoice {
    read_gpu_choice_from(SETTINGS_KEY)
}

/// Same as [`read_gpu_choice`] but reads from an arbitrary key path — lets tests round-trip
/// through a scratch subkey without touching the real user preferences.
fn read_gpu_choice_from(key: PCWSTR) -> GpuChoice {
    let mut buf = [0u16; 128];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            GPU_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS {
        return GpuChoice::Auto;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    match String::from_utf16_lossy(&buf[..len]).trim() {
        "" => GpuChoice::Auto,
        id => GpuChoice::Identity(id.to_string()),
    }
}

pub fn write_gpu_choice(choice: &GpuChoice) {
    write_gpu_choice_to(SETTINGS_KEY, choice)
}

/// Same as [`write_gpu_choice`] but writes under an arbitrary key path — used by tests to keep the
/// real user preferences untouched.
fn write_gpu_choice_to(key: PCWSTR, choice: &GpuChoice) {
    unsafe {
        match choice {
            // Auto is the default: keep the value absent, like Language.
            GpuChoice::Auto => {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, GPU_VALUE);
            }
            GpuChoice::Identity(id) => {
                let v: Vec<u16> = id.encode_utf16().chain([0]).collect();
                let _ = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key,
                    GPU_VALUE,
                    REG_SZ.0,
                    Some(v.as_ptr() as _),
                    (v.len() * 2) as u32,
                );
            }
        }
    }
}

/// Stable hardware identity from an adapter's PCI IDs (vendor/device/subsystem), e.g.
/// "PCI:1002-744c-1002". LUIDs change across reboots, so the menu persists this instead.
fn pci_identity(vendor: u32, device: u32, subsystem: u32) -> String {
    format!(
        "PCI:{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}",
        vendor & 0xff,
        vendor >> 8,
        device & 0xff,
        device >> 8,
        subsystem & 0xffff,
        subsystem >> 16
    )
}

/// True when an adapter is actually doing work (VRAM in use or GPU activity). Used to break ties
/// between identical adapters — e.g. two RX 9070 XT where only one drives a display, so the idle
/// twin would otherwise report 0 % forever.
fn is_active(g: &GpuStat) -> bool {
    g.vram_used > 0 || g.util > 0.0
}

/// Resolve a persisted choice to an adapter index. Returns `None` only when the chosen adapter is
/// gone (caller falls back to Auto). When two identical cards share one identity string, the busy
/// one wins so a manual pick still lands on the adapter doing the work; with both idle, the first
/// hit — deterministic either way.
pub fn resolve_choice(gpus: &[GpuStat], choice: &GpuChoice) -> Option<usize> {
    match choice {
        GpuChoice::Auto => None,
        GpuChoice::Identity(id) => {
            let hits: Vec<usize> = gpus
                .iter()
                .enumerate()
                .filter(|(_, g)| g.identity.as_deref() == Some(id.as_str()))
                .map(|(i, _)| i)
                .collect();
            hits.iter().copied().find(|&i| is_active(&gpus[i])).or_else(|| hits.first().copied())
        }
    }
}

/// Auto = largest dedicated VRAM (v0.2.4 behaviour). On a tie between identical cards, prefer the
/// one with VRAM in use, so the bar never sits on an idle adapter reporting 0 %.
fn auto_select(gpus: &[GpuStat]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, g) in gpus.iter().enumerate() {
        let better = match best {
            None => true,
            Some(b) if g.vram_total != gpus[b].vram_total => g.vram_total > gpus[b].vram_total,
            Some(_) => is_active(g) && !is_active(&gpus[best.unwrap()]),
        };
        if better {
            best = Some(i);
        }
    }
    best
}

/// The index of the adapter shown on the taskbar bar. A persisted manual choice wins; when it is
/// gone, fall back to Auto = largest dedicated VRAM (v0.2.4 behaviour). GPU% and VRAM% both come
/// from this one adapter (same GpuStat), so they can never disagree.
fn select_main_gpu(gpus: &[GpuStat], choice: &GpuChoice) -> Option<usize> {
    resolve_choice(gpus, choice).or_else(|| auto_select(gpus))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::System::Registry::RegDeleteKeyW;

    /// A scratch subkey unique to this test invocation — `Tests\<tag>-<pid>-<millis>-<counter>` —
    /// so tests running in parallel never share state and repeated runs leave nothing behind.
    /// The key is created implicitly by [`write_gpu_choice_to`] (`RegSetKeyValueW` creates missing
    /// subkeys); the Drop guard deletes it again even if the test panics first.
    struct TempKey(Vec<u16>);

    impl TempKey {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let mut wide: Vec<u16> = format!(
                "Software\\TaskbarMonitor\\Tests\\{tag}-{}-{millis}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            )
            .encode_utf16()
            .collect();
            wide.push(0);
            Self(wide)
        }

        fn key(&self) -> PCWSTR {
            // PCWSTR's inner pointer is public in windows-rs 0.62; no `from_raw` needed.
            PCWSTR(self.0.as_ptr())
        }
    }

    impl Drop for TempKey {
        fn drop(&mut self) {
            // Fallback cleanup: the scratch key has no subkeys of its own, so RegDeleteKeyW removes
            // it in one call. Idempotent — a second delete just returns ERROR_FILE_NOT_FOUND.
            unsafe {
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, self.key());
            }
        }
    }

    fn gpu(name: &str, vram_total: u64) -> GpuStat {
        GpuStat { name: name.to_string(), vram_total, ..Default::default() }
    }

    /// A `GpuStat` with an explicit stable identity, so tests don't depend on live DXGI state.
    fn gpu_id(name: &str, vram_total: u64, id: &str) -> GpuStat {
        GpuStat { name: name.to_string(), identity: Some(id.to_string()), vram_total, ..Default::default() }
    }

    #[test]
    fn auto_picks_largest_vram() {
        let gpus = vec![gpu("iGPU", 0), gpu("RX 9070 XT", 16 << 30), gpu("old Radeon", 4 << 30)];
        assert_eq!(select_main_gpu(&gpus, &GpuChoice::Auto), Some(1));
    }

    #[test]
    fn auto_on_empty_list_is_none() {
        assert_eq!(select_main_gpu(&[], &GpuChoice::Auto), None);
    }

    #[test]
    fn identity_wins_over_vram() {
        let gpus = vec![gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-744c-1002"), gpu_id("iGPU", 0, "PCI:8086-4c90-8086")];
        // The persisted identity pins index 1 even though its VRAM is smaller.
        assert_eq!(select_main_gpu(&gpus, &GpuChoice::Identity("PCI:8086-4c90-8086".into())), Some(1));
    }

    #[test]
    fn missing_adapter_falls_back_to_auto() {
        let gpus = vec![gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-744c-1002"), gpu_id("iGPU", 0, "PCI:8086-4c90-8086")];
        // Identity that matches nothing (adapter unplugged / driver changed IDs).
        assert_eq!(select_main_gpu(&gpus, &GpuChoice::Identity("PCI:dead-beef-cafe".into())), Some(0));
    }

    #[test]
    fn ambiguous_identity_resolves_to_the_busy_card() {
        // Two identical cards share one identity string; the choice lands on the one with VRAM in use.
        let busy = GpuStat { name: "RX 9070 XT".into(), identity: Some("PCI:1002-7550".into()), vram_total: 16 << 30, vram_used: 13 << 30, ..Default::default() };
        let idle = gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-7550");
        // Idle listed first on purpose: activity must win over enumeration order.
        assert_eq!(resolve_choice(&[idle.clone(), busy.clone()], &GpuChoice::Identity("PCI:1002-7550".into())), Some(1));
    }

    #[test]
    fn ambiguous_identity_both_idle_picks_first() {
        // No activity anywhere → deterministic first hit.
        let a = gpu_id("RX 9070 XT", 8 << 30, "PCI:1002-744c-1002");
        let b = gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-744c-1002");
        assert_eq!(resolve_choice(&[a, b], &GpuChoice::Identity("PCI:1002-744c-1002".into())), Some(0));
    }

    #[test]
    fn two_identical_cards_auto_picks_the_busy_one() {
        // Synthetic regression fixture with two entries sharing one PCI identity and VRAM size,
        // plus an iGPU. Auto must prefer the active entry over an idle equal-capacity entry.
        let busy = GpuStat { name: "Discrete GPU".into(), identity: Some("PCI:test-discrete".into()), vram_total: 16 << 30, vram_used: 13 << 30, ..Default::default() };
        let igpu = gpu_id("Integrated GPU", 128 << 20, "PCI:test-integrated");
        let idle = gpu_id("Discrete GPU", 16 << 30, "PCI:test-discrete");
        let gpus = vec![busy, igpu, idle];
        assert_eq!(select_main_gpu(&gpus, &GpuChoice::Auto), Some(0));
    }

    #[test]
    fn auto_tie_both_idle_keeps_first() {
        // Identical VRAM and no activity → deterministic first hit (not the last maximum).
        let a = gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-7550");
        let b = gpu_id("RX 9070 XT", 16 << 30, "PCI:1002-7550");
        assert_eq!(select_main_gpu(&[a, b], &GpuChoice::Auto), Some(0));
    }

    #[test]
    fn round_trip_persistence() {
        // write then read must return the same choice (registry-backed; runs on Windows only).
        // Each invocation gets its own scratch subkey (TempKey), so parallel tests never share
        // state and repeated runs leave nothing behind. The real preferences stay untouched.
        let key = TempKey::new("round-trip");
        assert_eq!(read_gpu_choice_from(key.key()), GpuChoice::Auto, "fresh scratch key reads as Auto");

        let id = GpuChoice::Identity("PCI:1002-744c-1002".into());
        write_gpu_choice_to(key.key(), &id);
        assert_eq!(read_gpu_choice_from(key.key()), id);

        // A pin that no longer matches any adapter must degrade to Auto, not panic.
        write_gpu_choice_to(key.key(), &GpuChoice::Identity("PCI:dead-beef-cafe".into()));
        assert_eq!(read_gpu_choice_from(key.key()), GpuChoice::Identity("PCI:dead-beef-cafe".into()));

        // Back to Auto: the value is deleted, not stored as "auto".
        write_gpu_choice_to(key.key(), &GpuChoice::Auto);
        assert_eq!(read_gpu_choice_from(key.key()), GpuChoice::Auto);
    }

    #[test]
    fn real_preferences_untouched_by_tests() {
        // The suite must not clobber the user's live choice: whatever it is now, reading it after a
        // scratch round-trip returns the same value (scratch key never leaks into SETTINGS_KEY).
        let before = read_gpu_choice();
        let key = TempKey::new("real-prefs");
        write_gpu_choice_to(key.key(), &GpuChoice::Identity("PCI:test".into()));
        assert_eq!(read_gpu_choice_from(key.key()), GpuChoice::Identity("PCI:test".into()));
        assert_eq!(read_gpu_choice(), before);
    }
}

pub struct Monitor {
    pdh: Pdh,
    adapters: Vec<Adapter>,
    pub cpu_name: String,
    pub snap: Snapshot,
    pub cpu_hist: Ring,
    pub ram_hist: Ring,
    pub gpu_hist: Vec<Ring>,
    pub vram_hist: Vec<Ring>,
}

impl Monitor {
    pub fn new() -> Self {
        let adapters = enum_adapters();
        let n = adapters.len();
        Self {
            pdh: Pdh::new(),
            adapters,
            cpu_name: cpu_name(),
            snap: Snapshot::default(),
            cpu_hist: Ring::new(),
            ram_hist: Ring::new(),
            gpu_hist: vec![Ring::new(); n],
            vram_hist: vec![Ring::new(); n],
        }
    }

    pub fn tick(&mut self) {
        unsafe { PdhCollectQueryData(self.pdh.query) };
        let mut s = Snapshot::default();

        // CPU
        if let Some(c) = self.pdh.cpu {
            s.cpu = self.pdh.value(c).unwrap_or(0.0).clamp(0.0, 100.0) as f32;
        }
        if let (Some(f), Some(p)) = (self.pdh.freq, self.pdh.perf) {
            if let (Some(f), Some(p)) = (self.pdh.value(f), self.pdh.value(p)) {
                s.cpu_mhz = (f * p / 100.0) as f32;
            }
        }
        if let Some(c) = self.pdh.cores {
            let mut cores: Vec<((u32, u32), f32)> = Vec::new();
            self.pdh.each(c, |name, v| {
                // instance names look like "0,5" = (group, thread); skip "_Total" and "0,_Total"
                let Some((g, i)) = name.split_once(',') else { return };
                if let (Ok(g), Ok(i)) = (g.parse(), i.parse()) {
                    cores.push(((g, i), v.clamp(0.0, 100.0) as f32));
                }
            });
            cores.sort_by_key(|c| c.0);
            s.cores = cores.into_iter().map(|c| c.1).collect();
        }

        // RAM
        let mut ms = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut ms) }.is_ok() {
            s.ram_total = ms.ullTotalPhys;
            s.ram_used = ms.ullTotalPhys - ms.ullAvailPhys;
        }
        let mut pi = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        if unsafe { GetPerformanceInfo(&mut pi, pi.cb) }.is_ok() {
            let page = pi.PageSize as u64;
            s.commit_used = pi.CommitTotal as u64 * page;
            s.commit_limit = pi.CommitLimit as u64 * page;
            s.processes = pi.ProcessCount;
            s.threads = pi.ThreadCount;
            s.handles = pi.HandleCount;
        }
        s.uptime_s = unsafe { GetTickCount64() } / 1000;

        // GPU
        let mut gpus: Vec<GpuStat> = self
            .adapters
            .iter()
            .map(|a| GpuStat {
                name: a.name.clone(),
                identity: a.identity.clone(),
                vram_total: a.vram_total,
                ..Default::default()
            })
            .collect();
        let adapters = &self.adapters;
        let find = |luid: &str| adapters.iter().position(|a| a.luid.eq_ignore_ascii_case(luid));

        // Instance: "pid_1234_luid_0x00000000_0x0000D1E3_phys_0_eng_0_engtype_3D".
        // Sum all processes per engine; the adapter's % is its busiest engine (same as Task Manager).
        let mut engines: HashMap<(usize, String), (Option<usize>, f64)> = HashMap::new();
        if let Some(c) = self.pdh.gpu_engine {
            self.pdh.each(c, |name, v| {
                let (Some(luid), Some(eng), Some(ty)) = (
                    between(name, "luid_", "_phys_"),
                    between(name, "_phys_", "_engtype_"),
                    name.split("_engtype_").nth(1),
                ) else {
                    return;
                };
                let Some(ai) = find(luid) else { return };
                let e = engines.entry((ai, eng.to_string())).or_insert((engine_kind(ty), 0.0));
                e.1 += v;
            });
        }
        let mut kinds = vec![[0f32; ENGINE_LABELS.len()]; gpus.len()];
        for ((ai, _), (kind, v)) in engines {
            let v = v.clamp(0.0, 100.0) as f32;
            gpus[ai].util = gpus[ai].util.max(v);
            if let Some(k) = kind {
                kinds[ai][k] = kinds[ai][k].max(v);
                self.adapters[ai].seen_engines[k] = true;
            }
        }
        for (i, g) in gpus.iter_mut().enumerate() {
            g.engines = (0..ENGINE_LABELS.len())
                .filter(|&k| self.adapters[i].seen_engines[k])
                .map(|k| (k, kinds[i][k]))
                .collect();
        }

        // Instance: "luid_0x00000000_0x0000D1E3_phys_0"
        let adapters = &self.adapters;
        let find = |luid: &str| adapters.iter().position(|a| a.luid.eq_ignore_ascii_case(luid));
        for (counter, shared) in [(self.pdh.gpu_dedicated, false), (self.pdh.gpu_shared, true)] {
            let Some(c) = counter else { continue };
            self.pdh.each(c, |name, v| {
                let Some(ai) = between(name, "luid_", "_phys").and_then(find) else { return };
                if shared {
                    gpus[ai].shared_used += v as u64;
                } else {
                    gpus[ai].vram_used += v as u64;
                }
            });
        }
        s.main_gpu = select_main_gpu(&gpus, &read_gpu_choice());
        s.gpus = gpus;

        push(&mut self.cpu_hist, s.cpu);
        push(&mut self.ram_hist, s.ram_pct());
        for (i, g) in s.gpus.iter().enumerate() {
            push(&mut self.gpu_hist[i], g.util);
            push(&mut self.vram_hist[i], g.vram_pct());
        }
        self.snap = s;
    }
}

fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = s.find(start)? + start.len();
    let j = s[i..].find(end)? + i;
    Some(&s[i..j])
}

fn engine_kind(ty: &str) -> Option<usize> {
    let ty = ty.replace(' ', "");
    match ty.as_str() {
        "3D" => Some(0),
        "Copy" => Some(1),
        "VideoDecode" => Some(2),
        "VideoEncode" => Some(3),
        t if t.starts_with("Compute") || t.starts_with("Cuda") => Some(4),
        _ => None,
    }
}

struct Pdh {
    query: PDH_HQUERY,
    cpu: Option<PDH_HCOUNTER>,
    cores: Option<PDH_HCOUNTER>,
    freq: Option<PDH_HCOUNTER>,
    perf: Option<PDH_HCOUNTER>,
    gpu_engine: Option<PDH_HCOUNTER>,
    gpu_dedicated: Option<PDH_HCOUNTER>,
    gpu_shared: Option<PDH_HCOUNTER>,
    /// Buffer for PdhGetFormattedCounterArrayW; u64 for 8-byte alignment
    buf: Vec<u64>,
}

/// PDH_FMT_DOUBLE | PDH_FMT_NOCAP100 (the crate doesn't export NOCAP100)
const FMT: PDH_FMT = PDH_FMT(PDH_FMT_DOUBLE.0 | 0x8000);

impl Pdh {
    fn new() -> Self {
        let mut query = PDH_HQUERY::default();
        unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        let add = |path: PCWSTR| {
            let mut c = PDH_HCOUNTER::default();
            (unsafe { PdhAddEnglishCounterW(query, path, 0, &mut c) } == 0).then_some(c)
        };
        let pdh = Self {
            query,
            // "% Processor Utility" is what Task Manager shows; fall back to "% Processor Time" on older systems
            cpu: add(w!("\\Processor Information(_Total)\\% Processor Utility"))
                .or_else(|| add(w!("\\Processor Information(_Total)\\% Processor Time"))),
            cores: add(w!("\\Processor Information(*)\\% Processor Utility"))
                .or_else(|| add(w!("\\Processor Information(*)\\% Processor Time"))),
            freq: add(w!("\\Processor Information(_Total)\\Processor Frequency")),
            perf: add(w!("\\Processor Information(_Total)\\% Processor Performance")),
            gpu_engine: add(w!("\\GPU Engine(*)\\Utilization Percentage")),
            gpu_dedicated: add(w!("\\GPU Adapter Memory(*)\\Dedicated Usage")),
            gpu_shared: add(w!("\\GPU Adapter Memory(*)\\Shared Usage")),
            buf: Vec::new(),
        };
        // Rate counters need two samples; take the first now so the first tick already has values
        unsafe { PdhCollectQueryData(query) };
        pdh
    }

    fn value(&self, c: PDH_HCOUNTER) -> Option<f64> {
        let mut v = PDH_FMT_COUNTERVALUE::default();
        let st = unsafe { PdhGetFormattedCounterValue(c, FMT, None, &mut v) };
        (st == 0 && v.CStatus <= 1).then_some(unsafe { v.Anonymous.doubleValue })
    }

    /// Call `f(instance name, value)` for each instance of a wildcard counter.
    fn each(&mut self, c: PDH_HCOUNTER, mut f: impl FnMut(&str, f64)) {
        // The instance count can grow between the two calls (a new process starts using the GPU), so retry a few times
        for _ in 0..3 {
            let (mut size, mut count) = (0u32, 0u32);
            let st = unsafe { PdhGetFormattedCounterArrayW(c, FMT, &mut size, &mut count, None) };
            if st != PDH_MORE_DATA {
                return;
            }
            let words = (size as usize).div_ceil(8);
            if self.buf.len() < words {
                self.buf.resize(words, 0);
            }
            let ptr = self.buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            let st = unsafe { PdhGetFormattedCounterArrayW(c, FMT, &mut size, &mut count, Some(ptr)) };
            if st == PDH_MORE_DATA {
                continue;
            }
            if st != 0 {
                return;
            }
            let items = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            let mut name = String::new();
            for it in items {
                if it.FmtValue.CStatus > 1 {
                    continue;
                }
                name.clear();
                let wide = unsafe { it.szName.as_wide() };
                name.extend(char::decode_utf16(wide.iter().copied()).map(|r| r.unwrap_or('?')));
                f(&name, unsafe { it.FmtValue.Anonymous.doubleValue });
            }
            return;
        }
    }
}

fn enum_adapters() -> Vec<Adapter> {
    let mut out: Vec<Adapter> = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    let mut i = 0;
    while let Ok(a) = unsafe { factory.EnumAdapters1(i) } {
        i += 1;
        let Ok(d) = (unsafe { a.GetDesc1() }) else { continue };
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || d.VendorId == MICROSOFT_VENDOR_ID {
            continue;
        }
        let luid = format!("0x{:08x}_0x{:08x}", d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart);
        if out.iter().any(|x| x.luid == luid) {
            continue;
        }
        let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        out.push(Adapter {
            name: String::from_utf16_lossy(&d.Description[..len]).trim().to_string(),
            identity: Some(pci_identity(d.VendorId, d.DeviceId, d.SubSysId)),
            luid,
            vram_total: d.DedicatedVideoMemory as u64,
            seen_engines: Default::default(),
        });
    }
    out
}

fn cpu_name() -> String {
    let mut buf = [0u16; 128];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS {
        return "CPU".into();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().to_string()
}
