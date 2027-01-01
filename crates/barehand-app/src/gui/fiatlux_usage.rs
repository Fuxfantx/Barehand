//! Machine-wide busy time, not the UI process CPU percentage and not a sum of unlike
//! devices. Query the Windows scheduler only while the Fiatlux page is visible.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::FILETIME;
use windows::Win32::Graphics::DXCore::*;
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::{GetCurrentProcess, GetSystemTimes};
use windows::core::{GUID, HRESULT, Interface, w};

use crate::gui::background::Worker;

pub(super) fn snapdragon() -> bool {
    let mut name = [0u16; 256];
    let mut size = size_of_val(&name) as u32;
    // SAFETY: HKLM is predefined. The byte count describes this live UTF-16 output buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(name.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    status.is_ok()
        && String::from_utf16_lossy(&name)
            .to_ascii_lowercase()
            .contains("snapdragon")
}

#[derive(Default)]
pub(super) struct Usage {
    worker: Option<Worker<Sample>>,
    pub sample: Sample,
}

#[derive(Default, Debug)]
pub(super) struct Sample {
    pub ram: Option<usize>,
    pub package_watts: Option<f64>,
    pub cpu: Option<f64>,
    pub gpu: Option<f64>,
    pub npu: Option<f64>,
}

impl Usage {
    pub fn update(&mut self, ctx: &egui::Context) {
        if self.worker.is_none() {
            self.worker = Worker::spawn(ctx, "fiatlux-usage", |cancel, tx| {
                let mut meters = Meters::new();
                loop {
                    if cancel.is_cancelled()
                        || tx.send(meters.sample()).is_err()
                        || cancel.wait_timeout(Duration::from_millis(800))
                    {
                        break;
                    }
                }
            })
            .ok();
        }
        if let Some(worker) = &self.worker {
            while let Ok(sample) = worker.try_recv() {
                self.sample = sample;
            }
        }
    }
}

// The 0.62 bindings stop at IDXCoreAdapter. These are the Windows 11 SDK's
// dxcore_interface.h extensions, queried via QueryInterface, never an unchecked cast.
const NPU: GUID = GUID::from_u128(0xd46140c4_add7_451b_9e56_06fe8c3b58ed);
const RUNNING_US: DXCoreAdapterState = DXCoreAdapterState(4);
const PHYSICAL_COUNT: DXCoreAdapterProperty = DXCoreAdapterProperty(15);
const ENGINE_COUNT: DXCoreAdapterProperty = DXCoreAdapterProperty(16);
const ENGINE_NAME: DXCoreAdapterProperty = DXCoreAdapterProperty(17);
#[windows_core::interface("a0783366-cfa3-43be-9d79-55b2da97c63c")]
unsafe trait Adapter1: IDXCoreAdapter {
    fn get_property_with_input(
        &self,
        property: DXCoreAdapterProperty,
        input_len: usize,
        input: *const c_void,
        output_len: usize,
        output: *mut c_void,
    ) -> HRESULT;
}
#[repr(C)]
struct NameInput {
    physical: u32,
    engine: u32,
    length: u32,
    name: *mut u16,
}

