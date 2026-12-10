use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use typeriary_poc_capture_win::adapter::Adapters;
use typeriary_poc_privacy_gateway::vault::Vault;

use crate::{
    compile::custom_api_backend,
    config::{BackendMode, GuiConfig, existing_vault_key, vault_key_storage_status},
    ollama::detect_ollama_status,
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

fn check_backend(config: &GuiConfig) -> DoctorCheck {
    match config.mode {
        BackendMode::LocalOllama => {
            let status = detect_ollama_status(&config.ollama_base_url);
            if !status.running {
                DoctorCheck::warn(
                    "inference_backend",
                    "Ollama is unreachable.",
                    "Start Ollama and verify its base URL.",
                )
            } else if !status.installed_models.contains(&config.local_model) {
                DoctorCheck::warn(
                    "inference_backend",
                    "The selected Ollama model is unavailable.",
                    "Pull the selected model or choose an installed model.",
                )
            } else {
                DoctorCheck::ok("inference_backend", "Ollama is serving the selected model.")
            }
        }
        BackendMode::CustomApi => {
            if custom_api_backend(config).is_ok() && config.api_key.is_some() {
                DoctorCheck::ok(
                    "inference_backend",
                    "Custom API endpoint, model and credential are configured.",
                )
            } else {
                DoctorCheck::warn(
                    "inference_backend",
                    "Custom API settings are incomplete.",
                    "Check the endpoint, model and API key.",
                )
            }
        }
    }
}

pub fn run_doctor(data_dir: &Path) -> DoctorReport {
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
    match GuiConfig::load(data_dir) {
        Ok(config) => {
            checks.push(DoctorCheck::ok("config", "Configuration is valid."));
            checks.push(check_backend(&config));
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
            for name in ["inference_backend", "adapters_path"] {
                checks.push(DoctorCheck::warn(
                    name,
                    "Configuration unavailable.",
                    "Repair config.json and run doctor again.",
                ));
            }
        }
    }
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
        let is_legacy_plaintext = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .is_some_and(|key| !key.is_empty() && !key.starts_with("dpapi:"))
        };
        if is_legacy_plaintext(root.get("api_key"))
            || is_legacy_plaintext(root.get("translate").and_then(|t| t.get("api_key")))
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
    for (name, present, fix) in [
        ("weasel", rime.weasel_installed, "Install Weasel."),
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
    use crate::test_support::ScratchDir;

    fn status(report: &DoctorReport, name: &str) -> CheckStatus {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .status
    }

    #[test]
    fn healthy_dir_passes_and_invalid_config_fails_without_echoing_input() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        GuiConfig {
            ollama_base_url: format!("http://{}", server.server_addr()),
            local_model: "fixture".into(),
            ..Default::default()
        }
        .save(dir.path())?;
        let worker = std::thread::spawn(move || {
            let request = server
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(request.url(), "/api/tags");
            request
                .respond(tiny_http::Response::from_string(
                    r#"{"models":[{"name":"fixture"}]}"#,
                ))
                .unwrap();
        });
        let report = run_doctor(dir.path());
        worker.join().unwrap();
        assert!(report.ok);
        for name in [
            "data_dir_sqlite",
            "config",
            "inference_backend",
            "adapters_path",
            "vault_key",
        ] {
            assert_eq!(status(&report, name), CheckStatus::Ok);
        }
        assert!(!dir.path().join("vault.key").exists());
        fs::write(
            dir.path().join("config.json"),
            r#"{"mode":"sensitive-fixture"}"#,
        )?;
        let report = run_doctor(dir.path());
        assert!(!report.ok);
        assert_eq!(status(&report, "config"), CheckStatus::Fail);
        assert!(!serde_json::to_string(&report)?.contains("sensitive-fixture"));
        Ok(())
    }

    #[test]
    fn missing_and_malformed_adapter_files_fail() -> anyhow::Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path().join("adapters.json");
        let config = GuiConfig {
            adapters_path: Some(path.display().to_string()),
            mode: BackendMode::CustomApi,
            ..Default::default()
        };
        config.save(dir.path())?;
        for _ in 0..2 {
            let report = run_doctor(dir.path());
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
        fs::write(
            dir.path().join("config.json"),
            serde_json::json!({ "api_key": secret }).to_string(),
        )?;
        let report = run_doctor(dir.path());
        assert_eq!(status(&report, "config_credentials"), CheckStatus::Warn);
        assert!(!serde_json::to_string(&report)?.contains(secret));

        fs::write(
            dir.path().join("config.json"),
            serde_json::json!({ "translate": { "api_key": secret } }).to_string(),
        )?;
        let report = run_doctor(dir.path());
        assert_eq!(status(&report, "config_credentials"), CheckStatus::Warn);
        assert!(!serde_json::to_string(&report)?.contains(secret));

        // Re-saving encrypts with DPAPI and clears the warning.
        GuiConfig::load(dir.path())?.save(dir.path())?;
        let report = run_doctor(dir.path());
        assert_eq!(status(&report, "config_credentials"), CheckStatus::Ok);
        Ok(())
    }
}
