//! Media routes: how a display is captured and on which GPU.
//!
//! A route is a capture method (desktop duplication or
//! Windows.Graphics.Capture) on a GPU. The engine builds the list of
//! routes that can work for a display from a few facts, tries them in
//! order, and keeps the first one that delivers an encoded frame
//! (`EngineBuilder::start`). Every try is logged on one line.
//!
//! The facts that matter:
//! - the adapter DXGI lists the display under, in this process. Desktop
//!   duplication only works on that adapter;
//! - the adapter that really drives the display, from the display
//!   configuration. On a laptop with two GPUs, a process on the dedicated
//!   GPU sees the laptop panel listed under the dedicated GPU, but the
//!   panel is driven by the integrated one. Duplication is then refused,
//!   and Windows.Graphics.Capture on the driving GPU is the cheaper
//!   fallback (no copy between GPUs);
//! - the GPU this process renders on, for the log.
//!
//! A route that fails while streaming (desktop duplication that keeps
//! losing access, as in a Hyper-V VM with a GPU partition) is demoted for
//! that display setup: later sessions try it last. Nothing else is
//! remembered, so a route that failed to start is tried again next time.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIFactory6, DXGI_ERROR_NOT_FOUND};

use crate::error::{EngineError, EngineResult};
use crate::monitors::MonitorInfo;
use crate::worker::GpuPreference;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptureMethod {
    /// DXGI desktop duplication: lowest latency, cursor reported apart.
    Dda,
    /// Windows.Graphics.Capture: works across GPUs and in VMs where
    /// duplication doesn't; the cursor is drawn into the frames.
    Wgc,
}

impl fmt::Display for CaptureMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dda => "desktop duplication",
            Self::Wgc => "Windows.Graphics.Capture",
        })
    }
}

/// A hardware GPU as DXGI reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gpu {
    pub luid: i64,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    /// Video memory of its own: a few hundred MB at most for an
    /// integrated GPU, gigabytes for a dedicated one.
    pub dedicated_memory: u64,
}

impl Gpu {
    fn id(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor_id, self.device_id)
    }
}

/// Hardware (non-software) adapters in DXGI order. The first is the one
/// this process renders on.
pub fn hardware_gpus(factory: &IDXGIFactory6) -> EngineResult<Vec<Gpu>> {
    let mut gpus = Vec::new();
    for (_, desc) in adapters(factory)? {
        // DXGI_ADAPTER_FLAG_SOFTWARE = 2.
        if desc.Flags & 2 != 0 {
            continue;
        }
        let luid = crate::display_config::luid_to_i64(desc.AdapterLuid);
        // A GPU can be listed more than once (e.g. with a GPU partition).
        if gpus.iter().any(|g: &Gpu| g.luid == luid) {
            continue;
        }
        let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(128);
        gpus.push(Gpu {
            luid,
            name: String::from_utf16_lossy(&desc.Description[..n]),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            dedicated_memory: desc.DedicatedVideoMemory as u64,
        });
    }
    Ok(gpus)
}

/// The adapter with this LUID.
pub fn adapter_by_luid(factory: &IDXGIFactory6, luid: i64) -> EngineResult<IDXGIAdapter1> {
    adapters(factory)?
        .into_iter()
        .find(|(_, d)| crate::display_config::luid_to_i64(d.AdapterLuid) == luid)
        .map(|(a, _)| a)
        .ok_or(EngineError::NoAdapter)
}

fn adapters(
    factory: &IDXGIFactory6,
) -> EngineResult<
    Vec<(
        IDXGIAdapter1,
        windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1,
    )>,
> {
    let mut out = Vec::new();
    for i in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e.into()),
        };
        let desc = unsafe { adapter.GetDesc1()? };
        out.push((adapter, desc));
    }
    Ok(out)
}

/// What the route choice depends on.
#[derive(Clone, Debug)]
pub struct Facts {
    /// The display, e.g. `\\.\DISPLAY1`.
    pub display: String,
    /// The adapter DXGI lists the display under, in this process.
    pub listed: Gpu,
    /// The hardware GPU that drives the display, if the display
    /// configuration names one DXGI knows. `None` for a virtual display,
    /// whose driver has its own adapter.
    pub driving: Option<Gpu>,
    /// The GPU this process renders on.
    pub process: Option<Gpu>,
}

