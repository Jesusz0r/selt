//! Non-blocking alert sound playback for terminal, agent, verify, and schedule events.
//!
//! Uses a single lazy background worker thread that coalesces queued bursts and cancels
//! any previous still-playing sound child so rapid Settings previews never overlap or
//! stall the UI thread.

use std::sync::{OnceLock, mpsc};

use selt_shared::preferences::{AlertSound, SoundAlertsConfig, SoundEvent};

/// Resolve the sound to play for `event` given the user's preferences and window focus.
pub fn resolve_alert_sound(
    prefs: &SoundAlertsConfig,
    event: SoundEvent,
    window_focused: bool,
) -> Option<AlertSound> {
    if !prefs.enabled || (prefs.only_when_unfocused && window_focused) {
        return None;
    }
    let sound = prefs.sound_for(event);
    (sound != AlertSound::Off).then_some(sound)
}

#[cfg(target_os = "macos")]
fn macos_sound_path(sound: AlertSound) -> Option<String> {
    let name = sound.macos_system_sound_name()?;
    Some(format!("/System/Library/Sounds/{name}.aiff"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn linux_sound_id(sound: AlertSound) -> Option<&'static str> {
    match sound {
        AlertSound::Off => None,
        AlertSound::Ping => Some("message-new-instant"),
        AlertSound::Glass | AlertSound::Hero => Some("complete"),
        AlertSound::Pop => Some("message"),
        AlertSound::Tink => Some("bell"),
        AlertSound::Submarine | AlertSound::Purr => Some("dialog-information"),
        AlertSound::Funk | AlertSound::Sosumi => Some("dialog-warning"),
        AlertSound::Basso => Some("dialog-error"),
    }
}

#[cfg(unix)]
fn spawn_sound_player(sound: AlertSound) -> Option<std::process::Child> {
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    {
        let path = macos_sound_path(sound)?;
        if !std::path::Path::new(&path).is_file() {
            return None;
        }
        Command::new("/usr/bin/afplay")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let id = linux_sound_id(sound)?;
        Command::new("canberra-gtk-play")
            .args(["-i", id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }
}

#[cfg(unix)]
fn sound_worker() -> Option<&'static mpsc::Sender<AlertSound>> {
    static TX: OnceLock<Option<mpsc::Sender<AlertSound>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<AlertSound>();
        std::thread::Builder::new()
            .name("selt-sound".to_string())
            .spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                use std::time::Duration;

                let mut active: Option<std::process::Child> = None;
                loop {
                    if let Some(child) = active.as_mut()
                        && !matches!(child.try_wait(), Ok(None))
                    {
                        active = None;
                    }
                    let next = if active.is_some() {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(s) => Some(s),
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        rx.recv().ok()
                    };
                    let Some(mut sound) = next else {
                        break;
                    };
                    while let Ok(newer) = rx.try_recv() {
                        sound = newer;
                    }
                    if let Some(mut child) = active.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    if sound != AlertSound::Off {
                        active = spawn_sound_player(sound);
                    }
                }
                if let Some(mut child) = active.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}

/// Queue `sound` for non-blocking playback on the background audio worker thread.
///
/// Safe no-op for `AlertSound::Off`, during unit tests (`cfg!(test)`), or when no
/// platform player is available.
pub fn play_alert_sound(sound: AlertSound) {
    if sound == AlertSound::Off || cfg!(test) {
        return;
    }
    #[cfg(unix)]
    if let Some(tx) = sound_worker() {
        let _ = tx.send(sound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_alert_sound_respects_enabled_focus_and_off() {
        let mut prefs = SoundAlertsConfig::default();
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::Blocked, true),
            Some(AlertSound::Ping)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::TaskDone, true),
            Some(AlertSound::Glass)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::RunFailed, true),
            Some(AlertSound::Basso)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::VerifyPassed, true),
            Some(AlertSound::Hero)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::VerifyFailed, true),
            Some(AlertSound::Sosumi)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::Scheduled, true),
            Some(AlertSound::Pop)
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::TerminalBell, true),
            Some(AlertSound::Tink)
        );

        prefs.only_when_unfocused = true;
        assert_eq!(resolve_alert_sound(&prefs, SoundEvent::Blocked, true), None);
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::Blocked, false),
            Some(AlertSound::Ping)
        );

        prefs.set_sound(SoundEvent::Blocked, AlertSound::Off);
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::Blocked, false),
            None
        );
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::TaskDone, false),
            Some(AlertSound::Glass)
        );

        prefs.enabled = false;
        assert_eq!(
            resolve_alert_sound(&prefs, SoundEvent::TaskDone, false),
            None
        );
    }

    #[test]
    fn play_alert_sound_is_noop_in_tests_and_macos_paths_map_cleanly() {
        for sound in AlertSound::ALL {
            play_alert_sound(sound);
            #[cfg(target_os = "macos")]
            {
                let path = macos_sound_path(sound);
                if sound == AlertSound::Off {
                    assert!(path.is_none());
                } else {
                    let p = path.expect("non-Off sound maps to macOS path");
                    assert!(p.starts_with("/System/Library/Sounds/"));
                    assert!(p.ends_with(".aiff"));
                }
            }
        }
    }
}
