use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::subscription::{QuotaWindow, SubscriptionUsage, valid_percent};

const MAX_STATUSLINE_BYTES: usize = 64 * 1024;
const MAX_CACHE_BYTES: u64 = 4096;
const MAX_AUTH_BYTES: usize = 16 * 1024;
const CACHE_SECONDS: i64 = 120;
const STATUS_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthStatus {
    logged_in: bool,
    auth_method: Option<String>,
    subscription_type: Option<String>,
}

#[derive(Deserialize)]
struct StatusLine {
    rate_limits: Option<RateLimits>,
}

#[derive(Deserialize)]
struct RateLimits {
    five_hour: Option<Window>,
    seven_day: Option<Window>,
}

#[derive(Deserialize, Serialize)]
struct Window {
    used_percentage: f64,
    resets_at: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct Cache {
    written_at: i64,
    five_hour: Option<Window>,
    seven_day: Option<Window>,
}

fn now_seconds() -> Result<i64> {
    Ok(i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock precedes Unix epoch")?
            .as_secs(),
    )?)
}

pub fn default_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is unset")?;
    Ok(PathBuf::from(home).join(".local/state/meshtop/claude-subscription.json"))
}

fn parse_statusline(input: &[u8], now: i64) -> Result<Cache> {
    ensure!(
        input.len() <= MAX_STATUSLINE_BYTES,
        "Claude status line exceeds 64 KiB"
    );
    let status: StatusLine =
        serde_json::from_slice(input).context("invalid Claude status line JSON")?;
    let (five_hour, seven_day) = match status.rate_limits {
        Some(RateLimits {
            five_hour,
            seven_day,
        }) => (five_hour, seven_day),
        None => (None, None),
    };
    let cache = Cache {
        written_at: now,
        five_hour,
        seven_day,
    };
    for window in [&cache.five_hour, &cache.seven_day].into_iter().flatten() {
        ensure!(
            valid_percent(window.used_percentage),
            "invalid Claude quota percentage"
        );
        if let Some(reset) = window.resets_at {
            ensure!(reset >= 0, "invalid Claude quota reset time");
        }
    }
    Ok(cache)
}

fn display(cache: &Cache) -> String {
    let mut segments = vec![];
    if let Some(window) = &cache.five_hour {
        segments.push(format!("5h {:.0}% used", window.used_percentage));
    }
    if let Some(window) = &cache.seven_day {
        segments.push(format!("7d {:.0}% used", window.used_percentage));
    }
    if segments.is_empty() {
        "Claude quota: waiting for first response".to_owned()
    } else {
        format!("Claude quota: {}", segments.join(" | "))
    }
}

/// Accepts Claude Code's official statusLine JSON and persists only rate-limit windows.
/// A statusLine update without quotas replaces prior data with an explicitly empty cache.
pub fn capture(input: &[u8], path: &Path) -> Result<String> {
    let cache = parse_statusline(input, now_seconds()?)?;
    save_cache(path, &cache)?;
    Ok(display(&cache))
}

fn secure_directory(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "Claude cache directory must be a real directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() }
                && metadata.permissions().mode() & 0o022 == 0,
            "Claude cache directory must be owned by this user and not writable by others"
        );
    }
    Ok(())
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn save_cache(path: &Path, cache: &Cache) -> Result<()> {
    let parent = path
        .parent()
        .context("Claude cache has no parent directory")?;
    secure_directory(parent)?;
    let bytes = serde_json::to_vec(cache)?;
    ensure!(
        bytes.len() as u64 <= MAX_CACHE_BYTES,
        "Claude cache too large"
    );
    // create_new prevents a concurrent writer or a symlink from redirecting the write.
    // rename atomically replaces the destination without following its final symlink.
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut last_error = None;
    for _ in 0..8 {
        let number = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!(".claude-subscription-{}-{number}.tmp", std::process::id());
        let tmp = parent.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(&tmp) {
            Ok(mut file) => {
                let result = (|| -> Result<()> {
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                    fs::rename(&tmp, path).context("publishing Claude quota cache")?;
                    Ok(())
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
                return result;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last_error = Some(error),
            Err(error) => return Err(error).context("creating private Claude quota cache"),
        }
    }
    Err(anyhow!(
        "could not create private Claude quota cache: {:?}",
        last_error
    ))
}

fn load_cache(path: &Path, now: i64) -> Result<(Vec<QuotaWindow>, Option<String>)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((vec![], Some("Claude quota unavailable: configure the Claude Code status line and send a first response".into())));
        }
        Err(error) => return Err(error).context("opening Claude quota cache"),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_CACHE_BYTES,
        "Claude quota cache must be a small regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() }
                && metadata.permissions().mode() & 0o777 == 0o600,
            "Claude quota cache must be owner-only (0600)"
        );
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CACHE_BYTES,
        "Claude quota cache too large"
    );
    let cache: Cache = serde_json::from_slice(&bytes).context("invalid Claude quota cache")?;
    // A future-dated cache is not current. Do not display a percentage that may be stale.
    if cache.written_at > now || now.saturating_sub(cache.written_at) > CACHE_SECONDS {
        return Ok((
            vec![],
            Some("Claude quota unavailable: cached status line is stale".into()),
        ));
    }
    let had_windows = cache.five_hour.is_some() || cache.seven_day.is_some();
    let mut windows = Vec::with_capacity(2);
    for (name, minutes, window) in [("5h", 300, cache.five_hour), ("7d", 10080, cache.seven_day)] {
        if let Some(window) = window {
            ensure!(
                valid_percent(window.used_percentage)
                    && window.resets_at.is_none_or(|reset| reset >= 0),
                "invalid Claude quota cache window"
            );
            // Claude Code drops a window when its reset time passes; a cached
            // observation must not keep displaying that already-expired value.
            if window.resets_at.is_some_and(|reset| reset <= now) {
                continue;
            }
            windows.push(QuotaWindow {
                name: name.into(),
                used_percent: window.used_percentage,
                resets_at: window.resets_at,
                window_minutes: Some(minutes),
            });
        }
    }
    let note = if windows.is_empty() {
        Some(if had_windows {
            "Claude quota unavailable: reported windows expired; waiting for a fresh status line"
        } else {
            "Claude quota unavailable: waiting for the first Claude Code API response"
        }.into())
    } else {
        None
    };
    Ok((windows, note))
}

