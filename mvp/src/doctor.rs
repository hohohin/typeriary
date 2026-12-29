use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Serialize;
use typeriary_poc_capture_win::adapter::Adapters;
use typeriary_poc_privacy_gateway::{queue::QueueV2, vault::Vault};

use crate::{
    config::{BackendMode, GuiConfig, existing_vault_key, vault_key_storage_status},
    local_llm::{
        external::{self, CapacityDecision, ServiceReachability},
        hardware::{self, HardwareReport},
        install::{self, LlmPaths},
        manifests::{self, BackendKind},
        runtime::{self, HealthStatus},
    },
    net_util::{OfflineEndpointKind, classify_endpoint_offline},
    store::MemoryStore,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub summary: String,
    pub remediation: Option<String>,
}

impl DoctorCheck {
    fn new(name: &str, status: CheckStatus, summary: &str, remediation: Option<&str>) -> Self {
        Self {
            name: name.into(),
            status,
            summary: summary.into(),
            remediation: remediation.map(str::to_owned),
        }
    }
    fn ok(name: &str, summary: &str) -> Self {
        Self::new(name, CheckStatus::Ok, summary, None)
    }
    fn warn(name: &str, summary: &str, fix: &str) -> Self {
        Self::new(name, CheckStatus::Warn, summary, Some(fix))
    }
    fn fail(name: &str, summary: &str, fix: &str) -> Self {
        Self::new(name, CheckStatus::Fail, summary, Some(fix))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub data_dir: PathBuf,
    pub checks: Vec<DoctorCheck>,
    pub ok: bool,
}

fn check_vault(dir: &Path) -> DoctorCheck {
    let status = vault_key_storage_status(dir);
    let path = dir.join("vault.sqlite3");
    if status == "missing" {
        return if path.exists() {
            DoctorCheck::fail(
                "vault_key",
                "The existing vault has no key.",
                "Restore its original key from backup.",
            )
        } else {
            DoctorCheck::ok("vault_key", "First use will create a vault key.")
        };
    }
    if existing_vault_key(dir)
        .and_then(|key| {
            if path.exists() {
                Vault::verify_key(&path, &key)?;
            }
            Ok(())
        })
        .is_err()
    {
        return DoctorCheck::fail(
            "vault_key",
            "The key cannot be read or cannot unlock the vault.",
            "Restore the key for this vault and Windows account.",
        );
    }
    if status == "plaintext_file" {
        return DoctorCheck::warn(
            "vault_key",
            "vault.key uses plaintext storage.",
            "Back up the original key securely and migrate that same key to protected storage.",
        );
    }
    DoctorCheck::ok("vault_key", status)
}

fn find_installed_runtime(
    paths: &LlmPaths,
    preferred: BackendKind,
    fallbacks: &[BackendKind],
    active_backend: Option<BackendKind>,
) -> Option<BackendKind> {
    let mut candidates = Vec::with_capacity(1 + fallbacks.len());
    for cand in std::iter::once(preferred).chain(fallbacks.iter().copied()) {
        if !candidates.contains(&cand) {
            candidates.push(cand);
        }
    }
    if let Some(active) = active_backend
        && candidates.contains(&active)
        && install::installed_runtime_exe(paths, active).is_some()
    {
        return Some(active);
    }
    candidates
        .into_iter()
        .find(|&b| install::installed_runtime_exe(paths, b).is_some())
}

fn check_hardware(hw: &HardwareReport, existing_preset: Option<&str>) -> DoctorCheck {
    let rec = hardware::recommend_for_hardware(hw, existing_preset);
    let summary = format!(
        "recommended_backend={} recommended_model={} avx2={} vulkan_available={} cuda_driver={}",
        rec.recommended_backend.as_str(),
        rec.recommended_model_id,
        hw.cpu_avx2,
        hw.vulkan_available,
        hw.cuda_driver_string().as_deref().unwrap_or("none")
    );
    if !rec.warnings.is_empty() {
        DoctorCheck::warn("hardware", &summary, &rec.warnings.join(" | "))
    } else {
        DoctorCheck::ok("hardware", &summary)
    }
}

fn check_backend(
    data_dir: &Path,
    config: &GuiConfig,
    hw: &HardwareReport,
) -> (DoctorCheck, DoctorCheck) {
    let llm_root = config.builtin.llm_root.as_deref().map(Path::new);
    let paths = LlmPaths::new(data_dir, llm_root);
    let preset = config.builtin.preset;
    let rec = hardware::recommend_for_hardware(hw, Some(preset.as_str()));
    let runtime_state = runtime::read_runtime_state(&paths).ok().flatten();
    let builtin_health = runtime_state
        .as_ref()
        .map(|st| runtime::probe_health_no_wake(&st.base_url(), Duration::from_millis(600)));
    let running_backend = runtime_state
        .as_ref()
        .filter(|_| {
            matches!(
                builtin_health,
                Some(HealthStatus::Ready | HealthStatus::Sleeping | HealthStatus::Loading)
            )
        })
        .map(|st| st.backend);
    let runtime_backend = find_installed_runtime(
        &paths,
        rec.recommended_backend,
        &rec.fallback_backends,
        running_backend,
    )
    .or(running_backend);
    let model_manifest = manifests::model_manifest(preset.as_str());
    let model_installed = model_manifest.is_some_and(|m| {
        install::is_model_file_valid(&paths.model_path(m.local_filename), m.quantization)
    });

    let builtin_state = if runtime_backend.is_none() || !model_installed {
        "uninstalled"
    } else {
        match builtin_health {
            Some(HealthStatus::Ready) => "ready",
            Some(HealthStatus::Sleeping) | None => "sleeping",
            Some(HealthStatus::Loading) => "busy",
            Some(HealthStatus::Offline | HealthStatus::Error) => "offline",
        }
    };

    let fallback_runtime_note = runtime_state
        .as_ref()
        .and_then(|st| st.fallback.as_ref())
        .map(|fb| {
            format!(
                " fallback={}->{} fallback_reason=\"{}\"",
                fb.from_backend.as_str(),
                fb.active_backend.as_str(),
                fb.reason
            )
        })
        .unwrap_or_default();

    match config.mode {
        BackendMode::BuiltinLocal => {
            let fallback_note = runtime_backend
                .filter(|&b| b != rec.recommended_backend)
                .map(|_| format!(" recommended_backend={}", rec.recommended_backend.as_str()))
                .unwrap_or_default();
            let backend_summary = format!(
                "mode=builtin_local preset={} effective_ctx={} state={builtin_state} runtime_backend={}{fallback_note}{fallback_runtime_note}",
                preset.as_str(),
                config.builtin.ctx_size,
                runtime_backend.map_or("none", BackendKind::as_str)
            );
            let backend_check = match builtin_state {
                "ready" | "sleeping" => DoctorCheck::ok("inference_backend", &backend_summary),
                "uninstalled" => DoctorCheck::warn(
                    "inference_backend",
                    &backend_summary,
                    "Run `typeriary llm install` or select an external/remote backend.",
                ),
                "busy" => DoctorCheck::ok("inference_backend", &backend_summary),
                _ => DoctorCheck::warn(
                    "inference_backend",
                    &backend_summary,
                    "Restart the builtin runtime or run `typeriary llm status` for details.",
                ),
            };
            let builtin_check = match builtin_state {
                "uninstalled" => DoctorCheck::warn(
                    "builtin_runtime",
                    &format!(
                        "state={builtin_state} runtime={} model={}",
                        runtime_backend.is_some(),
                        model_installed
                    ),
                    "Run `typeriary llm install` to download the required runtime and model.",
                ),
                _ => DoctorCheck::ok(
                    "builtin_runtime",
                    &format!(
                        "state={builtin_state} runtime={} backend={} model={} build={}{fallback_runtime_note}",
                        runtime_backend.is_some(),
                        runtime_backend.map_or("none", BackendKind::as_str),
                        model_installed,
                        manifests::LLAMA_CPP_BUILD_TAG
                    ),
                ),
            };
            (backend_check, builtin_check)
        }
        BackendMode::ExternalLocal => {
            // Never require or warn about builtin model installation when external_local is active!
            let builtin_check = DoctorCheck::ok(
                "builtin_runtime",
                &format!("state={builtin_state} (not required: active mode is external_local)"),
            );
            let base_url = config.external_local.base_url.trim();
            if base_url.is_empty() || config.external_local.model.trim().is_empty() {
                return (
                    DoctorCheck::warn(
                        "inference_backend",
                        "mode=external_local state=offline (endpoint or model not configured)",
                        "Configure external_local.base_url and model, or run `typeriary llm discover`.",
                    ),
                    builtin_check,
                );
            }
            let Some(svc) = external::probe_service_unauthenticated(
                base_url,
                "configured",
                Duration::from_millis(800),
            ) else {
                return (
                    DoctorCheck::warn(
                        "inference_backend",
                        &format!(
                            "mode=external_local model={} state=offline",
                            config.external_local.model
                        ),
                        "Start the local /v1 service and verify external_local.base_url.",
                    ),
                    builtin_check,
                );
            };
            let state = match svc.reachability {
                ServiceReachability::AuthRequired => "auth_required",
                ServiceReachability::Offline => "offline",
                ServiceReachability::ModelLoaded | ServiceReachability::Reachable => {
                    if svc.capacity.can_accept_translation() == CapacityDecision::Busy {
                        "busy"
                    } else {
                        "ready"
                    }
                }
                ServiceReachability::LoadOnDemand => "sleeping",
            };
            let identity_confirmed =
                config.external_local.local_confirmed_identity.is_some() || svc.is_strata;
            let trusted_unknown = config
                .external_local
                .trusted_unknown_log_policy_identity
                .is_some();
            let unload_authorized = config
                .external_local
                .strata_unload_authorized_identity
                .is_some();
            let summary = format!(
                "mode=external_local model={} state={state} strata={} log_policy={:?} identity_confirmed={identity_confirmed} trust_unknown_log={trusted_unknown} strata_unload_authorized={unload_authorized}",
                config.external_local.model, svc.is_strata, svc.request_log_policy
            );
            let backend_check = if state == "auth_required" {
                DoctorCheck::warn(
                    "inference_backend",
                    &summary,
                    "Save a DPAPI-protected API key for external_local in the GUI.",
                )
            } else if state == "offline" {
                DoctorCheck::warn(
                    "inference_backend",
                    &summary,
                    "Start the local /v1 service and verify external_local.base_url.",
                )
            } else {
                DoctorCheck::ok("inference_backend", &summary)
            };
            (backend_check, builtin_check)
        }
        BackendMode::RemoteApi => {
            // Never require or warn about builtin model installation when remote_api is active!
            let builtin_check = DoctorCheck::ok(
                "builtin_runtime",
                &format!("state={builtin_state} (not required: active mode is remote_api)"),
            );
            let endpoint = config.remote_api.endpoint.trim();
            let model = config.remote_api.model.trim();
            if endpoint.is_empty() || model.is_empty() {
                return (
                    DoctorCheck::warn(
                        "inference_backend",
                        "mode=remote_api state=offline (endpoint or model not configured)",
                        "Configure remote_api.endpoint (HTTPS) and model.",
                    ),
                    builtin_check,
                );
            }
            let kind = classify_endpoint_offline(endpoint);
            if kind != OfflineEndpointKind::PublicHttpsCandidate {
                return (
                    DoctorCheck::warn(
                        "inference_backend",
                        &format!(
                            "mode=remote_api model={model} state=offline (endpoint is not a valid public HTTPS URL)"
                        ),
                        "Use a public https:// endpoint for remote_api.",
                    ),
                    builtin_check,
                );
            }
            if config.remote_api.api_key.is_none() {
                return (
                    DoctorCheck::warn(
                        "inference_backend",
                        &format!("mode=remote_api model={model} state=auth_required"),
                        "Save a DPAPI-protected API key for remote_api in the GUI.",
                    ),
                    builtin_check,
                );
            }
            let msg = if config.translate.is_cloud() {
                format!(
                    "mode=remote_api model={model} state=ready (cloud live translation: {})",
                    config.translate.cloud.provider.display_name()
                )
            } else {
                format!(
                    "mode=remote_api model={model} state=ready (review-only; translation uses local target)"
                )
            };
            (DoctorCheck::ok("inference_backend", &msg), builtin_check)
        }
    }
}

fn check_queue_storage(dir: &Path) -> DoctorCheck {
    let q2_path = dir.join("queue-v2.sqlite3");
    let legacy_path = dir.join("queue.sqlite3");
    let legacy_note = if legacy_path.exists() {
        " legacy queue.sqlite3 present (quarantined; new jobs use queue-v2.sqlite3 only)."
    } else {
        ""
    };
    match QueueV2::open(&q2_path) {
        Ok(_) => DoctorCheck::ok(
            "queue_storage",
            &format!("queue-v2.sqlite3 is ready.{legacy_note}"),
        ),
        Err(_) => DoctorCheck::fail(
            "queue_storage",
            &format!("Cannot open queue-v2.sqlite3.{legacy_note}"),
            "Check file permissions, disk space, and SQLite integrity.",
        ),
    }
}

pub fn run_doctor(data_dir: &Path) -> DoctorReport {
    let hw = hardware::detect_hardware();
    run_doctor_with_hardware(data_dir, &hw)
}

fn run_doctor_with_hardware(data_dir: &Path, hw: &HardwareReport) -> DoctorReport {
    let mut checks = Vec::new();
    // The probe also exercises file creation in an existing writable SQLite database's directory.
    let writable = || -> anyhow::Result<()> {
        fs::create_dir_all(data_dir)?;
        let probe = data_dir.join(format!(
            ".doctor-{}",
            hex::encode(Vault::generate_key().as_ref())
        ));
        drop(fs::File::create_new(&probe)?);
        fs::remove_file(probe)?;
        MemoryStore::open(data_dir)?.stats()?;
        Ok(())
    };
    checks.push(if writable().is_ok() {
        DoctorCheck::ok(
            "data_dir_sqlite",
            "Data directory is writable and SQLite is ready.",
        )
    } else {
        DoctorCheck::fail(
            "data_dir_sqlite",
            "Cannot use the data directory or SQLite database.",
            "Check permissions, disk space and database integrity.",
        )
    });

    let mut existing_preset: Option<String> = None;
    match GuiConfig::load(data_dir) {
        Ok(config) => {
            existing_preset = Some(config.builtin.preset.as_str().to_owned());
            checks.push(DoctorCheck::ok(
                "config",
                &format!(
                    "Configuration v{} is valid (revision={}, routing_revision={}).",
                    config.schema_version, config.config_revision, config.routing_revision
                ),
            ));
            let (backend_check, builtin_check) = check_backend(data_dir, &config, hw);
            checks.push(backend_check);
            checks.push(builtin_check);
            checks.push(match config.adapters_path {
                None => DoctorCheck::ok("adapters_path", "Using built-in adapters."),
                Some(path)
                    if fs::read_to_string(&path).is_ok_and(|s| Adapters::from_json(&s).is_ok()) =>
                {
                    DoctorCheck::ok("adapters_path", "Adapter file is valid.")
                }
                Some(_) => DoctorCheck::fail(
                    "adapters_path",
                    "Cannot load the configured adapters.",
                    "Check adapters_path and the adapter JSON format.",
                ),
            });
        }
        Err(_) => {
            checks.push(DoctorCheck::fail(
                "config",
                "Cannot load config.json.",
                "Repair the configuration JSON and its settings.",
            ));
            for name in ["inference_backend", "builtin_runtime", "adapters_path"] {
                checks.push(DoctorCheck::warn(
                    name,
                    "Configuration unavailable.",
                    "Repair config.json and run doctor again.",
                ));
            }
        }
    }
    checks.push(check_hardware(hw, existing_preset.as_deref()));
    checks.push(check_queue_storage(data_dir));
    checks.push(check_config_credentials(data_dir));
    checks.push(check_vault(data_dir));
    #[cfg(windows)]
    windows_checks(&mut checks);
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").into(),
        data_dir: data_dir.into(),
        ok: checks.iter().all(|c| c.status != CheckStatus::Fail),
        checks,
    }
}

