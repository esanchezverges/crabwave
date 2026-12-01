//! `crabwave doctor`: checks the runtime tools and explains how to install them.

use std::ffi::OsStr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use tokio::process::Command;

/// Sites change constantly; a yt-dlp older than this probably fails on YouTube.
const YTDLP_MAX_AGE_DAYS: i64 = 60;

pub async fn run() -> Result<()> {
    println!(
        "crabwave {} ({}-{})\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let mpv = version(&crabwave_mpv::program(), &["--no-config"]).await;
    // No config: a `yt-dlp.conf` in the current directory would otherwise be loaded.
    let ytdlp = version(&crabwave_fetch::program(), &["--ignore-config"]).await;
    report("mpv", "CRABWAVE_MPV", mpv.as_deref());
    report("yt-dlp", "CRABWAVE_YTDLP", ytdlp.as_deref());

    if let Some(age) = ytdlp.as_deref().and_then(|v| age_in_days(v, today()))
        && age > YTDLP_MAX_AGE_DAYS
    {
        println!(
            "\n⚠ yt-dlp is {age} days old and may fail. Update it: {}",
            update_hint()
        );
    }
    if mpv.is_none() || ytdlp.is_none() {
        println!("\nInstall what's missing:\n{}", install_hint());
        bail!("missing tools");
    }
    println!("\nall good 🦀");
    Ok(())
}

/// First line of `<program> --version`, trimmed of mpv's copyright notice.
async fn version(program: &OsStr, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .arg("--version")
        .current_dir(std::env::temp_dir())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next()?;
    Some(
        line.split(" Copyright")
            .next()
            .unwrap_or(line)
            .trim()
            .to_owned(),
    )
}

fn report(name: &str, env: &str, version: Option<&str>) {
    match version {
        Some(v) => println!("  ✓ {name:<7} {v}"),
        None => println!("  ✗ {name:<7} not found on PATH (or set {env} to its full path)"),
    }
}

/// yt-dlp versions are release dates: `2026.11.23`, nightlies `2026.11.23.232944`.
fn age_in_days(version: &str, today: i64) -> Option<i64> {
    let mut parts = version.trim().split('.');
    let y = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    let d = parts.next()?.parse().ok()?;
    Some(today - days_from_civil(y, m, d))
}

fn today() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64 / 86_400)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn install_hint() -> String {
    if cfg!(windows) {
        return "  winget install shinchiro.mpv\n  \
                winget install yt-dlp.yt-dlp\n  \
                (or: scoop bucket add extras; scoop install mpv yt-dlp)\n\
                Then open a new terminal so PATH picks them up."
            .into();
    }
    if cfg!(target_os = "macos") {
        return "  brew install mpv yt-dlp".into();
    }
    let distro = linux_distro();
    let like = |names: &[&str]| names.iter().any(|n| distro.iter().any(|d| d == n));
    if like(&["arch"]) {
        "  sudo pacman -S mpv yt-dlp".into()
    } else if like(&["debian", "ubuntu"]) {
        "  sudo apt install mpv pipx && pipx install yt-dlp\n  \
         (apt's own yt-dlp is usually too old to work)"
            .into()
    } else if like(&["fedora", "rhel"]) {
        "  sudo dnf install mpv yt-dlp".into()
    } else {
        "  mpv:    https://mpv.io/installation/\n  \
         yt-dlp: https://github.com/yt-dlp/yt-dlp#installation"
            .into()
    }
}

fn update_hint() -> &'static str {
    if cfg!(windows) {
        "winget upgrade yt-dlp.yt-dlp"
    } else {
        "your package manager, or `yt-dlp -U` if you installed the standalone binary"
    }
}

/// `ID` and `ID_LIKE` from /etc/os-release, e.g. ["endeavouros", "arch"].
fn linux_distro() -> Vec<String> {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    release
        .lines()
        .filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE=")))
        .flat_map(|v| {
            v.trim_matches('"')
                .split_whitespace()
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2026, 12, 1), 20_788);
    }

    #[test]
    fn ytdlp_age() {
        let today = days_from_civil(2026, 12, 1);
        assert_eq!(age_in_days("2026.11.23", today), Some(8));
        assert_eq!(age_in_days("2026.11.23.232944\n", today), Some(8));
        assert_eq!(age_in_days("mpv v0.42.0", today), None);
    }
}
