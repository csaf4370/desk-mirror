use std::{fs, process::Command, thread, time::Duration};

use dbus::blocking::Connection;
use sdl2::surface::Surface;
use serde_json::Value;

use dbus::message::MatchRule;
use dbus::message::MessageType;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
/* ===================== CONFIG ===================== */

const STATE_DIR: &str = "/tmp/desk-mirror";
const STATE_FILE: &str = "/tmp/desk-mirror/state.json";
const FROZEN_IMG: &str = "/tmp/desk-mirror/frozen.bmp";

// Change if needed, or make configurable later
const TARGET_OUTPUT: &str = "HDMI-1";

/* ===================== PUBLIC API ===================== */

/// Returns true if Cinnamon Screensaver is available
pub fn is_supported() -> bool {
    Command::new("which")
        .arg("cinnamon-screensaver-command")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Freeze-aware lock hook
///
/// Safe to call even if Cinnamon is not installed.
/// If unsupported, this function is a no-op.
pub fn lock_with_frozen_frame(frozen_surface: &Surface) {
    if !is_supported() {
        eprintln!("[freeze_lock] Cinnamon screensaver not detected — skipping freeze lock");
        return;
    }

    if let Err(e) = inner_lock(frozen_surface) {
        eprintln!("[freeze_lock] failed: {e}");
        // fail silently — never block the user from locking
        fallback_lock();
    }
}

/* ===================== INTERNAL ===================== */

fn inner_lock(frozen_surface: &Surface) -> Result<(), String> {
    fs::create_dir_all(STATE_DIR).map_err(|e| e.to_string())?;

    save_frozen_frame(frozen_surface)?;
    let xrandr_state = capture_xrandr_state()?;
    let screensaver_bg = capture_screensaver_bg()?;

    save_state(&xrandr_state, &screensaver_bg)?;

    apply_frozen_background()?;
    enable_target_only(TARGET_OUTPUT)?;

    lock_screen()?;
    wait_for_unlock()?;

    restore_state()?;
    Ok(())
}

/* ===================== CAPTURE ===================== */

fn save_frozen_frame(surface: &Surface) -> Result<(), String> {
    surface
        .save_bmp(FROZEN_IMG)
        .map_err(|e| format!("save bmp failed: {e}"))
}

fn capture_xrandr_state() -> Result<String, String> {
    let out = Command::new("xrandr")
        .arg("--current")
        .output()
        .map_err(|e| e.to_string())?;

    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn capture_screensaver_bg() -> Result<String, String> {
    let out = Command::new("gsettings")
        .args(["get", "org.cinnamon.desktop.screensaver", "picture-uri"])
        .output()
        .map_err(|e| e.to_string())?;

    Ok(String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_matches('\'')
        .to_string())
}

/* ===================== STATE ===================== */

fn save_state(xrandr: &str, bg: &str) -> Result<(), String> {
    let json = serde_json::json!({
        "xrandr": xrandr,
        "bg": bg
    });

    fs::write(STATE_FILE, json.to_string()).map_err(|e| e.to_string())
}

fn restore_state() -> Result<(), String> {
    let data = fs::read_to_string(STATE_FILE).map_err(|e| e.to_string())?;
    let parsed: Value = serde_json::from_str(&data).map_err(|e| e.to_string())?;

    let bg = parsed["bg"].as_str().ok_or("bg missing")?;
    let xrandr = parsed["xrandr"].as_str().ok_or("xrandr missing")?;

    restore_screensaver_bg(bg)?;
    restore_xrandr(xrandr)?;
    Ok(())
}

/* ===================== APPLY ===================== */

fn apply_frozen_background() -> Result<(), String> {
    Command::new("gsettings")
        .args([
            "set",
            "org.cinnamon.desktop.screensaver",
            "picture-uri",
            &format!("file://{}", FROZEN_IMG),
        ])
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn restore_screensaver_bg(bg: &str) -> Result<(), String> {
    Command::new("gsettings")
        .args(["set", "org.cinnamon.desktop.screensaver", "picture-uri", bg])
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn enable_target_only(target: &str) -> Result<(), String> {
    let out = Command::new("sh")
        .arg("-c")
        .arg("xrandr | grep ' connected' | cut -d' ' -f1")
        .output()
        .map_err(|e| e.to_string())?;

    let outputs = String::from_utf8_lossy(&out.stdout);

    let mut cmd = String::from("xrandr ");

    for o in outputs.lines() {
        if o == target {
            cmd.push_str(&format!("--output {} --auto --primary ", o));
        } else {
            cmd.push_str(&format!("--output {} --off ", o));
        }
    }

    Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn restore_xrandr(script: &str) -> Result<(), String> {
    Command::new("sh")
        .arg("-c")
        .arg(script)
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

/* ===================== LOCK ===================== */

fn lock_screen() -> Result<(), String> {
    Command::new("cinnamon-screensaver-command")
        .arg("--lock")
        .status()
        .map_err(|e| e.to_string())?;

    Ok(())
}

fn wait_for_unlock() -> Result<(), String> {
    let conn = Connection::new_session().map_err(|e| e.to_string())?;

    let unlocked = Arc::new(AtomicBool::new(false));
    let unlocked_clone = unlocked.clone();

    // Build match rule properly
    let mut rule = MatchRule::new();
    rule.msg_type = Some(MessageType::Signal);
    rule.interface = Some("org.cinnamon.ScreenSaver".into());

    // conn.add_match(rule, move |msg: dbus::message::Message, _conn, _| {
    //     if let Ok(state) = msg.read1::<bool>() {
    //         // Cinnamon emits false when unlocked
    //         if !state {
    //             unlocked_clone.store(true, Ordering::SeqCst);
    //         }
    //     }
    //     true
    // })
    // .map_err(|e| e.to_string())?;
    conn.add_match(rule, move |(active,): (bool,), _conn, _msg| {
        if !active {
            unlocked_clone.store(true, Ordering::SeqCst);
        }
        true
    })
    .map_err(|e| e.to_string())?;

    // Process events until unlocked
    while !unlocked.load(Ordering::SeqCst) {
        conn.process(Duration::from_millis(1000))
            .map_err(|e| e.to_string())?;
    }

    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}

/* ===================== FALLBACK ===================== */

fn fallback_lock() {
    let _ = Command::new("loginctl").arg("lock-session").spawn();
}
