//! Shared plumbing: git invocations, directory-name slugs, log tails, the repo root,
//! the machine line the tables carry.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Run `git` in `repo` and return its trimmed stdout, or its stderr as the error.
pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `a/b-C@1` → `a-b-c-1`: safe as a directory name under target/bench/
pub(crate) fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in s.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "ref".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The last `n` lines of `s`, for error messages that quote a failed build.
pub(crate) fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// The root of the checkout the harness runs in — everything it writes goes under
/// that root's `target/bench/`.
pub(crate) fn repo_root() -> Result<PathBuf, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err("not inside a git repository — run from the apkscope checkout".into());
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// One line about the machine the bench ran on — CPU model, OS — so a table pasted
/// into a PR or `BENCHMARKS.md` says what it was measured on, and stays comparable
/// with the other tables there. Best effort: whatever cannot be read drops out
/// instead of failing the bench.
pub(crate) fn machine_line() -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(cpu) = cpu_model() {
        parts.push(cpu);
    }
    parts.push(os_pretty());
    parts.join(" · ")
}

/// The CPU model name, from where each OS keeps it: `/proc/cpuinfo` on Linux,
/// `sysctl machdep.cpu.brand_string` on macOS, the registry through the stock
/// `reg.exe` on Windows. Nothing external is required on any of the three.
fn cpu_model() -> Option<String> {
    if cfg!(target_os = "linux") {
        let info = fs::read_to_string("/proc/cpuinfo").ok()?;
        let line = info.lines().find(|l| l.starts_with("model name"))?;
        let model = line.split(':').nth(1)?.trim();
        (!model.is_empty()).then(|| model.to_string())
    } else if cfg!(target_os = "macos") {
        let out = Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()?;
        let model = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!model.is_empty()).then_some(model)
    } else if cfg!(target_os = "windows") {
        let out = Command::new("reg")
            .args([
                "query",
                r"HKLM\Hardware\Description\System\CentralProcessor\0",
                "/v",
                "ProcessorNameString",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("ProcessorNameString"))?;
        let model = line.split_whitespace().last()?.trim();
        (!model.is_empty()).then(|| model.to_string())
    } else {
        None
    }
}

/// The OS with its marketing name, again best effort per platform: `PRETTY_NAME`
/// from `/etc/os-release`, `sw_vers` on macOS, and the build number from `cmd /c
/// ver` on Windows — `10.0.22631` is "Windows 11 (build 22631)", `10.0.19045`
/// "Windows 10 (build 19045)". Everything else falls back to a plain name.
fn os_pretty() -> String {
    if cfg!(target_os = "linux") {
        let release = fs::read_to_string("/etc/os-release").ok();
        let pretty = release.as_deref().and_then(|s| {
            let line = s.lines().find(|l| l.starts_with("PRETTY_NAME="))?;
            let (_, name) = line.split_once('=')?;
            let name = name.trim_matches('"');
            (!name.is_empty()).then(|| name.to_string())
        });
        pretty.unwrap_or_else(|| "Linux".to_string())
    } else if cfg!(target_os = "macos") {
        let version = Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if version.is_empty() {
            "macOS".to_string()
        } else {
            format!("macOS {version}")
        }
    } else if cfg!(target_os = "windows") {
        // `cmd /c ver` prints `Microsoft Windows [Version 10.0.22631.4460]`;
        // the build number is the third dot-separated part — 22000 and up is 11
        let build = Command::new("cmd")
            .args(["/c", "ver"])
            .output()
            .ok()
            .and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout).to_string();
                let triplet = text.split('[').nth(1)?.split(']').next()?;
                triplet
                    .split_whitespace()
                    .last()?
                    .split('.')
                    .nth(2)?
                    .parse::<u32>()
                    .ok()
            });
        match build {
            Some(b) if b >= 22000 => format!("Windows 11 (build {b})"),
            Some(b) => format!("Windows 10 (build {b})"),
            None => "Windows".to_string(),
        }
    } else {
        std::env::consts::OS.to_string()
    }
}