fn engines(adapter: &IDXCoreAdapter, npu: bool) -> Option<Vec<[u32; 3]>> {
    let extended = adapter.cast::<Adapter1>().ok()?;
    let mut hardware = 0u8;
    let mut physical_count = 0u32;
    let mut indices = Vec::new();
    // SAFETY: all calls are synchronous on the creating thread. Property buffers follow
    // DXCore's bool/u32 layouts. The vtable is accessed only on a successful Adapter1 QI.
    unsafe {
        adapter.GetProperty(IsHardware, 1, (&raw mut hardware).cast()).ok()?;
        if hardware == 0 || !adapter.IsQueryStateSupported(RUNNING_US) {
            return None;
        }
        adapter
            .GetProperty(PHYSICAL_COUNT, 4, (&raw mut physical_count).cast())
            .ok()?;
        for physical in 0..physical_count.min(16) {
            let mut count = 0_u32;
            extended
                .get_property_with_input(
                    ENGINE_COUNT,
                    4,
                    (&raw const physical).cast(),
                    4,
                    (&raw mut count).cast(),
                )
                .ok()
                .ok()?;
            for engine in 0..count.min(256) {
                // Exclude copy, video and crypto engines on graphics adapters. NPU nodes
                // are already identified by a distinct hardware class, not by their name.
                if !npu {
                    let mut buf = [0u16; 128];
                    let input = NameInput {
                        physical,
                        engine,
                        length: buf.len() as u32,
                        name: buf.as_mut_ptr(),
                    };
                    let mut written = 0u32;
                    if extended
                        .get_property_with_input(
                            ENGINE_NAME,
                            size_of::<NameInput>(),
                            (&raw const input).cast(),
                            4,
                            (&raw mut written).cast(),
                        )
                        .is_err()
                    {
                        continue;
                    }
                    let name = String::from_utf16_lossy(&buf).to_ascii_lowercase();
                    if !name.starts_with("3d") && !name.contains("compute") {
                        continue;
                    }
                }
                // DXCoreEngineQueryInput: physical adapter, engine ordinal, unused PID.
                indices.push([physical, engine, 0]);
            }
        }
    }
    Some(indices)
}

struct Engine {
    adapter: IDXCoreAdapter,
    index: [u32; 3],
    previous: Option<u64>,
}

impl Engine {
    fn list(attribute: GUID) -> Vec<Self> {
        let mut engines_found = Vec::new();
        // SAFETY: the generated COM wrappers own all returned references. No interfaces
        // cross threads. No device is opened or work submitted to an accelerator.
        unsafe {
            let Ok(factory) = DXCoreCreateAdapterFactory::<IDXCoreAdapterFactory>() else {
                return engines_found;
            };
            let Ok(list) = factory.CreateAdapterList::<IDXCoreAdapterList>(&[attribute]) else {
                return engines_found;
            };
            for i in 0..list.GetAdapterCount().min(64) {
                let Ok(adapter) = list.GetAdapter::<IDXCoreAdapter>(i) else {
                    continue;
                };
                if let Some(indices) = engines(&adapter, attribute == NPU) {
                    engines_found.extend(indices.into_iter().map(|index| Self {
                        adapter: adapter.clone(),
                        index,
                        previous: None,
                    }));
                }
            }
        }
        engines_found
    }

    fn busy(&mut self, elapsed: f64) -> Option<f64> {
        // SAFETY: DXCoreEngineQueryOutput is u64 microseconds and one BOOL byte with
        // padding. Use integer storage to avoid interpreting a driver byte as a Rust bool.
        let mut result = [0u64; 2];
        let read = unsafe {
            self.adapter.QueryState(
                RUNNING_US,
                size_of_val(&self.index),
                Some(self.index.as_ptr().cast()),
                size_of_val(&result),
                result.as_mut_ptr().cast(),
            )
        };
        let previous = self.previous.take();
        read.ok()?;
        self.previous = Some(result[0]);
        percent(result[0].checked_sub(previous?)? as f64, elapsed)
    }
}

fn percent(busy: f64, total: f64) -> Option<f64> {
    (total > 0.).then(|| (busy * 100. / total).clamp(0., 100.))
}

fn cpu_times() -> Option<(u64, u64)> {
    let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
    // SAFETY: the three native outputs are distinct and live through the call.
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    // GetSystemTimes includes idle in kernel time.
    let total = ticks(kernel).checked_add(ticks(user))?;
    Some((total.checked_sub(ticks(idle))?, total))
}

/// Windows Energy Meter reports milliwatts. Only use a package-level domain:
/// System, battery, USB and individual rail totals are not processor package power.
struct PackagePower {
    query: PDH_HQUERY,
    counters: Vec<PDH_HCOUNTER>,
}

