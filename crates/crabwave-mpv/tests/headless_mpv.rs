//! Runs a real mpv with `--ao=null` against a generated WAV file. Skips if mpv is missing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use crabwave_core::player::PlayerCmd;
use crabwave_mpv::Mpv;
use tokio::time::sleep;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crabwave-test-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 8 kHz mono 16-bit sine wave.
fn write_wav(path: &Path, seconds: u32) -> std::io::Result<()> {
    let rate = 8_000u32;
    let samples = rate * seconds;
    let mut out = Vec::with_capacity(44 + samples as usize * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(samples * 2).to_le_bytes());
    for i in 0..samples {
        let s = ((i as f64 * 440.0 * std::f64::consts::TAU / rate as f64).sin() * 8_000.0) as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, out)
}

async fn wait_for_position(mpv: &Mpv) -> Result<i64> {
    for _ in 0..100 {
        if let Some(p) = mpv.position_ms().await? {
            return Ok(p);
        }
        sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("mpv never reported a position")
}

fn assert_near(actual: i64, expected: i64, tolerance: i64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "position {actual}, expected {expected} ± {tolerance}"
    );
}

/// False (and the test should return) if mpv is missing and allowed to be.
fn have_mpv() -> bool {
    if std::process::Command::new(crabwave_mpv::program())
        .arg("--version")
        .output()
        .is_ok()
    {
        return true;
    }
    // CI sets this so a missing mpv fails loudly instead of skipping.
    assert!(
        std::env::var_os("CRABWAVE_REQUIRE_MPV").is_none(),
        "mpv not installed"
    );
    eprintln!("skipping: mpv not installed");
    false
}

#[tokio::test]
async fn load_seek_pause_and_stop() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let dir = scratch_dir("mpv");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 10)?;

    let (mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    assert_eq!(mpv.position_ms().await?, None, "nothing loaded yet");

    mpv.load(&wav, 2_000, true).await?;
    assert_near(wait_for_position(&mpv).await?, 2_000, 30);
    sleep(Duration::from_millis(300)).await;
    assert_near(mpv.position_ms().await?.unwrap(), 2_000, 30); // still paused

    mpv.set_paused(false).await?;
    sleep(Duration::from_millis(500)).await;
    assert_near(mpv.position_ms().await?.unwrap(), 2_500, 150);

    mpv.set_paused(true).await?;
    mpv.seek(7_000).await?;
    // Check after resuming: while paused after a seek, `--ao=null` reports the
    // position minus its fake ~180 ms buffer (real outputs report it exactly).
    mpv.set_paused(false).await?;
    sleep(Duration::from_millis(300)).await;
    assert_near(mpv.position_ms().await?.unwrap(), 7_300, 150);

    mpv.stop().await?;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(mpv.position_ms().await?, None, "stopped");

    mpv.quit().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// Files from other peers are played as media, never followed to other files or URLs.
#[tokio::test]
async fn speed_nudges_are_applied_and_capped() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let dir = scratch_dir("speed");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 5)?;
    let (mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    mpv.load(&wav, 0, false).await?;
    wait_for_position(&mpv).await?;

    mpv.apply(PlayerCmd::SetSpeed(1_005), |_| None).await?;
    assert!((mpv.speed().await? - 1.005).abs() < 1e-9);
    // Only small nudges: never past 0.9x-1.1x.
    mpv.set_speed(2_000).await?;
    assert!((mpv.speed().await? - 1.1).abs() < 1e-9);
    mpv.set_speed(1_000).await?;
    assert_eq!(mpv.speed().await?, 1.0);

    mpv.quit().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn volume_is_set_capped_and_kept_across_tracks() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let dir = scratch_dir("volume");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 5)?;
    let (mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    assert_eq!(mpv.volume().await?, 100.0, "full by default");

    mpv.set_volume(40).await?;
    assert_eq!(mpv.volume().await?, 40.0);
    // A new track keeps it.
    mpv.load(&wav, 0, false).await?;
    wait_for_position(&mpv).await?;
    mpv.load(&wav, 1_000, true).await?;
    wait_for_position(&mpv).await?;
    assert_eq!(mpv.volume().await?, 40.0);

    // Never above 100: mpv would amplify (and distort).
    mpv.set_volume(250).await?;
    assert_eq!(mpv.volume().await?, 100.0);
    mpv.set_volume(0).await?;
    assert_eq!(mpv.volume().await?, 0.0);

    mpv.quit().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn references_inside_files_are_not_followed() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let dir = scratch_dir("refs");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 10)?;
    // What a hostile "audio" file could be: a playlist pointing elsewhere.
    let playlist = dir.join("evil.webm");
    std::fs::write(&playlist, format!("#EXTM3U\n{}\n", wav.display()))?;
    let edl = dir.join("evil2.webm");
    std::fs::write(&edl, format!("# mpv EDL v0\n{},0,5\n", wav.display()))?;

    let (mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    for file in [&playlist, &edl] {
        mpv.load(file, 0, false).await?;
        sleep(Duration::from_millis(800)).await;
        assert_eq!(
            mpv.position_ms().await?,
            None,
            "{} was followed to the WAV",
            file.display()
        );
    }
    // The real file still plays.
    mpv.load(&wav, 0, false).await?;
    wait_for_position(&mpv).await?;
    mpv.quit().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// The IPC channel leaves nothing in the filesystem for another user to find or squat.
#[cfg(unix)]
#[tokio::test]
async fn ipc_uses_no_socket_file() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let sockets = || -> Vec<String> {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&format!("crabwave-mpv-{}-", std::process::id())))
            .collect()
    };
    let (mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    assert_eq!(mpv.position_ms().await?, None, "IPC works");
    assert!(sockets().is_empty(), "{:?}", sockets());
    mpv.quit().await;
    Ok(())
}

/// An mpv that stops answering for a while (e.g. its main thread waits for an audio device
/// to wake up after a long pause) fails commands with `Timeout`, not a dead connection, and
/// is usable again once it catches up, without mixing up late replies.
#[cfg(unix)]
#[tokio::test]
async fn a_stalled_mpv_times_out_then_recovers() -> Result<()> {
    if !have_mpv() {
        return Ok(());
    }
    let dir = scratch_dir("stall");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 10)?;

    let (mut mpv, _events) = Mpv::spawn(&["--ao=null"]).await?;
    mpv.set_reply_timeout(Duration::from_millis(300));
    mpv.load(&wav, 3_000, true).await?;
    assert_near(wait_for_position(&mpv).await?, 3_000, 30);

    let pid = mpv.pid().expect("mpv runs").to_string();
    let signal = |sig: &str| {
        let status = std::process::Command::new("kill")
            .args([sig, &pid])
            .status()
            .expect("kill runs");
        assert!(status.success());
    };
    signal("-STOP");
    let err = mpv.position_ms().await.unwrap_err();
    assert!(crabwave_mpv::is_timeout(&err), "{err:#}");
    let err = mpv.seek(5_000).await.unwrap_err();
    assert!(crabwave_mpv::is_timeout(&err), "{err:#}");
    signal("-CONT");

    // The seek sent during the stall still happens, and each reply reaches its own request.
    sleep(Duration::from_millis(200)).await;
    assert_near(mpv.position_ms().await?.unwrap(), 5_000, 250);
    assert_eq!(mpv.volume().await?, 100.0);

    mpv.quit().await;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