fn check_config_credentials(dir: &Path) -> DoctorCheck {
    #[cfg(not(windows))]
    {
        let _ = dir;
        DoctorCheck::ok(
            "config_credentials",
            "DPAPI credential protection check applies on Windows.",
        )
    }
    #[cfg(windows)]
    {
        let Ok(bytes) = fs::read(dir.join("config.json")).map(zeroize::Zeroizing::new) else {
            return DoctorCheck::ok(
                "config_credentials",
                "No plaintext API keys found in config.json.",
            );
        };
        let Ok(root) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return DoctorCheck::ok(
                "config_credentials",
                "No plaintext API keys found in config.json.",
            );
        };
        let is_plaintext = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .is_some_and(|key| !key.is_empty() && !key.starts_with("dpapi:"))
        };
        if is_plaintext(root.get("api_key"))
            || is_plaintext(root.get("translate").and_then(|t| t.get("api_key")))
            || is_plaintext(root.pointer("/translate/cloud/doubao/api_key"))
            || is_plaintext(root.pointer("/translate/cloud/deepseek/api_key"))
            || is_plaintext(root.pointer("/translate/cloud/glm/api_key"))
            || is_plaintext(root.pointer("/translate/cloud/custom/api_key"))
            || is_plaintext(root.get("external_local").and_then(|e| e.get("api_key")))
            || is_plaintext(root.get("remote_api").and_then(|r| r.get("api_key")))
        {
            DoctorCheck::warn(
                "config_credentials",
                "config.json stores a plaintext API key.",
                "Re-save your configuration in the GUI or with `typeriary config set {}` to protect credentials with DPAPI.",
            )
        } else {
            DoctorCheck::ok(
                "config_credentials",
                "No plaintext API keys found in config.json.",
            )
        }
    }
}

