//! Hardware detection and backend/model recommendation (RFC-001 §3.2).
//!
//! Uses 64-bit DXGI (`IDXGIAdapter1::GetDesc1().DedicatedVideoMemory`) instead
//! of WMI `AdapterRAM` (which truncates VRAM >= 4 GiB to 4_293_918_720 bytes).
//! Dynamically loads `nvml.dll` for CUDA driver version / compute capability /
//! live VRAM info, and `vulkan-1.dll` to confirm at least one non-CPU Vulkan
//! physical device exists (loader presence alone is never sufficient).

use serde::{Deserialize, Serialize};

use crate::local_llm::manifests::{
    BackendKind, DEFAULT_MODEL_PRESET, SMALL_MODEL_PRESET, fallback_chain_after, model_manifest,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_vram_bytes: u64,
    pub shared_system_memory_bytes: u64,
    pub is_nvidia: bool,
    pub cuda_compute_capability: Option<(u32, u32)>,
    pub nvml_free_vram_bytes: Option<u64>,
}

impl GpuInfo {
    /// Returns true for NVIDIA Blackwell (RTX 50-series, sm_120 / major >= 12)
    /// which requires CUDA 13.5 runtime support.
    pub fn is_blackwell_or_newer(&self) -> bool {
        self.is_nvidia
            && (self
                .cuda_compute_capability
                .is_some_and(|(major, _)| major >= 12)
                || self.name.to_ascii_uppercase().contains("RTX 50"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareReport {
    pub total_ram_bytes: Option<u64>,
    pub avail_ram_bytes: Option<u64>,
    pub cpu_avx2: bool,
    pub gpus: Vec<GpuInfo>,
    pub cuda_driver_version: Option<i32>,
    pub cuda_driver_major: Option<u32>,
    pub cuda_driver_minor: Option<u32>,
    pub nvml_available: bool,
    pub vulkan_loader_present: bool,
    pub vulkan_non_cpu_devices: Vec<String>,
    pub vulkan_available: bool,
    pub diagnostics: Vec<String>,
}

impl HardwareReport {
    pub fn best_nvidia_gpu(&self) -> Option<&GpuInfo> {
        self.gpus
            .iter()
            .filter(|g| g.is_nvidia)
            .max_by_key(|g| g.dedicated_vram_bytes)
    }

    pub fn best_gpu(&self) -> Option<&GpuInfo> {
        self.gpus.iter().max_by_key(|g| g.dedicated_vram_bytes)
    }

    pub fn best_dedicated_vram_bytes(&self) -> u64 {
        self.best_gpu().map_or(0, |g| g.dedicated_vram_bytes)
    }

    pub fn cuda_driver_string(&self) -> Option<String> {
        match (self.cuda_driver_major, self.cuda_driver_minor) {
            (Some(maj), Some(min)) => Some(format!("{maj}.{min}")),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareRecommendation {
    pub recommended_backend: BackendKind,
    pub backend_reason: String,
    pub fallback_backends: Vec<BackendKind>,
    pub recommended_model_id: String,
    pub model_reason: String,
    pub warnings: Vec<String>,
    pub cpu_supported: bool,
}

/// Formats an NVIDIA GPU display label without duplicating the `"NVIDIA "` prefix.
pub fn format_nvidia_gpu_label(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "NVIDIA GPU".into();
    }
    let has_nvidia_prefix = trimmed
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("nvidia"))
        && trimmed.get(6..).is_some_and(|rest| {
            rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace)
        });
    if has_nvidia_prefix {
        trimmed.to_owned()
    } else {
        format!("NVIDIA {trimmed}")
    }
}

/// Evaluates a hardware snapshot into a backend + model preset recommendation.
///
/// If `existing_model_id` is supplied and matches a known preset, it is
/// preserved rather than silently downgraded; if hardware looks tight, an
/// actionable warning is emitted instead (RFC-001 §3.2).
pub fn recommend_for_hardware(
    report: &HardwareReport,
    existing_model_id: Option<&str>,
) -> HardwareRecommendation {
    let mut warnings = report.diagnostics.clone();

    // 1. Select preferred runtime backend: CUDA 13.5 / 12.4 -> Vulkan -> CPU
    let nvidia = report.best_nvidia_gpu();
    let needs_cuda_13 = nvidia.is_some_and(GpuInfo::is_blackwell_or_newer);
    let (recommended_backend, backend_reason) = if let Some(gpu) = nvidia {
        let label = format_nvidia_gpu_label(&gpu.name);
        match report.cuda_driver_version {
            Some(ver) if ver >= 13_050 => (
                BackendKind::Cuda13_5,
                format!(
                    "检测到 {label}（显存 {:.1} GiB），驱动支持 CUDA {}，优先使用 CUDA 13.5 加速",
                    bytes_to_gib(gpu.dedicated_vram_bytes),
                    report
                        .cuda_driver_string()
                        .unwrap_or_else(|| "13.5+".into())
                ),
            ),
            Some(ver) if (13_000..13_050).contains(&ver) && needs_cuda_13 => (
                BackendKind::Cuda13_5,
                format!(
                    "检测到 {label}（显存 {:.1} GiB），驱动为 CUDA {}，通过 CUDA 13 次版本兼容启用 CUDA 13.5 加速",
                    bytes_to_gib(gpu.dedicated_vram_bytes),
                    report.cuda_driver_string().unwrap_or_else(|| "13.x".into())
                ),
            ),
            Some(ver) if (12_040..13_050).contains(&ver) && !needs_cuda_13 => (
                BackendKind::Cuda12_4,
                format!(
                    "检测到 {label}（显存 {:.1} GiB），驱动支持 CUDA {}，使用原生匹配的 CUDA 12.4 加速",
                    bytes_to_gib(gpu.dedicated_vram_bytes),
                    report
                        .cuda_driver_string()
                        .unwrap_or_else(|| "12.4+".into())
                ),
            ),
            Some(ver) if needs_cuda_13 && ver < 13_000 => {
                warnings.push(format!(
                    "{label} 为 Blackwell/新架构（sm_120），需要 CUDA 13+ 驱动；当前驱动为 CUDA {}，请升级驱动以启用 CUDA 13.5",
                    report.cuda_driver_string().unwrap_or_default()
                ));
                fallback_non_cuda(report)
            }
            _ => {
                if !report.nvml_available {
                    warnings.push(
                        "检测到 NVIDIA 显卡但未能加载 NVML 驱动接口，无法确认 CUDA 版本，尝试回退到 Vulkan/CPU".into(),
                    );
                } else {
                    warnings.push(
                        "NVIDIA 驱动支持的 CUDA 版本低于 12.4，建议升级显卡驱动以启用 CUDA 加速"
                            .into(),
                    );
                }
                fallback_non_cuda(report)
            }
        }
    } else {
        fallback_non_cuda(report)
    };

    let cpu_supported = report.cpu_avx2;
    if recommended_backend == BackendKind::Cpu && !cpu_supported {
        warnings
            .push("CPU 未检测到 AVX2 指令集，推理速度可能非常慢或不受预编译 CPU 运行时支持".into());
    }

    // 2. Select recommended model preset (9B vs 4B) considering VRAM, RAM, KV cache & buffer headroom.
    let model_9b = model_manifest(DEFAULT_MODEL_PRESET).expect("9B preset exists");
    let model_4b = model_manifest(SMALL_MODEL_PRESET).expect("4B preset exists");

    let best_vram = match recommended_backend {
        BackendKind::Cuda13_5 | BackendKind::Cuda12_4 => {
            nvidia.map_or(0, |g| g.dedicated_vram_bytes)
        }
        BackendKind::Vulkan => report.best_dedicated_vram_bytes(),
        BackendKind::Cpu => 0,
    };
    let total_ram = report.total_ram_bytes.unwrap_or(0);
    let avail_ram = report.avail_ram_bytes.unwrap_or(0);

    let can_fit_9b = best_vram >= model_9b.min_vram_bytes
        || (total_ram >= model_9b.min_ram_bytes && avail_ram >= 10 * 1024 * 1024 * 1024);
    let can_fit_4b = best_vram >= model_4b.min_vram_bytes || total_ram >= model_4b.min_ram_bytes;

    let (recommended_model_id, model_reason) = if let Some(existing) =
        existing_model_id.and_then(model_manifest)
    {
        if existing.id == DEFAULT_MODEL_PRESET && !can_fit_9b {
            warnings.push(format!(
                "当前已选 {}，但可用显存 {:.1} GiB / 系统内存 {:.1} GiB 偏紧（含上下文与推理缓冲）。可尝试关闭占用显存的应用、减小上下文，或手动改选 qwen3.5-4b",
                existing.id,
                bytes_to_gib(best_vram),
                bytes_to_gib(total_ram),
            ));
        }
        (
            existing.id.to_owned(),
            format!("沿用用户已选择的预设模型 {}", existing.display_name),
        )
    } else if can_fit_9b {
        let detail = if best_vram >= model_9b.min_vram_bytes {
            format!(
                "独立显存 {:.1} GiB 足够容纳 9B 权重与上下文缓冲",
                bytes_to_gib(best_vram)
            )
        } else {
            format!(
                "系统内存 {:.1} GiB（当前可用 {:.1} GiB）可运行 9B",
                bytes_to_gib(total_ram),
                bytes_to_gib(avail_ram)
            )
        };
        (
            DEFAULT_MODEL_PRESET.to_owned(),
            format!("推荐 Qwen3.5 9B Q4_K_M（翻译与复盘质量基线）：{detail}"),
        )
    } else {
        if !can_fit_4b {
            warnings.push(format!(
                "设备显存 {:.1} GiB / 内存 {:.1} GiB 较低，即使运行 4B 也可能紧张，建议关闭后台程序或接入外部本机/云端服务",
                bytes_to_gib(best_vram),
                bytes_to_gib(total_ram),
            ));
        }
        (
            SMALL_MODEL_PRESET.to_owned(),
            format!(
                "推荐 Qwen3.5 4B Q4_K_M：当前独立显存 {:.1} GiB、系统内存 {:.1} GiB（可用 {:.1} GiB），更适合轻量流畅运行",
                bytes_to_gib(best_vram),
                bytes_to_gib(total_ram),
                bytes_to_gib(avail_ram)
            ),
        )
    };

    let fallback_backends = fallback_chain_after(recommended_backend)
        .iter()
        .copied()
        .filter(|b| match b {
            BackendKind::Vulkan => report.vulkan_available,
            BackendKind::Cpu => true,
            BackendKind::Cuda12_4 => {
                !needs_cuda_13 && report.cuda_driver_version.is_some_and(|v| v >= 12_040)
            }
            BackendKind::Cuda13_5 => false,
        })
        .collect();

    HardwareRecommendation {
        recommended_backend,
        backend_reason,
        fallback_backends,
        recommended_model_id,
        model_reason,
        warnings,
        cpu_supported,
    }
}

fn fallback_non_cuda(report: &HardwareReport) -> (BackendKind, String) {
    if report.vulkan_available {
        let dev = report
            .vulkan_non_cpu_devices
            .first()
            .cloned()
            .unwrap_or_else(|| "GPU".into());
        (
            BackendKind::Vulkan,
            format!("检测到可用 Vulkan GPU 设备（{dev}），使用 Vulkan 后端加速"),
        )
    } else {
        let reason = if report.vulkan_loader_present {
            "虽存在 Vulkan Loader，但未枚举到非 CPU 的可用 GPU 设备，回退到 CPU 后端".into()
        } else {
            "未检测到兼容的 CUDA 或 Vulkan GPU 设备，回退到 CPU 后端".into()
        };
        (BackendKind::Cpu, reason)
    }
}

pub fn bytes_to_gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

pub fn detect_hardware() -> HardwareReport {
    let mut diagnostics = Vec::new();
    let (total_ram_bytes, avail_ram_bytes) = detect_system_memory();
    let cpu_avx2 = detect_cpu_avx2();

    #[cfg(windows)]
    let (mut gpus, dxgi_err) = win::enumerate_dxgi_gpus();
    #[cfg(windows)]
    if let Some(err) = dxgi_err {
        diagnostics.push(format!("DXGI 枚举显卡失败：{err}"));
    }
    #[cfg(not(windows))]
    let mut gpus: Vec<GpuInfo> = Vec::new();

    #[cfg(windows)]
    let nvml = win::probe_nvml();
    #[cfg(not(windows))]
    let nvml = NvmlProbeResult::default();

    if let Some(err) = &nvml.error {
        diagnostics.push(format!("NVML 探测：{err}"));
    }

    // Merge NVML memory / compute capability into matching NVIDIA DXGI entries.
    for nv in &nvml.devices {
        if let Some(existing) = gpus.iter_mut().find(|g| {
            g.is_nvidia
                && (g.name.eq_ignore_ascii_case(&nv.name)
                    || g.name
                        .to_ascii_lowercase()
                        .contains(&nv.name.to_ascii_lowercase())
                    || nv
                        .name
                        .to_ascii_lowercase()
                        .contains(&g.name.to_ascii_lowercase()))
        }) {
            if nv.total_bytes > existing.dedicated_vram_bytes {
                existing.dedicated_vram_bytes = nv.total_bytes;
            }
            existing.nvml_free_vram_bytes = Some(nv.free_bytes);
            if nv.compute_capability.is_some() {
                existing.cuda_compute_capability = nv.compute_capability;
            }
        } else {
            gpus.push(GpuInfo {
                name: nv.name.clone(),
                vendor_id: NVIDIA_VENDOR_ID,
                device_id: 0,
                dedicated_vram_bytes: nv.total_bytes,
                shared_system_memory_bytes: 0,
                is_nvidia: true,
                cuda_compute_capability: nv.compute_capability,
                nvml_free_vram_bytes: Some(nv.free_bytes),
            });
        }
    }

    let (cuda_driver_major, cuda_driver_minor) = match nvml.cuda_driver_version {
        Some(v) if v > 0 => (Some((v / 1000) as u32), Some(((v % 1000) / 10) as u32)),
        _ => (None, None),
    };

    #[cfg(windows)]
    let vulkan = win::probe_vulkan();
    #[cfg(not(windows))]
    let vulkan = VulkanProbeResult::default();
    if let Some(err) = &vulkan.error {
        diagnostics.push(format!("Vulkan 探测：{err}"));
    }

    HardwareReport {
        total_ram_bytes,
        avail_ram_bytes,
        cpu_avx2,
        gpus,
        cuda_driver_version: nvml.cuda_driver_version,
        cuda_driver_major,
        cuda_driver_minor,
        nvml_available: nvml.available,
        vulkan_loader_present: vulkan.loader_present,
        vulkan_non_cpu_devices: vulkan.non_cpu_devices,
        vulkan_available: vulkan.available,
        diagnostics,
    }
}

pub const NVIDIA_VENDOR_ID: u32 = 0x10DE;

#[derive(Default)]
struct NvmlDeviceInfo {
    name: String,
    total_bytes: u64,
    free_bytes: u64,
    compute_capability: Option<(u32, u32)>,
}

#[derive(Default)]
struct NvmlProbeResult {
    available: bool,
    cuda_driver_version: Option<i32>,
    devices: Vec<NvmlDeviceInfo>,
    error: Option<String>,
}

#[derive(Default)]
struct VulkanProbeResult {
    loader_present: bool,
    available: bool,
    non_cpu_devices: Vec<String>,
    error: Option<String>,
}

fn detect_cpu_avx2() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

fn detect_system_memory() -> (Option<u64>, Option<u64>) {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
        }

        let mut status = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            ..Default::default()
        };
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok != 0 {
            return (Some(status.ull_total_phys), Some(status.ull_avail_phys));
        }
    }
    (None, None)
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        env,
        ffi::{CStr, c_char, c_void},
        os::windows::ffi::OsStrExt,
        path::PathBuf,
        ptr,
    };
    use windows::{
        Win32::{
            Foundation::{FreeLibrary, HMODULE},
            Graphics::Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
            },
            System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        },
        core::{PCSTR, PCWSTR, w},
    };

    struct LibraryGuard(HMODULE);
    impl Drop for LibraryGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    pub(super) fn enumerate_dxgi_gpus() -> (Vec<GpuInfo>, Option<String>) {
        let mut out = Vec::new();
        let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
            Ok(f) => f,
            Err(err) => return (out, Some(err.to_string())),
        };

        let mut index = 0u32;
        loop {
            let adapter = match unsafe { factory.EnumAdapters1(index) } {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            index += 1;

            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };

            // Skip software adapters (e.g. Microsoft Basic Render Driver).
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            // DedicatedVideoMemory is 64-bit `usize` on x64 (never truncated at 4 GiB).
            let dedicated_vram_bytes = desc.DedicatedVideoMemory as u64;
            // Skip 0-VRAM virtual display adapters.
            if dedicated_vram_bytes == 0 {
                continue;
            }

            let nul = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..nul])
                .trim()
                .to_owned();

            out.push(GpuInfo {
                name,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_vram_bytes,
                shared_system_memory_bytes: desc.SharedSystemMemory as u64,
                is_nvidia: desc.VendorId == NVIDIA_VENDOR_ID,
                cuda_compute_capability: None,
                nvml_free_vram_bytes: None,
            });
        }
        (out, None)
    }

    #[repr(C)]
    #[derive(Default)]
    struct NvmlMemory {
        total: u64,
        free: u64,
        used: u64,
    }

    pub(super) fn probe_nvml() -> NvmlProbeResult {
        let lib = unsafe { LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .or_else(|_| {
                let fallback = env::var_os("ProgramFiles")
                    .map(|p| PathBuf::from(p).join(r"NVIDIA Corporation\NVSMI\nvml.dll"))
                    .unwrap_or_else(|| {
                        PathBuf::from(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll")
                    });
                let wide: Vec<u16> = fallback.as_os_str().encode_wide().chain([0]).collect();
                unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            });
        let Ok(hmod) = lib else {
            return NvmlProbeResult::default();
        };
        let _guard = LibraryGuard(hmod);

        unsafe {
            let Some(init_fn) = get_proc::<unsafe extern "C" fn() -> i32>(hmod, b"nvmlInit_v2\0")
            else {
                return NvmlProbeResult {
                    error: Some("nvml.dll 缺少 nvmlInit_v2".into()),
                    ..Default::default()
                };
            };
            let shutdown_fn = get_proc::<unsafe extern "C" fn() -> i32>(hmod, b"nvmlShutdown\0");
            if init_fn() != 0 {
                return NvmlProbeResult {
                    error: Some("nvmlInit_v2 返回失败".into()),
                    ..Default::default()
                };
            }

            let mut result = NvmlProbeResult {
                available: true,
                ..Default::default()
            };

            if let Some(cuda_ver_fn) = get_proc::<unsafe extern "C" fn(*mut i32) -> i32>(
                hmod,
                b"nvmlSystemGetCudaDriverVersion_v2\0",
            ) {
                let mut ver = 0i32;
                if cuda_ver_fn(&mut ver) == 0 && ver > 0 {
                    result.cuda_driver_version = Some(ver);
                }
            }

            if let (Some(count_fn), Some(handle_fn)) = (
                get_proc::<unsafe extern "C" fn(*mut u32) -> i32>(hmod, b"nvmlDeviceGetCount_v2\0"),
                get_proc::<unsafe extern "C" fn(u32, *mut *mut c_void) -> i32>(
                    hmod,
                    b"nvmlDeviceGetHandleByIndex_v2\0",
                ),
            ) {
                let mem_fn = get_proc::<unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32>(
                    hmod,
                    b"nvmlDeviceGetMemoryInfo\0",
                );
                let name_fn = get_proc::<unsafe extern "C" fn(*mut c_void, *mut c_char, u32) -> i32>(
                    hmod,
                    b"nvmlDeviceGetName\0",
                );
                let cc_fn = get_proc::<unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> i32>(
                    hmod,
                    b"nvmlDeviceGetCudaComputeCapability\0",
                );

                let mut count = 0u32;
                if count_fn(&mut count) == 0 {
                    for i in 0..count.min(16) {
                        let mut dev: *mut c_void = ptr::null_mut();
                        if handle_fn(i, &mut dev) != 0 || dev.is_null() {
                            continue;
                        }
                        let mut info = NvmlDeviceInfo::default();
                        if let Some(f) = name_fn {
                            let mut buf = [0 as c_char; 96];
                            if f(dev, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                                info.name = CStr::from_ptr(buf.as_ptr())
                                    .to_string_lossy()
                                    .trim()
                                    .to_owned();
                            }
                        }
                        if let Some(f) = mem_fn {
                            let mut mem = NvmlMemory::default();
                            if f(dev, &mut mem) == 0 {
                                info.total_bytes = mem.total;
                                info.free_bytes = mem.free;
                            }
                        }
                        if let Some(f) = cc_fn {
                            let (mut maj, mut min) = (0i32, 0i32);
                            if f(dev, &mut maj, &mut min) == 0 && maj >= 0 && min >= 0 {
                                info.compute_capability = Some((maj as u32, min as u32));
                            }
                        }
                        result.devices.push(info);
                    }
                }
            }

            if let Some(shutdown) = shutdown_fn {
                let _ = shutdown();
            }
            result
        }
    }

    #[repr(C)]
    struct VkApplicationInfo {
        s_type: i32,
        p_next: *const c_void,
        p_application_name: *const c_char,
        application_version: u32,
        p_engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }

    #[repr(C)]
    struct VkInstanceCreateInfo {
        s_type: i32,
        p_next: *const c_void,
        flags: u32,
        p_application_info: *const VkApplicationInfo,
        enabled_layer_count: u32,
        pp_enabled_layer_names: *const *const c_char,
        enabled_extension_count: u32,
        pp_enabled_extension_names: *const *const c_char,
    }

    const VK_STRUCTURE_TYPE_APPLICATION_INFO: i32 = 0;
    const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: i32 = 1;
    const VK_PHYSICAL_DEVICE_TYPE_CPU: u32 = 4;
    const VK_API_VERSION_1_0: u32 = 1 << 22;

    pub(super) fn probe_vulkan() -> VulkanProbeResult {
        let Ok(hmod) =
            (unsafe { LoadLibraryExW(w!("vulkan-1.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) })
        else {
            return VulkanProbeResult::default();
        };
        let _guard = LibraryGuard(hmod);

        let mut res = VulkanProbeResult {
            loader_present: true,
            ..Default::default()
        };

        unsafe {
            let (Some(create_fn), Some(destroy_fn), Some(enum_fn), Some(props_fn)) = (
                get_proc::<
                    unsafe extern "C" fn(
                        *const VkInstanceCreateInfo,
                        *const c_void,
                        *mut *mut c_void,
                    ) -> i32,
                >(hmod, b"vkCreateInstance\0"),
                get_proc::<unsafe extern "C" fn(*mut c_void, *const c_void)>(
                    hmod,
                    b"vkDestroyInstance\0",
                ),
                get_proc::<unsafe extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32>(
                    hmod,
                    b"vkEnumeratePhysicalDevices\0",
                ),
                get_proc::<unsafe extern "C" fn(*mut c_void, *mut u8)>(
                    hmod,
                    b"vkGetPhysicalDeviceProperties\0",
                ),
            ) else {
                res.error = Some("vulkan-1.dll 缺少必要入口函数".into());
                return res;
            };

            let app_info = VkApplicationInfo {
                s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
                p_next: ptr::null(),
                p_application_name: c"typeriary".as_ptr().cast(),
                application_version: 1,
                p_engine_name: c"typeriary".as_ptr().cast(),
                engine_version: 1,
                api_version: VK_API_VERSION_1_0,
            };
            let create_info = VkInstanceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                p_application_info: &app_info,
                enabled_layer_count: 0,
                pp_enabled_layer_names: ptr::null(),
                enabled_extension_count: 0,
                pp_enabled_extension_names: ptr::null(),
            };
            let mut instance: *mut c_void = ptr::null_mut();
            let create_rc = create_fn(&create_info, ptr::null(), &mut instance);
            if create_rc != 0 || instance.is_null() {
                res.error = Some(format!("vkCreateInstance 失败（{create_rc}）"));
                return res;
            }

            let mut count = 0u32;
            if enum_fn(instance, &mut count, ptr::null_mut()) == 0 && count > 0 {
                let mut devices = vec![ptr::null_mut::<c_void>(); count.min(32) as usize];
                let mut actual = devices.len() as u32;
                let rc = enum_fn(instance, &mut actual, devices.as_mut_ptr());
                if rc == 0 || rc == 5
                /* VK_INCOMPLETE */
                {
                    for dev in devices.into_iter().take(actual as usize) {
                        if dev.is_null() {
                            continue;
                        }
                        // VkPhysicalDeviceProperties is ~824 bytes; allocate generous aligned buffer.
                        let mut props = vec![0u8; 1024];
                        props_fn(dev, props.as_mut_ptr());
                        // Layout: apiVersion(0..4), driverVersion(4..8), vendorID(8..12),
                        // deviceID(12..16), deviceType(16..20), deviceName(20..276).
                        let dev_type = u32::from_ne_bytes(props[16..20].try_into().unwrap());
                        if dev_type != VK_PHYSICAL_DEVICE_TYPE_CPU {
                            let name_slice = &props[20..276];
                            let nul = name_slice
                                .iter()
                                .position(|&b| b == 0)
                                .unwrap_or(name_slice.len());
                            let name = String::from_utf8_lossy(&name_slice[..nul])
                                .trim()
                                .to_owned();
                            res.non_cpu_devices.push(if name.is_empty() {
                                format!("Vulkan GPU (type={dev_type})")
                            } else {
                                name
                            });
                        }
                    }
                }
            }

            destroy_fn(instance, ptr::null());
        }

        res.available = !res.non_cpu_devices.is_empty();
        res
    }

    unsafe fn get_proc<T: Copy>(hmod: HMODULE, name_nul: &'static [u8]) -> Option<T> {
        let sym = unsafe { GetProcAddress(hmod, PCSTR(name_nul.as_ptr())) }?;
        Some(unsafe { std::mem::transmute_copy(&sym) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_report() -> HardwareReport {
        HardwareReport {
            total_ram_bytes: Some(32 * 1024 * 1024 * 1024),
            avail_ram_bytes: Some(20 * 1024 * 1024 * 1024),
            cpu_avx2: true,
            gpus: vec![],
            cuda_driver_version: None,
            cuda_driver_major: None,
            cuda_driver_minor: None,
            nvml_available: false,
            vulkan_loader_present: false,
            vulkan_non_cpu_devices: vec![],
            vulkan_available: false,
            diagnostics: vec![],
        }
    }

    #[test]
    fn formats_nvidia_gpu_label_without_duplicating_prefix() {
        assert_eq!(
            format_nvidia_gpu_label("NVIDIA GeForce RTX 5080"),
            "NVIDIA GeForce RTX 5080"
        );
        assert_eq!(
            format_nvidia_gpu_label("  nvidia GeForce RTX 5080  "),
            "nvidia GeForce RTX 5080"
        );
        assert_eq!(
            format_nvidia_gpu_label("GeForce RTX 4070"),
            "NVIDIA GeForce RTX 4070"
        );
        assert_eq!(format_nvidia_gpu_label(""), "NVIDIA GPU");
        assert_eq!(format_nvidia_gpu_label("   \t  "), "NVIDIA GPU");
        assert_eq!(format_nvidia_gpu_label("NVIDIA"), "NVIDIA");
    }

    #[test]
    fn prefers_cuda_13_5_for_blackwell_on_13_3_with_minor_compat_and_skips_12_4() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(13_030);
        r.cuda_driver_major = Some(13);
        r.cuda_driver_minor = Some(3);
        r.vulkan_available = true;
        r.vulkan_non_cpu_devices = vec!["RTX 5080".into()];
        r.gpus.push(GpuInfo {
            name: "NVIDIA GeForce RTX 5080".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0x2C02,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 16 * 1024 * 1024 * 1024,
            is_nvidia: true,
            cuda_compute_capability: Some((12, 0)),
            nvml_free_vram_bytes: Some(15 * 1024 * 1024 * 1024),
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cuda13_5);
        assert_eq!(rec.recommended_model_id, "qwen3.5-9b");
        assert_eq!(
            rec.fallback_backends,
            vec![BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert!(rec.backend_reason.contains("NVIDIA GeForce RTX 5080"));
        assert!(!rec.backend_reason.contains("NVIDIA NVIDIA"));
        assert!(rec.backend_reason.contains("次版本兼容"));
    }

    #[test]
    fn pre_blackwell_on_cuda_13_3_uses_native_cuda_12_4() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(13_030);
        r.cuda_driver_major = Some(13);
        r.cuda_driver_minor = Some(3);
        r.vulkan_available = true;
        r.gpus.push(GpuInfo {
            name: "GeForce RTX 4070".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0x2786,
            dedicated_vram_bytes: 12 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 16 * 1024 * 1024 * 1024,
            is_nvidia: true,
            cuda_compute_capability: Some((8, 9)),
            nvml_free_vram_bytes: None,
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cuda12_4);
        assert_eq!(
            rec.fallback_backends,
            vec![BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert!(rec.backend_reason.contains("NVIDIA GeForce RTX 4070"));
        assert!(rec.backend_reason.contains("原生匹配"));
    }

    #[test]
    fn pre_blackwell_on_cuda_13_5_uses_cuda_13_5_with_cuda_12_4_fallback() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(13_050);
        r.cuda_driver_major = Some(13);
        r.cuda_driver_minor = Some(5);
        r.vulkan_available = true;
        r.gpus.push(GpuInfo {
            name: "NVIDIA GeForce RTX 4070".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0x2786,
            dedicated_vram_bytes: 12 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 16 * 1024 * 1024 * 1024,
            is_nvidia: true,
            cuda_compute_capability: Some((8, 9)),
            nvml_free_vram_bytes: None,
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cuda13_5);
        assert_eq!(
            rec.fallback_backends,
            vec![BackendKind::Cuda12_4, BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert!(!rec.backend_reason.contains("NVIDIA NVIDIA"));
    }

    #[test]
    fn prefers_cuda_13_5_for_blackwell_and_high_vram_9b() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(13_050);
        r.cuda_driver_major = Some(13);
        r.cuda_driver_minor = Some(5);
        r.vulkan_available = true;
        r.vulkan_non_cpu_devices = vec!["RTX 5080".into()];
        r.gpus.push(GpuInfo {
            name: "NVIDIA GeForce RTX 5080".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0x2C02,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024, // 16 GiB (>4 GiB, never truncated)
            shared_system_memory_bytes: 16 * 1024 * 1024 * 1024,
            is_nvidia: true,
            cuda_compute_capability: Some((12, 0)),
            nvml_free_vram_bytes: Some(15 * 1024 * 1024 * 1024),
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cuda13_5);
        assert_eq!(rec.recommended_model_id, "qwen3.5-9b");
        assert_eq!(
            rec.fallback_backends,
            vec![BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert!(!rec.backend_reason.contains("NVIDIA NVIDIA"));
    }

    #[test]
    fn selects_cuda_12_4_for_older_cuda_12_driver() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(12_060);
        r.cuda_driver_major = Some(12);
        r.cuda_driver_minor = Some(6);
        r.gpus.push(GpuInfo {
            name: "NVIDIA GeForce RTX 4070".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0x2786,
            dedicated_vram_bytes: 12 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 16 * 1024 * 1024 * 1024,
            is_nvidia: true,
            cuda_compute_capability: Some((8, 9)),
            nvml_free_vram_bytes: None,
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cuda12_4);
        assert_eq!(rec.recommended_model_id, "qwen3.5-9b");
    }

    #[test]
    fn blackwell_with_old_cuda_12_driver_warns_and_falls_back_to_vulkan() {
        let mut r = base_report();
        r.nvml_available = true;
        r.cuda_driver_version = Some(12_060);
        r.cuda_driver_major = Some(12);
        r.cuda_driver_minor = Some(6);
        r.vulkan_available = true;
        r.vulkan_non_cpu_devices = vec!["RTX 5070".into()];
        r.gpus.push(GpuInfo {
            name: "NVIDIA GeForce RTX 5070".into(),
            vendor_id: NVIDIA_VENDOR_ID,
            device_id: 0,
            dedicated_vram_bytes: 12 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 0,
            is_nvidia: true,
            cuda_compute_capability: Some((12, 0)),
            nvml_free_vram_bytes: None,
        });

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Vulkan);
        assert!(rec.warnings.iter().any(|w| w.contains("CUDA 13")));
        assert!(rec.warnings.iter().all(|w| !w.contains("NVIDIA NVIDIA")));
    }

    #[test]
    fn vulkan_loader_without_gpu_falls_back_to_cpu_and_low_ram_suggests_4b() {
        let mut r = base_report();
        r.total_ram_bytes = Some(8 * 1024 * 1024 * 1024);
        r.avail_ram_bytes = Some(5 * 1024 * 1024 * 1024);
        r.vulkan_loader_present = true;
        r.vulkan_available = false;

        let rec = recommend_for_hardware(&r, None);
        assert_eq!(rec.recommended_backend, BackendKind::Cpu);
        assert_eq!(rec.recommended_model_id, "qwen3.5-4b");

        // Existing user selection of 9B is preserved with a warning, never silently downgraded.
        let rec_keep = recommend_for_hardware(&r, Some("qwen3.5-9b"));
        assert_eq!(rec_keep.recommended_model_id, "qwen3.5-9b");
        assert!(!rec_keep.warnings.is_empty());
    }

    #[test]
    fn live_detect_hardware_does_not_panic() {
        let r = detect_hardware();
        let rec = recommend_for_hardware(&r, None);
        assert!(!rec.backend_reason.is_empty());
        assert!(!rec.model_reason.is_empty());
    }
}