impl PackagePower {
    fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: null source selects the real-time system counters. PDH owns the
        // counter handles until the query is dropped on this sampling thread.
        if unsafe { PdhOpenQueryW(None, 0, &mut query) } != 0 {
            return None;
        }
        let mut meter = Self {
            query,
            counters: Vec::new(),
        };
        for path in [
            w!(r"\Energy Meter(SoC)\Power"),
            w!(r"\Energy Meter(Package)\Power"),
            w!(r"\Energy Meter(CPU Package)\Power"),
        ] {
            let mut counter = PDH_HCOUNTER::default();
            // SAFETY: each path is a static UTF-16 string and counter is a live output.
            if unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) } == 0 {
                meter.counters.push(counter);
            }
        }
        (!meter.counters.is_empty()).then_some(meter)
    }

    fn watts(&self) -> Option<f64> {
        // SAFETY: the live query and its counter handles are used only by this worker.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        self.counters.iter().find_map(|&counter| {
            let mut value = PDH_FMT_COUNTERVALUE::default();
            // SAFETY: the requested format selects the doubleValue union arm. Read it
            // only on success and a valid sample, never for a missing meter or warmup.
            let mw = unsafe {
                if PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut value) != 0
                    || !matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
                {
                    return None;
                }
                value.Anonymous.doubleValue
            };
            (mw.is_finite() && mw >= 0.).then_some(mw / 1000.)
        })
    }
}
impl Drop for PackagePower {
    fn drop(&mut self) {
        // SAFETY: sole owner, created by PdhOpenQueryW; also releases all counters.
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

struct Meters {
    power: Option<PackagePower>,
    cpu: Option<(u64, u64)>,
    gpu: Vec<Engine>,
    npu: Vec<Engine>,
    at: Instant,
}
impl Meters {
    fn new() -> Self {
        Self {
            power: PackagePower::open(),
            cpu: None,
            gpu: Engine::list(DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS),
            npu: Engine::list(NPU),
            at: Instant::now(),
        }
    }
    fn sample(&mut self) -> Sample {
        let now = Instant::now();
        let elapsed = now.duration_since(self.at).as_secs_f64() * 1e6;
        self.at = now;
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        // SAFETY: GetCurrentProcess is a pseudo-handle; counters has the declared native size.
        let ram = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
        }
        .as_bool()
        .then_some(counters.WorkingSetSize);
        let old = self.cpu;
        self.cpu = cpu_times();
        let cpu = old
            .zip(self.cpu)
            .and_then(|((b0, t0), (b, t))| percent(b.checked_sub(b0)? as f64, t.checked_sub(t0)? as f64));
        let peak = |nodes: &mut [Engine]| {
            nodes
                .iter_mut()
                .filter_map(|engine| engine.busy(elapsed))
                .reduce(f64::max)
        };
        let gpu = peak(&mut self.gpu);
        let npu = peak(&mut self.npu);
        let package_watts = self.power.as_ref().and_then(PackagePower::watts);
        if elapsed > 4e6 {
            return Sample {
                ram,
                ..Default::default()
            };
        }
        Sample {
            ram,
            package_watts,
            cpu,
            gpu,
            npu,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_length_is_not_idle_and_utilization_is_bounded() {
        assert_eq!(percent(1., 0.), None);
        assert_eq!(percent(0., 3.), Some(0.));
        assert_eq!(percent(2., 4.), Some(50.));
        assert_eq!(percent(7., 4.), Some(100.));
    }
    #[test]
    #[ignore = "diagnostic for physical Windows adapters"]
    fn live_usage() {
        let mut meters = Meters::new();
        println!(
            "Snapdragon={} gpu engines={} npu engines={}",
            snapdragon(),
            meters.gpu.len(),
            meters.npu.len()
        );
        let initial = meters.sample();
        assert!(initial.cpu.is_none() && initial.gpu.is_none() && initial.npu.is_none());
        std::thread::sleep(Duration::from_millis(500));
        let sample = meters.sample();
        println!("{sample:?}");
        assert!(sample.ram.is_some() && sample.cpu.is_some());
    }
}
