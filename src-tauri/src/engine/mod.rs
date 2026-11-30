pub mod chunker;
pub mod downloader;
pub mod extractor;
pub mod recovery;
pub mod rpc;
pub mod session;
pub mod speed;
pub mod storage;
pub mod throttler;
pub mod types;
pub mod browser_integration;

/// Resolve a trusted Windows OS binary path under `%SystemRoot%` so Portable builds
/// running from `Downloads\` can never be hijacked via CWD/app-directory binary planting.
pub fn system_binary_path(exe_name: &str) -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let candidate = if exe_name.eq_ignore_ascii_case("explorer.exe") {
            root.join("explorer.exe")
        } else {
            root.join("System32").join(exe_name)
        };
        if candidate.is_file() {
            return candidate;
        }
    }
    std::path::PathBuf::from(exe_name)
}

/// Detect Windows UNC / SMB network paths (`\\server\share`, `//server/share`, `\\?\UNC\...`)
/// so file operations never trigger outbound SMB/NTLM requests or remote binary execution.
pub fn is_unc_path(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    let trimmed = s.trim();
    trimmed.starts_with(r"\\") || trimmed.starts_with("//")
}

/// Redact credentials (`user:pass@`) and sensitive signed query tokens from a URL before writing
/// it to logs or shareable diagnostic reports.
pub fn redact_sensitive_url(raw: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(raw.trim()) else {
        return raw.trim().to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("redacted");
        let _ = parsed.set_password(None);
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let lk = k.to_ascii_lowercase();
                let sensitive = lk.contains("token")
                    || lk.contains("sig")
                    || lk.contains("key")
                    || lk.contains("auth")
                    || lk.contains("secret")
                    || lk.contains("pass")
                    || lk.contains("cookie")
                    || lk.contains("session")
                    || lk.contains("credential")
                    || lk == "hdnea"
                    || lk == "hdnts";
                if sensitive {
                    (k.into_owned(), "REDACTED".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    parsed.to_string()
}