#[cfg(windows)]
fn windows_checks(checks: &mut Vec<DoctorCheck>) {
    let rime = crate::rime_setup::detect_rime_status(&Default::default());
    checks.push(if !rime.weasel_installed {
        let fix = format!(
            "Install Weasel {}.",
            crate::rime_setup::RECOMMENDED_WEASEL_VERSION
        );
        DoctorCheck::warn("weasel", "Installation not detected.", &fix)
    } else if let Some(warning) = rime.weasel_version_warning {
        let fix = format!(
            "Switch to Weasel {}.",
            crate::rime_setup::RECOMMENDED_WEASEL_VERSION
        );
        DoctorCheck::warn("weasel", &warning, &fix)
    } else if let Some(ipc_warning) = rime.weasel_ipc_warning {
        DoctorCheck::warn(
            "weasel",
            &ipc_warning,
            "Sign out and sign back in to Windows to reload Weasel TSF DLLs.",
        )
    } else {
        DoctorCheck::ok("weasel", "Installed.")
    });
    for (name, present, fix) in [
        (
            "rime_ice",
            rime.rime_ice_installed,
            "Run typeriary rime install-ice.",
        ),
        (
            "rime_plugin",
            rime.plugin_deployed,
            "Run typeriary rime deploy.",
        ),
        (
            "webview2",
            has_webview2(),
            "Install the Microsoft Edge WebView2 Runtime.",
        ),
    ] {
        checks.push(if present {
            DoctorCheck::ok(name, "Installed.")
        } else {
            DoctorCheck::warn(name, "Installation not detected.", fix)
        });
    }
}