impl Facts {
    pub fn gather(factory: &IDXGIFactory6, monitor: &MonitorInfo) -> Self {
        let gpus = hardware_gpus(factory).unwrap_or_default();
        let listed = gpus
            .iter()
            .find(|g| g.luid == monitor.adapter_luid)
            .cloned()
            .unwrap_or_else(|| Gpu {
                luid: monitor.adapter_luid,
                name: monitor.adapter_name.clone(),
                vendor_id: monitor.adapter_vendor_id,
                device_id: monitor.adapter_device_id,
                dedicated_memory: 0,
            });
        let driving = crate::display_config::driving_adapter_luid(&monitor.device_name)
            .and_then(|luid| gpus.iter().find(|g| g.luid == luid).cloned());
        Self {
            display: monitor.device_name.clone(),
            listed,
            driving,
            process: gpus.first().cloned(),
        }
    }

    /// Identifies the display setup across sessions of this process:
    /// the display, and the GPUs involved. Not the LUIDs, which change
    /// when a driver restarts.
    pub fn setup_key(&self) -> String {
        format!(
            "{} listed={} driving={}",
            self.display,
            self.listed.id(),
            self.driving.as_ref().map_or("-".into(), Gpu::id)
        )
    }

    /// One line for the log.
    pub fn describe(&self) -> String {
        let driving = match &self.driving {
            Some(g) if g.luid == self.listed.luid => "the same GPU".to_string(),
            Some(g) => g.name.clone(),
            None => "a GPU DXGI doesn't list (a virtual display)".to_string(),
        };
        format!(
            "{}: listed under {}, driven by {}; this process renders on {}",
            self.display,
            self.listed.name,
            driving,
            self.process.as_ref().map_or("?", |g| g.name.as_str())
        )
    }
}

/// Where capture and encode run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placement {
    /// In this process.
    InProcess,
    /// In the media worker process, started with this GPU preference
    /// (`crate::worker`).
    Worker(GpuPreference),
}

/// One way to capture: a method on a GPU, here or in the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub placement: Placement,
    pub method: CaptureMethod,
    pub gpu: Gpu,
}

impl Candidate {
    fn key(&self) -> RouteKey {
        (self.placement, self.method, self.gpu.luid)
    }
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} on {}", self.method, self.gpu.name)?;
        if let Placement::Worker(pref) = self.placement {
            write!(f, " in the media worker ({pref})")?;
        }
        Ok(())
    }
}

/// The routes to try, best first:
/// 1. desktop duplication on the listed adapter (the only place it works
///    in this process);
/// 2. Windows.Graphics.Capture on the driving GPU, if that is another one;
/// 3. if it is, desktop duplication in the media worker, started on the
///    driving GPU (and, in case Windows placed it elsewhere, with the
///    other preference). Needed where Windows 10 refuses
///    Windows.Graphics.Capture across GPUs (#47); skipped with
///    `with_worker` false (in the worker itself);
/// 4. Windows.Graphics.Capture on the listed adapter (DWM copies each
///    frame across GPUs if it doesn't drive the display).
///
/// `forced` keeps only one method (`PENFLOW_CAPTURE`, for testing);
/// `PENFLOW_PLACEMENT=worker` keeps only the worker routes. Routes demoted
/// for this setup go last.
pub fn candidates(
    facts: &Facts,
    forced: Option<CaptureMethod>,
    with_worker: bool,
) -> Vec<Candidate> {
    let here = |method, gpu: &Gpu| Candidate {
        placement: Placement::InProcess,
        method,
        gpu: gpu.clone(),
    };
    let mut list = vec![here(CaptureMethod::Dda, &facts.listed)];
    let other_driving = facts
        .driving
        .as_ref()
        .filter(|d| d.luid != facts.listed.luid);
    if let Some(d) = other_driving {
        list.push(here(CaptureMethod::Wgc, d));
    }
    let worker_only = with_worker && worker_forced();
    if with_worker && (other_driving.is_some() || worker_only) {
        let target = other_driving.unwrap_or(&facts.listed);
        // Asking Windows which GPU "power saving" means doesn't work from
        // a process that was itself placed on the dedicated GPU: it
        // answers with that GPU. Dedicated video memory tells them apart.
        let process_memory = facts.process.as_ref().map_or(0, |p| p.dedicated_memory);
        let first = if target.dedicated_memory > process_memory {
            GpuPreference::HighPerformance
        } else {
            GpuPreference::PowerSaving
        };
        for pref in [first, first.other()] {
            list.push(Candidate {
                placement: Placement::Worker(pref),
                method: CaptureMethod::Dda,
                gpu: target.clone(),
            });
        }
    }
    list.push(here(CaptureMethod::Wgc, &facts.listed));
    if let Some(f) = forced {
        list.retain(|c| c.method == f);
    }
    if worker_only {
        list.retain(|c| c.placement != Placement::InProcess);
    }
    let demoted = DEMOTED
        .lock()
        .ok()
        .and_then(|d| d.as_ref()?.get(&facts.setup_key()).cloned())
        .unwrap_or_default();
    // Stable: the order among demoted (and among kept) routes stays.
    list.sort_by_key(|c| demoted.contains(&c.key()));
    list
}