/// Reads only the documented CLI authentication status and a local statusLine-derived cache.
pub async fn read() -> Result<SubscriptionUsage> {
    let mut child = Command::new("claude")
        .args(["auth", "status", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting claude auth status --json")?;
    let output = tokio::time::timeout(STATUS_TIMEOUT, async {
        let mut stdout = child
            .stdout
            .take()
            .context("Claude auth stdout unavailable")?;
        let mut bytes = Vec::new();
        (&mut stdout)
            .take((MAX_AUTH_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= MAX_AUTH_BYTES,
            "Claude auth status is too large"
        );
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status, bytes))
    })
    .await
    .context("Claude auth status timed out")??;
    let auth: AuthStatus =
        serde_json::from_slice(&output.1).context("invalid Claude auth status JSON")?;
    ensure!(auth.logged_in, "Claude Code is not signed in");
    ensure!(output.0.success(), "Claude auth status failed");
    ensure!(
        auth.auth_method.as_deref() == Some("claude.ai"),
        "Claude Code is not using a claude.ai subscription"
    );
    let plan = match auth.subscription_type.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("pro") => "Pro",
        Some(value) if value.eq_ignore_ascii_case("max") => "Max",
        _ => return Err(anyhow!("Claude Code subscription is not Pro or Max")),
    };
    let (windows, note) = load_cache(&default_path()?, now_seconds()?)?;
    Ok(SubscriptionUsage {
        plan: Some(plan.into()),
        windows,
        source: "Claude Code statusLine (local)".into(),
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_only_quota_fields_and_reads_both_windows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.json");
        let input = br#"{"session_id":"secret-session","transcript_path":"secret-path","rate_limits":{"five_hour":{"used_percentage":12.5,"resets_at":1900000000},"seven_day":{"used_percentage":84,"resets_at":1900500000}}}"#;
        assert_eq!(
            capture(input, &path).unwrap(),
            "Claude quota: 5h 12% used | 7d 84% used"
        );
        let bytes = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
        let (windows, note) = load_cache(&path, now_seconds().unwrap()).unwrap();
        assert!(note.is_none());
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, 12.5);
        assert_eq!(windows[0].resets_at, Some(1900000000));
        assert_eq!(windows[1].window_minutes, Some(10080));
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn missing_rate_limits_replaces_old_quota_without_inventing_zero() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.json");
        capture(
            br#"{"rate_limits":{"five_hour":{"used_percentage":40}}}"#,
            &path,
        )
        .unwrap();
        assert_eq!(
            capture(br#"{"session_id":"irrelevant"}"#, &path).unwrap(),
            "Claude quota: waiting for first response"
        );
        let (windows, note) = load_cache(&path, now_seconds().unwrap()).unwrap();
        assert!(windows.is_empty());
        assert!(note.unwrap().contains("unavailable"));
        assert!(
            parse_statusline(
                br#"{"rate_limits":{"five_hour":{"used_percentage":101}}}"#,
                1
            )
            .is_err()
        );
        assert!(
            parse_statusline(
                br#"{"rate_limits":{"five_hour":{"used_percentage":-1}}}"#,
                1
            )
            .is_err()
        );
        assert!(parse_statusline(&vec![b' '; MAX_STATUSLINE_BYTES + 1], 1).is_err());
    }

    #[test]
    fn absent_or_stale_cache_does_not_reuse_quota() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.json");
        assert!(load_cache(&path, 1000).unwrap().0.is_empty());
        let cache = parse_statusline(
            br#"{"rate_limits":{"five_hour":{"used_percentage":99}}}"#,
            1000,
        )
        .unwrap();
        save_cache(&path, &cache).unwrap();
        assert_eq!(load_cache(&path, 1120).unwrap().0.len(), 1);
        assert!(load_cache(&path, 1121).unwrap().0.is_empty());
        assert!(load_cache(&path, 999).unwrap().0.is_empty());
    }

    #[test]
    fn expired_window_does_not_survive_reset_while_other_window_is_current() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.json");
        let cache = parse_statusline(
            br#"{"rate_limits":{"five_hour":{"used_percentage":87,"resets_at":1005},"seven_day":{"used_percentage":21,"resets_at":1050}}}"#,
            1000,
        ).unwrap();
        save_cache(&path, &cache).unwrap();
        let (windows, note) = load_cache(&path, 1006).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].name, "7d");
        assert!(note.is_none());
        let (windows, note) = load_cache(&path, 1051).unwrap();
        assert!(windows.is_empty());
        assert!(note.unwrap().contains("expired"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_and_world_readable_cache() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quota.json");
        save_cache(&path, &parse_statusline(br#"{}"#, 1).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_cache(&path, 1).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = directory.path().join("link.json");
        symlink(&path, &link).unwrap();
        assert!(load_cache(&link, 1).is_err());
    }
}
