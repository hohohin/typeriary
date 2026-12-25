//! Pinned upstream manifests for `ggml-org/llama.cpp` runtime builds and
//! preset text-only Qwen3.5 GGUF model weights.
//!
//! All URLs, byte sizes, and SHA-256 digests are verified upstream constants.

use serde::{Deserialize, Serialize};

pub const LLAMA_CPP_BUILD_TAG: &str = "b13368";
pub const LLAMA_CPP_VERSION: &str = "v1.2.0";
pub const LLAMA_CPP_LICENSE: &str = "MIT";
pub const DEFAULT_MODEL_PRESET: &str = "qwen3.5-9b";
pub const SMALL_MODEL_PRESET: &str = "qwen3.5-4b";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Cuda13_5,
    Cuda12_4,
    Vulkan,
    Cpu,
}

impl BackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cuda13_5 => "cuda-13.5",
            Self::Cuda12_4 => "cuda-12.4",
            Self::Vulkan => "vulkan",
            Self::Cpu => "cpu",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Cuda13_5 => "CUDA 13.5 (NVIDIA)",
            Self::Cuda12_4 => "CUDA 12.4 (NVIDIA)",
            Self::Vulkan => "Vulkan (GPU)",
            Self::Cpu => "CPU (x64)",
        }
    }

    pub const fn is_cuda(self) -> bool {
        matches!(self, Self::Cuda13_5 | Self::Cuda12_4)
    }

    pub const fn all() -> &'static [Self] {
        &[Self::Cuda13_5, Self::Cuda12_4, Self::Vulkan, Self::Cpu]
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cuda-13.5" | "cuda_13_5" | "cuda13.5" | "cuda13_5" => Ok(Self::Cuda13_5),
            "cuda-12.4" | "cuda_12_4" | "cuda12.4" | "cuda12_4" => Ok(Self::Cuda12_4),
            "vulkan" => Ok(Self::Vulkan),
            "cpu" => Ok(Self::Cpu),
            other => anyhow::bail!("未知后端类型：{other}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeArchive {
    pub filename: &'static str,
    pub url: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeManifest {
    pub build_tag: &'static str,
    pub version: &'static str,
    pub license: &'static str,
    pub backend: BackendKind,
    pub main_archive: RuntimeArchive,
    pub companion_archive: Option<RuntimeArchive>,
    pub required_exe: &'static str,
}

impl RuntimeManifest {
    pub const fn total_download_bytes(&self) -> u64 {
        let companion = match self.companion_archive {
            Some(a) => a.size_bytes,
            None => 0,
        };
        self.main_archive.size_bytes + companion
    }

    /// Conservative peak free disk space needed on target volume:
    /// archive downloads + extracted runtime (approx 2x archive) + safety buffer (128 MiB).
    pub const fn estimated_peak_bytes(&self) -> u64 {
        self.total_download_bytes() * 3 + 128 * 1024 * 1024
    }
}

pub const RUNTIME_MANIFESTS: &[RuntimeManifest] = &[
    RuntimeManifest {
        build_tag: LLAMA_CPP_BUILD_TAG,
        version: LLAMA_CPP_VERSION,
        license: LLAMA_CPP_LICENSE,
        backend: BackendKind::Cuda13_5,
        main_archive: RuntimeArchive {
            filename: "llama-b13368-bin-win-cuda-13.5-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/llama-b13368-bin-win-cuda-13.5-x64.zip",
            size_bytes: 229_711_961,
            sha256: "587ec596e095bfdfa796197e47a8cd7116e580bf654d853f46fa5dd6e4efe70e",
        },
        companion_archive: Some(RuntimeArchive {
            filename: "cudart-llama-bin-win-cuda-13.5-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/cudart-llama-bin-win-cuda-13.5-x64.zip",
            size_bytes: 426_314_199,
            sha256: "c2bf4cc202bfbaaa7a0b75f5082457c3811326947bb216059b72839d844e9cba",
        }),
        required_exe: "llama-server.exe",
    },
    RuntimeManifest {
        build_tag: LLAMA_CPP_BUILD_TAG,
        version: LLAMA_CPP_VERSION,
        license: LLAMA_CPP_LICENSE,
        backend: BackendKind::Cuda12_4,
        main_archive: RuntimeArchive {
            filename: "llama-b13368-bin-win-cuda-12.4-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/llama-b13368-bin-win-cuda-12.4-x64.zip",
            size_bytes: 389_543_210,
            sha256: "3295675782a69300436556f588fc56c3bd09200c6c9a259aca1114c0bcd56654",
        },
        companion_archive: Some(RuntimeArchive {
            filename: "cudart-llama-bin-win-cuda-12.4-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/cudart-llama-bin-win-cuda-12.4-x64.zip",
            size_bytes: 391_443_627,
            sha256: "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6",
        }),
        required_exe: "llama-server.exe",
    },
    RuntimeManifest {
        build_tag: LLAMA_CPP_BUILD_TAG,
        version: LLAMA_CPP_VERSION,
        license: LLAMA_CPP_LICENSE,
        backend: BackendKind::Vulkan,
        main_archive: RuntimeArchive {
            filename: "llama-b13368-bin-win-vulkan-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/llama-b13368-bin-win-vulkan-x64.zip",
            size_bytes: 30_696_248,
            sha256: "77549767d85ad0fa04d8c5823394baad7b24ee032e2f444b065c65d51e125a07",
        },
        companion_archive: None,
        required_exe: "llama-server.exe",
    },
    RuntimeManifest {
        build_tag: LLAMA_CPP_BUILD_TAG,
        version: LLAMA_CPP_VERSION,
        license: LLAMA_CPP_LICENSE,
        backend: BackendKind::Cpu,
        main_archive: RuntimeArchive {
            filename: "llama-b13368-bin-win-cpu-x64.zip",
            url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/llama-b13368-bin-win-cpu-x64.zip",
            size_bytes: 27_446_602,
            sha256: "6ddc1b22f4d41c191097cb1474e6ccc64d76f006c2b178cb04c61e64cddc103f",
        },
        companion_archive: None,
        required_exe: "llama-server.exe",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ModelDigest {
    pub source_label: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ModelManifest {
    pub id: &'static str,
    pub display_name: &'static str,
    pub architecture: &'static str,
    pub quantization: &'static str,
    pub local_filename: &'static str,
    pub primary_url: &'static str,
    pub primary_size_bytes: u64,
    pub primary_sha256: &'static str,
    pub compatible_digests: &'static [ModelDigest],
    pub license: &'static str,
    pub min_vram_bytes: u64,
    pub min_ram_bytes: u64,
    pub is_default: bool,
}

impl ModelManifest {
    /// Returns true if the given SHA-256 matches either the primary download
    /// or one of the recognized compatible text-only GGUF digests.
    pub fn matches_sha256(&self, sha256_hex: &str) -> bool {
        let needle = sha256_hex.trim();
        if self.primary_sha256.eq_ignore_ascii_case(needle) {
            return true;
        }
        self.compatible_digests
            .iter()
            .any(|d| d.sha256.eq_ignore_ascii_case(needle))
    }

    pub fn expected_size_for_sha256(&self, sha256_hex: &str) -> Option<u64> {
        let needle = sha256_hex.trim();
        if self.primary_sha256.eq_ignore_ascii_case(needle) {
            return Some(self.primary_size_bytes);
        }
        self.compatible_digests
            .iter()
            .find(|d| d.sha256.eq_ignore_ascii_case(needle))
            .map(|d| d.size_bytes)
    }

    /// Maximum known byte size across primary and compatible variants.
    pub fn max_known_size_bytes(&self) -> u64 {
        self.compatible_digests
            .iter()
            .fold(self.primary_size_bytes, |acc, d| acc.max(d.size_bytes))
    }

    /// Conservative peak free space needed when downloading/staging a model
    /// (file + staging buffer overhead).
    pub const fn estimated_peak_bytes(&self) -> u64 {
        self.primary_size_bytes + 256 * 1024 * 1024
    }
}

pub const MODEL_MANIFESTS: &[ModelManifest] = &[
    ModelManifest {
        id: DEFAULT_MODEL_PRESET,
        display_name: "Qwen3.5 9B (Q4_K_M · 默认)",
        architecture: "qwen35",
        quantization: "Q4_K_M",
        local_filename: "qwen3.5-9b-q4_k_m.gguf",
        primary_url: "https://huggingface.co/lmstudio-community/Qwen3.5-9B-GGUF/resolve/1379f25c6b505a3fc737bd7818cb09389cf807c1/Qwen3.5-9B-Q4_K_M.gguf",
        primary_size_bytes: 5_627_044_256,
        primary_sha256: "cd76ec205963b3b33350093e6904d9de16c4e666fd104e1f632d25c7f15f2a13",
        compatible_digests: &[
            ModelDigest {
                source_label: "Compatible Qwen3.5 9B Q4_K_M GGUF",
                size_bytes: 5_629_109_120,
                sha256: "02d45dc1cf451ba2475ac33b301c2dd8f985abe4c182ce04a1f2f5bf0260278d",
            },
            ModelDigest {
                source_label: "Unsloth Qwen3.5-9B-Q4_K_M.gguf",
                size_bytes: 5_680_522_464,
                sha256: "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8",
            },
        ],
        license: "Apache-2.0",
        // ~5.63 GB weights + KV cache + compute buffers
        min_vram_bytes: 7_500 * 1024 * 1024,
        min_ram_bytes: 16 * 1024 * 1024 * 1024,
        is_default: true,
    },
    ModelManifest {
        id: SMALL_MODEL_PRESET,
        display_name: "Qwen3.5 4B (Q4_K_M · 轻量)",
        architecture: "qwen35",
        quantization: "Q4_K_M",
        local_filename: "qwen3.5-4b-q4_k_m.gguf",
        primary_url: "https://huggingface.co/lmstudio-community/Qwen3.5-4B-GGUF/resolve/f9f88ac3e234be915e23811a6d28ea287bdb927e/Qwen3.5-4B-Q4_K_M.gguf",
        primary_size_bytes: 2_707_513_696,
        primary_sha256: "25082a7dd3776cc3c741c6347d3bd04523f05796607b3fbc32fa3a25dfa1418c",
        compatible_digests: &[ModelDigest {
            source_label: "Unsloth Qwen3.5-4B-Q4_K_M.gguf",
            size_bytes: 2_740_937_888,
            sha256: "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4",
        }],
        license: "Apache-2.0",
        min_vram_bytes: 4_000 * 1024 * 1024,
        min_ram_bytes: 8 * 1024 * 1024 * 1024,
        is_default: false,
    },
];

pub fn runtime_manifest(backend: BackendKind) -> &'static RuntimeManifest {
    RUNTIME_MANIFESTS
        .iter()
        .find(|m| m.backend == backend)
        .expect("all BackendKind variants have a pinned RuntimeManifest")
}

pub fn model_manifest(id: &str) -> Option<&'static ModelManifest> {
    let normalized = id.trim().to_ascii_lowercase();
    MODEL_MANIFESTS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(&normalized))
}

pub fn find_preset_by_sha256(sha256_hex: &str) -> Option<&'static ModelManifest> {
    MODEL_MANIFESTS
        .iter()
        .find(|m| m.matches_sha256(sha256_hex))
}