#[cfg(windows)]
fn has_webview2() -> bool {
    use windows::{Win32::System::Registry::*, core::w};
    [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER].into_iter().any(|root| {
        [RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY].into_iter().any(|view| {
            let mut buffer = [0u16; 128];
            let mut bytes = size_of_val(&buffer) as u32;
            let read = unsafe {
                RegGetValueW(root, w!("Software\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"),
                    w!("pv"), RRF_RT_REG_SZ | view, None, Some(buffer.as_mut_ptr().cast()), Some(&mut bytes))
            };
            let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
            read.is_ok() && !matches!(String::from_utf16_lossy(&buffer[..end]).as_str(), "" | "0.0.0.0")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ConfigUpdate, ExternalLocalUpdate, RemoteApiUpdate},
        test_support::ScratchDir,
    };

    fn fake_hardware() -> HardwareReport {
        HardwareReport {
            total_ram_bytes: Some(32 * 1024 * 1024 * 1024),
            avail_ram_bytes: Some(16 * 1024 * 1024 * 1024),
            cpu_avx2: true,
            gpus: Vec::new(),
            cuda_driver_version: None,
            cuda_driver_major: None,
            cuda_driver_minor: None,
            nvml_available: false,
            vulkan_loader_present: false,
            vulkan_non_cpu_devices: Vec::new(),
            vulkan_available: false,
            diagnostics: Vec::new(),
        }
    }

    fn find_check<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
        report.checks.iter().find(|c| c.name == name).unwrap()
    }

    fn status(report: &DoctorReport, name: &str) -> CheckStatus {
        find_check(report, name).status
    }

    #[test]
    fn builtin_uninstalled_reports_warn_and_invalid_config_fails_without_echoing_input()
    -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        GuiConfig::default().save(dir.path())?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert!(report.ok);
        assert_eq!(status(&report, "data_dir_sqlite"), CheckStatus::Ok);
        assert_eq!(status(&report, "config"), CheckStatus::Ok);
        assert_eq!(status(&report, "hardware"), CheckStatus::Ok);
        assert_eq!(status(&report, "queue_storage"), CheckStatus::Ok);
        assert_eq!(status(&report, "builtin_runtime"), CheckStatus::Warn);
        assert!(
            find_check(&report, "builtin_runtime")
                .summary
                .contains("uninstalled")
        );
        assert!(
            find_check(&report, "inference_backend")
                .summary
                .contains("mode=builtin_local")
        );
        assert!(!dir.path().join("vault.key").exists());

        fs::write(
            dir.path().join("config.json"),
            r#"{"mode":"sensitive-fixture"}"#,
        )?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert!(!report.ok);
        assert_eq!(status(&report, "config"), CheckStatus::Fail);
        assert!(!serde_json::to_string(&report)?.contains("sensitive-fixture"));
        Ok(())
    }

    #[test]
    fn external_local_does_not_require_builtin_install() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let base_url = format!("http://{}/v1", server.server_addr());
        GuiConfig::default()
            .updated(ConfigUpdate {
                mode: Some(BackendMode::ExternalLocal),
                external_local: Some(ExternalLocalUpdate {
                    base_url: Some(base_url),
                    model: Some("strata-9b".into()),
                    local_confirmed_identity: Some("id-fixture".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(2)) {
                    let body = if req.url() == "/v1/models" {
                        r#"{"data":[{"id":"strata-9b","loaded":true}]}"#
                    } else {
                        r#"{"status":"ok"}"#
                    };
                    let resp = tiny_http::Response::from_string(body).with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    );
                    let _ = req.respond(resp);
                }
            }
        });
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        let _ = worker.join();
        assert!(report.ok);
        assert_eq!(status(&report, "builtin_runtime"), CheckStatus::Ok);
        assert!(
            find_check(&report, "builtin_runtime")
                .summary
                .contains("not required")
        );
        assert_eq!(status(&report, "inference_backend"), CheckStatus::Ok);
        assert!(
            find_check(&report, "inference_backend")
                .summary
                .contains("mode=external_local")
        );
        assert!(
            find_check(&report, "inference_backend")
                .summary
                .contains("state=ready")
        );
        Ok(())
    }

    #[test]
    fn remote_api_does_not_require_builtin_install_and_reports_auth_state() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let secret = "sk-doctor-remote-key-2468";
        GuiConfig::default()
            .updated(ConfigUpdate {
                mode: Some(BackendMode::RemoteApi),
                remote_api: Some(RemoteApiUpdate {
                    endpoint: Some("https://93.184.216.34/v1".into()),
                    model: Some("remote-model".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert!(report.ok);
        assert_eq!(status(&report, "builtin_runtime"), CheckStatus::Ok);
        assert!(
            find_check(&report, "builtin_runtime")
                .summary
                .contains("not required")
        );
        assert_eq!(status(&report, "inference_backend"), CheckStatus::Warn);
        assert!(
            find_check(&report, "inference_backend")
                .summary
                .contains("auth_required")
        );

        // Adding DPAPI-saved key makes remote_api ready without exposing the key.
        GuiConfig::load(dir.path())?
            .updated(ConfigUpdate {
                remote_api: Some(RemoteApiUpdate {
                    api_key: Some(secret.into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert_eq!(status(&report, "inference_backend"), CheckStatus::Ok);
        assert!(
            find_check(&report, "inference_backend")
                .summary
                .contains("state=ready")
        );
        assert!(!serde_json::to_string(&report)?.contains(secret));
        Ok(())
    }

    #[test]
    fn reports_legacy_queue_quarantine_diagnostics() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(dir.path().join("queue.sqlite3"), b"legacy")?;
        let secret = "sk-legacy-secret-1122";
        fs::write(
            dir.path().join("config.json"),
            serde_json::json!({
                "mode": "remote_api",
                "remote_api": {
                    "endpoint": "https://93.184.216.34/v1",
                    "model": "gpt-test",
                    "api_key": secret
                }
            })
            .to_string(),
        )?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert!(
            find_check(&report, "queue_storage")
                .summary
                .contains("queue.sqlite3")
        );
        assert!(
            find_check(&report, "queue_storage")
                .summary
                .contains("quarantined")
        );
        assert_eq!(status(&report, "config_credentials"), CheckStatus::Warn);
        assert!(!serde_json::to_string(&report)?.contains(secret));
        Ok(())
    }

    #[test]
    fn missing_and_malformed_adapter_files_fail() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path().join("adapters.json");
        let config = GuiConfig::default().updated(ConfigUpdate {
            adapters_path: Some(path.display().to_string()),
            mode: Some(BackendMode::RemoteApi),
            ..Default::default()
        })?;
        config.save(dir.path())?;
        for _ in 0..2 {
            let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
            assert!(!report.ok);
            assert_eq!(status(&report, "adapters_path"), CheckStatus::Fail);
            fs::write(&path, "{")?;
        }
        Ok(())
    }

    #[test]
    fn legacy_plaintext_warns_and_missing_vault_key_is_not_replaced() -> anyhow::Result<()> {
        if std::env::var_os("TYPERIARY_VAULT_KEY").is_some() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "doctor::tests::legacy_plaintext_warns_and_missing_vault_key_is_not_replaced",
                ])
                .env_remove("TYPERIARY_VAULT_KEY")
                .output()?
                .status;
            anyhow::ensure!(status.success(), "isolated key check failed");
            return Ok(());
        }
        let dir = ScratchDir::new()?;
        let path = dir.path().join("vault.key");
        fs::write(&path, "01".repeat(32))?;
        assert_eq!(check_vault(dir.path()).status, CheckStatus::Warn);
        let db = dir.path().join("vault.sqlite3");
        fs::write(&db, [])?;
        assert_eq!(check_vault(dir.path()).status, CheckStatus::Fail);
        assert_eq!(fs::metadata(&db)?.len(), 0);
        drop(Vault::open(dir.path().join("vault.sqlite3"), &[1; 32])?);
        fs::write(&path, "02".repeat(32))?;
        assert_eq!(check_vault(dir.path()).status, CheckStatus::Fail);
        fs::remove_file(&path)?;
        assert_eq!(check_vault(dir.path()).status, CheckStatus::Fail);
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn plaintext_api_keys_in_config_json_warn_without_exposing_secrets() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let secret = "sk-legacy-plaintext-doctor-9876";
        for json_val in [
            serde_json::json!({ "api_key": secret }),
            serde_json::json!({ "translate": { "api_key": secret } }),
            serde_json::json!({ "external_local": { "api_key": secret } }),
            serde_json::json!({ "remote_api": { "api_key": secret } }),
        ] {
            fs::write(dir.path().join("config.json"), json_val.to_string())?;
            let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
            assert_eq!(status(&report, "config_credentials"), CheckStatus::Warn);
            assert!(!serde_json::to_string(&report)?.contains(secret));
        }

        // Re-saving encrypts with DPAPI and clears the warning.
        GuiConfig::default()
            .updated(ConfigUpdate {
                remote_api: Some(RemoteApiUpdate {
                    endpoint: Some("https://93.184.216.34/v1".into()),
                    model: Some("m".into()),
                    api_key: Some(secret.into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;
        let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
        assert_eq!(status(&report, "config_credentials"), CheckStatus::Ok);
        assert!(!serde_json::to_string(&report)?.contains(secret));
        Ok(())
    }

    fn write_minimal_qwen35_gguf(path: &Path) -> anyhow::Result<()> {
        fn push_str(buf: &mut Vec<u8>, s: &str) {
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        fn push_kv_str(buf: &mut Vec<u8>, k: &str, v: &str) {
            push_str(buf, k);
            buf.extend_from_slice(&8u32.to_le_bytes()); // TYPE_STRING
            push_str(buf, v);
        }
        fn push_kv_u32(buf: &mut Vec<u8>, k: &str, v: u32) {
            push_str(buf, k);
            buf.extend_from_slice(&4u32.to_le_bytes()); // TYPE_UINT32
            buf.extend_from_slice(&v.to_le_bytes());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&1u64.to_le_bytes());
        buf.extend_from_slice(&5u64.to_le_bytes());
        push_kv_str(&mut buf, "general.architecture", "qwen35");
        push_kv_u32(&mut buf, "general.file_type", 15); // Q4_K_M
        push_kv_u32(&mut buf, "qwen35.context_length", 32768);
        push_kv_str(&mut buf, "tokenizer.ggml.model", "gpt2");
        push_kv_str(&mut buf, "tokenizer.chat_template", "{{ messages }}");
        fs::write(path, buf)?;
        Ok(())
    }

    #[test]
    fn reports_installed_fallback_backend_instead_of_uninstalled() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        GuiConfig::default().save(dir.path())?;
        let paths = LlmPaths::new(dir.path(), None);
        paths.ensure_layout()?;

        // Install valid model + Vulkan fallback runtime ONLY (recommended CUDA 13.5 absent).
        let manifest = manifests::model_manifest("qwen3.5-9b").unwrap();
        write_minimal_qwen35_gguf(&paths.model_path(manifest.local_filename))?;
        let vulkan_dir = paths.runtime_dir(manifests::LLAMA_CPP_BUILD_TAG, BackendKind::Vulkan);
        fs::create_dir_all(&vulkan_dir)?;
        fs::write(vulkan_dir.join("llama-server.exe"), b"MZ")?;

        let mut hw = fake_hardware();
        hw.gpus.push(hardware::GpuInfo {
            name: "NVIDIA GeForce RTX 5080".into(),
            vendor_id: 0x10DE,
            device_id: 0x2C02,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
            shared_system_memory_bytes: 0,
            is_nvidia: true,
            cuda_compute_capability: Some((12, 0)),
            nvml_free_vram_bytes: None,
        });
        hw.cuda_driver_version = Some(13_050);
        hw.cuda_driver_major = Some(13);
        hw.cuda_driver_minor = Some(5);
        hw.vulkan_available = true;
        hw.vulkan_loader_present = true;

        let report = run_doctor_with_hardware(dir.path(), &hw);
        let inf = find_check(&report, "inference_backend");
        let rt = find_check(&report, "builtin_runtime");
        assert_eq!(inf.status, CheckStatus::Ok, "{inf:?}");
        assert!(inf.summary.contains("runtime_backend=vulkan"), "{inf:?}");
        assert!(
            inf.summary.contains("recommended_backend=cuda-13.5"),
            "{inf:?}"
        );
        assert_eq!(rt.status, CheckStatus::Ok, "{rt:?}");
        assert!(rt.summary.contains("backend=vulkan"), "{rt:?}");
        assert!(!rt.summary.contains("uninstalled"), "{rt:?}");
        Ok(())
    }

    #[test]
    fn plaintext_cloud_translate_api_keys_warn_without_exposing_secrets() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let secret = "sk-cloud-plaintext-doctor-5566";
        for provider in ["doubao", "deepseek", "glm", "custom"] {
            let mut cloud = serde_json::Map::new();
            cloud.insert(provider.into(), serde_json::json!({ "api_key": secret }));
            fs::write(
                dir.path().join("config.json"),
                serde_json::json!({
                    "schema_version": 2,
                    "translate": { "backend": "cloud", "cloud": cloud }
                })
                .to_string(),
            )?;
            let report = run_doctor_with_hardware(dir.path(), &fake_hardware());
            let cred = find_check(&report, "config_credentials");
            assert_eq!(cred.status, CheckStatus::Warn, "provider={provider}");
            assert!(!format!("{report:?}").contains(secret));
        }
        Ok(())
    }
}
