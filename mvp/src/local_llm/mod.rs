//! Builtin local LLM management, hardware detection, verified installation,
//! on-demand `llama-server` lifecycle, and external local `/v1` discovery/control
//! (RFC-001 §2.1, §2.2, §3, §4, §5.2).

pub mod external;
pub mod gguf;
pub mod hardware;
pub mod install;
pub mod manifests;
pub mod runtime;

pub use hardware::format_nvidia_gpu_label;
pub use manifests::{
    BackendKind, DEFAULT_MODEL_PRESET, LLAMA_CPP_BUILD_TAG, LLAMA_CPP_VERSION, ModelDigest,
    ModelManifest, RuntimeArchive, RuntimeManifest,
};
pub use runtime::{
    FallbackDownloadRequired, FallbackLaunchRequest, FallbackNotice, acquire_or_start_with_fallback,
};