/// Returns the bounded fallback chain starting strictly after `current`.
pub fn fallback_chain_after(current: BackendKind) -> &'static [BackendKind] {
    match current {
        BackendKind::Cuda13_5 => &[BackendKind::Cuda12_4, BackendKind::Vulkan, BackendKind::Cpu],
        BackendKind::Cuda12_4 => &[BackendKind::Vulkan, BackendKind::Cpu],
        BackendKind::Vulkan => &[BackendKind::Cpu],
        BackendKind::Cpu => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_runtime_manifests_have_valid_sha256_hex() {
        for backend in BackendKind::all() {
            let m = runtime_manifest(*backend);
            assert_eq!(m.build_tag, "b13368");
            assert_eq!(m.version, "v1.2.0");
            assert_eq!(m.main_archive.sha256.len(), 64);
            assert!(m.main_archive.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(m.main_archive.size_bytes > 0);
            if let Some(c) = m.companion_archive {
                assert_eq!(c.sha256.len(), 64);
                assert!(c.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(c.size_bytes > 0);
            }
        }
    }

    #[test]
    fn pinned_model_digests_match_known_variants() {
        let m9 = model_manifest("qwen3.5-9b").unwrap();
        assert!(
            m9.matches_sha256("cd76ec205963b3b33350093e6904d9de16c4e666fd104e1f632d25c7f15f2a13")
        );
        assert!(
            m9.matches_sha256("02d45dc1cf451ba2475ac33b301c2dd8f985abe4c182ce04a1f2f5bf0260278d")
        );
        assert!(
            m9.matches_sha256("03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8")
        );
        assert!(
            !m9.matches_sha256("0000000000000000000000000000000000000000000000000000000000000000")
        );
        assert_eq!(
            find_preset_by_sha256(
                "00FE7986FF5F6B463E62455821146049DB6F9313603938A70800D1FB69EF11A4"
            )
            .map(|m| m.id),
            Some("qwen3.5-4b")
        );
    }

    #[test]
    fn fallback_order_is_strictly_bounded() {
        assert_eq!(
            fallback_chain_after(BackendKind::Cuda13_5),
            &[BackendKind::Cuda12_4, BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert_eq!(
            fallback_chain_after(BackendKind::Cuda12_4),
            &[BackendKind::Vulkan, BackendKind::Cpu]
        );
        assert_eq!(
            fallback_chain_after(BackendKind::Vulkan),
            &[BackendKind::Cpu]
        );
        assert_eq!(fallback_chain_after(BackendKind::Cpu), &[]);
    }
}
