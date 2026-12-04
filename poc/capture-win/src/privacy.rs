use crate::core::{Access, PrivacyGuard};
use std::collections::HashSet;

const SENSITIVE_PROCESSES: &[&str] = &[
    "1password.exe",
    "keepass.exe",
    "keepassxc.exe",
    "bitwarden.exe",
    "dashlane.exe",
    "lastpass.exe",
    "credentialuibroker.exe",
    "logonui.exe",
    "consent.exe",
    "cfca.exe",
    "usbkey.exe",
    "icbcnetbankclient.exe",
    "ccbnetbankclient.exe",
    "bocnetbankclient.exe",
    "abcnetbankclient.exe",
];

#[derive(Clone)]
pub struct LocalPrivacyGuard {
    blocked: HashSet<String>,
}

impl LocalPrivacyGuard {
    pub fn new(extra: impl IntoIterator<Item = String>) -> Self {
        let blocked = SENSITIVE_PROCESSES
            .iter()
            .map(|name| (*name).to_owned())
            .chain(extra.into_iter().map(|name| process_basename(&name)))
            .collect();
        Self { blocked }
    }
}

impl PrivacyGuard for LocalPrivacyGuard {
    fn check(&self, process_name: &str, is_password: bool) -> Access {
        if is_password {
            Access::BlockedPassword
        } else if self.blocked.contains(&process_basename(process_name)) {
            Access::BlockedProcess
        } else {
            Access::Normal
        }
    }
}

pub(crate) fn process_basename(path: &str) -> String {
    path.trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Access-denied applications and higher-integrity windows share the same downgrade.
pub fn window_access(current_integrity: u32, target_integrity: u32, access_denied: bool) -> Access {
    if access_denied || target_integrity > current_integrity {
        Access::Elevated
    } else {
        Access::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ContextSnapshot;

    #[test]
    fn password_and_process_blocks_are_case_insensitive_and_extensible() {
        let guard = LocalPrivacyGuard::new(["PrivateBank.EXE".into()]);
        assert_eq!(guard.check("notepad.exe", true), Access::BlockedPassword);
        assert_eq!(
            guard.check(r"C:\Apps\1Password.EXE", false),
            Access::BlockedProcess
        );
        for name in [
            "keepass.exe",
            "keepassxc.exe",
            "bitwarden.exe",
            "PrivateBank.exe",
        ] {
            assert_eq!(guard.check(name, false), Access::BlockedProcess);
        }
        assert_eq!(guard.check("notepad.exe", false), Access::Normal);
    }

    #[test]
    fn higher_integrity_and_access_denied_are_elevated() {
        assert_eq!(window_access(0x2000, 0x2000, false), Access::Normal);
        for access in [
            window_access(0x2000, 0x3000, false),
            window_access(0x2000, 0x2000, true),
        ] {
            let snapshot = ContextSnapshot::restricted(42, 7, access);
            assert_eq!(snapshot.window_title, "[Elevated-App]");
            assert!(snapshot.process_name.is_empty());
            assert!(snapshot.peer_name.is_none());
        }
    }
}
