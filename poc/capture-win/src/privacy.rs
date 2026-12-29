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

/// Processes whose native UIA bridge (e.g., DingTalk Qt5 `QWindowsUia` + CEF)
/// can freeze or crash when queried by external UIA clients. Typeriary never invokes
/// `IUIAutomation` against these processes and captures via the Rime named pipe instead.
pub const UIA_EXCLUDED_PROCESSES: &[&str] = &["dingtalk.exe", "dingtalklauncher.exe"];

pub fn is_uia_excluded_process(process_name: &str) -> bool {
    let base = process_basename(process_name);
    UIA_EXCLUDED_PROCESSES.contains(&base.as_str())
}

/// Pure-Win32 window-title guard used when UIA is disabled for a process,
/// blocking login, unlock, and password dialogs without invoking UIA.
pub fn is_sensitive_window_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const EXACT: &[&str] = &[
        "登录", "登陆", "锁定", "解锁", "密码", "login", "log in", "sign in", "signin", "unlock",
        "lock", "password",
    ];
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    const MARKERS: &[&str] = &[
        "钉钉登录",
        "钉钉登陆",
        "钉钉锁定",
        "解锁钉钉",
        "扫描登录",
        "扫码登录",
        "密码登录",
        "账号登录",
        "手机号登录",
        "输入密码",
        "解锁密码",
        "dingtalk login",
        "dingtalk sign in",
        "enter password",
        "unlock dingtalk",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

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

    #[test]
    fn uia_excluded_processes_and_sensitive_window_titles_match_expected_cases() {
        assert!(is_uia_excluded_process("DingTalk.exe"));
        assert!(is_uia_excluded_process(
            r"D:\DingDing\main\current_new\DingTalk.exe"
        ));
        assert!(is_uia_excluded_process("dingtalklauncher.exe"));
        assert!(!is_uia_excluded_process("Weixin.exe"));
        assert!(!is_uia_excluded_process("notepad.exe"));

        for sensitive in [
            "登录",
            " 钉钉登录 ",
            "钉钉锁定",
            "解锁钉钉",
            "扫码登录",
            "DingTalk Login",
            "Sign In",
            "Unlock",
            "Password",
        ] {
            assert!(is_sensitive_window_title(sensitive), "{sensitive:?}");
        }
        for normal in [
            "",
            "钉钉",
            "DingTalk",
            "项目群 - 钉钉",
            "产品解锁会 - 钉钉",
            "密码学讨论 - 钉钉",
        ] {
            assert!(!is_sensitive_window_title(normal), "{normal:?}");
        }
    }
}