/// A placement and capture method on a GPU (by LUID).
type RouteKey = (Placement, CaptureMethod, i64);

/// Routes that failed while streaming, per display setup.
static DEMOTED: Mutex<Option<HashMap<String, Vec<RouteKey>>>> = Mutex::new(None);

/// Try `method` on `gpu_luid` in this process last for this setup from now
/// on.
pub fn demote(setup_key: &str, method: CaptureMethod, gpu_luid: i64) {
    let key = (Placement::InProcess, method, gpu_luid);
    if let Ok(mut d) = DEMOTED.lock() {
        let list = d
            .get_or_insert_with(HashMap::new)
            .entry(setup_key.to_string())
            .or_default();
        if !list.contains(&key) {
            list.push(key);
            eprintln!("[route] {setup_key}: {method} will be tried last from now on");
        }
    }
}

/// `PENFLOW_PLACEMENT=worker`: only routes in the media worker (for
/// testing it on a machine with one GPU).
fn worker_forced() -> bool {
    std::env::var("PENFLOW_PLACEMENT").is_ok_and(|v| v.eq_ignore_ascii_case("worker"))
}

/// `PENFLOW_CAPTURE=dda` or `=wgc` (for testing).
pub fn forced_method() -> Option<CaptureMethod> {
    match std::env::var("PENFLOW_CAPTURE")
        .ok()?
        .to_ascii_lowercase()
        .as_str()
    {
        "wgc" => Some(CaptureMethod::Wgc),
        "dda" | "dxgi" => Some(CaptureMethod::Dda),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "dGPU" has 4 GB of its own memory, anything else 128 MB.
    fn gpu(luid: i64, name: &str) -> Gpu {
        Gpu {
            luid,
            name: name.into(),
            vendor_id: luid as u32,
            device_id: 1,
            dedicated_memory: if name == "dGPU" { 4 << 30 } else { 128 << 20 },
        }
    }

    fn facts(display: &str, listed: Gpu, driving: Option<Gpu>) -> Facts {
        Facts {
            display: display.into(),
            process: Some(listed.clone()),
            listed,
            driving,
        }
    }

    fn methods(list: &[Candidate]) -> Vec<(CaptureMethod, i64)> {
        list.iter()
            .filter(|c| c.placement == Placement::InProcess)
            .map(|c| (c.method, c.gpu.luid))
            .collect()
    }

    fn workers(list: &[Candidate]) -> Vec<GpuPreference> {
        list.iter()
            .filter_map(|c| match c.placement {
                Placement::Worker(p) => Some(p),
                Placement::InProcess => None,
            })
            .collect()
    }

    #[test]
    fn a_display_on_the_process_gpu_tries_duplication_first() {
        let f = facts("\\\\.\\DISPLAY_A", gpu(1, "dGPU"), Some(gpu(1, "dGPU")));
        assert_eq!(
            methods(&candidates(&f, None, true)),
            [(CaptureMethod::Dda, 1), (CaptureMethod::Wgc, 1)]
        );
    }

    #[test]
    fn a_panel_driven_by_the_other_gpu_falls_back_to_wgc_there_first() {
        // #47: the panel is listed under the dGPU but driven by the iGPU.
        let f = facts("\\\\.\\DISPLAY_B", gpu(1, "dGPU"), Some(gpu(2, "iGPU")));
        assert_eq!(
            methods(&candidates(&f, None, true)),
            [
                (CaptureMethod::Dda, 1),
                (CaptureMethod::Wgc, 2),
                (CaptureMethod::Wgc, 1)
            ]
        );
    }

    #[test]
    fn a_panel_driven_by_the_other_gpu_gets_worker_routes_after_wgc_there() {
        let f = facts("\\\\.\\DISPLAY_F", gpu(1, "dGPU"), Some(gpu(2, "iGPU")));
        let list = candidates(&f, None, true);
        let order: Vec<_> = list.iter().map(|c| (c.placement, c.method)).collect();
        assert_eq!(
            order,
            [
                (Placement::InProcess, CaptureMethod::Dda),
                (Placement::InProcess, CaptureMethod::Wgc),
                (
                    Placement::Worker(GpuPreference::PowerSaving),
                    CaptureMethod::Dda
                ),
                (
                    Placement::Worker(GpuPreference::HighPerformance),
                    CaptureMethod::Dda
                ),
                (Placement::InProcess, CaptureMethod::Wgc),
            ]
        );
        assert!(list[2..4].iter().all(|c| c.gpu.luid == 2));
        // The other way round (a process on the iGPU, a display driven by
        // the dGPU), the worker asks for high performance first.
        let g = facts("DISPLAY_H", gpu(2, "iGPU"), Some(gpu(1, "dGPU")));
        assert_eq!(
            workers(&candidates(&g, None, true)),
            [GpuPreference::HighPerformance, GpuPreference::PowerSaving]
        );
        // Not in the worker itself, nor where one GPU does everything.
        assert!(workers(&candidates(&f, None, false)).is_empty());
        let single = facts("\\\\.\\DISPLAY_G", gpu(1, "GPU"), Some(gpu(1, "GPU")));
        assert!(workers(&candidates(&single, None, true)).is_empty());
    }

    #[test]
    fn forcing_a_method_keeps_only_it() {
        let f = facts("\\\\.\\DISPLAY_C", gpu(1, "dGPU"), Some(gpu(2, "iGPU")));
        assert_eq!(
            methods(&candidates(&f, Some(CaptureMethod::Wgc), true)),
            [(CaptureMethod::Wgc, 2), (CaptureMethod::Wgc, 1)]
        );
    }

    #[test]
    fn demotion_applies_to_its_own_setup_only() {
        let vm = facts("\\\\.\\DISPLAY_D", gpu(1, "GPU-P"), Some(gpu(1, "GPU-P")));
        let other = facts("\\\\.\\DISPLAY_E", gpu(1, "GPU-P"), Some(gpu(1, "GPU-P")));
        demote(&vm.setup_key(), CaptureMethod::Dda, 1);
        assert_eq!(
            methods(&candidates(&vm, None, true)),
            [(CaptureMethod::Wgc, 1), (CaptureMethod::Dda, 1)]
        );
        // E.g. the virtual display after duplicate mode demoted the panel.
        assert_eq!(
            methods(&candidates(&other, None, true)),
            [(CaptureMethod::Dda, 1), (CaptureMethod::Wgc, 1)]
        );
    }

    #[test]
    fn this_machine_has_facts_for_every_attached_display() {
        let factory = crate::d3d11::create_dxgi_factory().expect("factory");
        for m in crate::monitors::enumerate(&factory).expect("enumerate") {
            if m.attached_to_desktop && !m.adapter_is_software {
                let f = Facts::gather(&factory, &m);
                assert!(!candidates(&f, None, true).is_empty());
                eprintln!("{}", f.describe());
            }
        }
    }
}
