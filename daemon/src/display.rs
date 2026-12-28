use serde_json::Value;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::process::{Command, Stdio};

// This unit's built-in display. Its mode and scale are read back live
// rather than hardcoded: the mode changes with the panel's refresh rate
// (50 Hz stock, 60 Hz with a modified VBT) and Mutter rejects a mode id
// that does not exist, while the scale is the user's own setting.
const CONNECTOR: &str = "DSI-1";

// The daemon runs as root (see systemd/minibookd.service) but Mutter's
// DisplayConfig interface lives on the session bus of whoever is logged in
// at the built-in seat. Pointing busctl's --address at that user's socket is
// not enough on its own: the session bus authenticates connections by the
// connecting process's real uid (SO_PEERCRED), and empirically rejects root
// outright ("Transport endpoint is not connected"). So busctl must actually
// run as that user. dsi-blank-retry/src/repair.rs solves the same problem
// the same way.
const SEAT: &str = "seat0";

const APPLY_MONITORS_CONFIG_SIGNATURE: &str = "uua(iiduba(ssa{sv}))a{sv}";

/// Everything ApplyMonitorsConfig needs in order to keep the display as it
/// is apart from its transform.
#[derive(Debug, PartialEq)]
struct CurrentConfig {
    serial: String,
    mode_id: String,
    scale: String,
}

/// Parses `busctl --json=short`'s reply to GetCurrentState, whose data is
/// (serial, monitors, logical_monitors, properties).
fn parse_current_state(json: &str) -> Result<CurrentConfig, String> {
    let reply: Value = serde_json::from_str(json).map_err(|e| format!("bad JSON: {e}"))?;
    let data = &reply["data"];
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();

    let serial = data[0].as_u64().ok_or("no serial")?.to_string();
    // monitor: ((connector, vendor, product, serial), modes, properties)
    let monitor = list(&data[1])
        .into_iter()
        .find(|m| m[0][0] == CONNECTOR)
        .ok_or_else(|| format!("no monitor {CONNECTOR}"))?;
    // mode: (id, width, height, rate, preferred_scale, scales, properties)
    let mode_id = list(&monitor[1])
        .iter()
        .find(|m| m[6]["is-current"]["data"] == true)
        .and_then(|m| m[0].as_str().map(String::from))
        .ok_or_else(|| format!("{CONNECTOR} has no current mode"))?;
    // logical monitor: (x, y, scale, transform, primary, monitors, properties)
    let scale = list(&data[2])
        .iter()
        .find(|l| list(&l[5]).iter().any(|m| m[0] == CONNECTOR))
        .and_then(|l| l[2].as_f64())
        .ok_or_else(|| format!("{CONNECTOR} is not in any logical monitor"))?
        .to_string();

    Ok(CurrentConfig {
        serial,
        mode_id,
        scale,
    })
}

/// Parses `loginctl show-* --property=X --value` output; None when the
/// property is empty (e.g. no active session on the seat).
fn parse_loginctl_value(output: &str) -> Option<&str> {
    let value = output.trim();
    (!value.is_empty()).then_some(value)
}

fn loginctl_value(args: &[&str]) -> io::Result<String> {
    let output = Command::new("loginctl")
        .args(args)
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "loginctl {args:?} exited with {}",
            output.status
        )));
    }
    parse_loginctl_value(&String::from_utf8_lossy(&output.stdout))
        .map(String::from)
        .ok_or_else(|| io::Error::other(format!("loginctl {args:?} printed nothing")))
}

/// uid and gid of the user whose session is active on SEAT. The gid comes
/// from the owner of that user's runtime dir, which logind creates.
fn display_owner() -> io::Result<(u32, u32)> {
    let session = loginctl_value(&["show-seat", SEAT, "--property=ActiveSession", "--value"])?;
    let uid = loginctl_value(&["show-session", &session, "--property=User", "--value"])?
        .parse()
        .map_err(io::Error::other)?;
    let gid = std::fs::metadata(format!("/run/user/{uid}"))?.gid();
    Ok((uid, gid))
}

const DISPLAY_CONFIG_CALL: [&str; 4] = [
    "call",
    "org.gnome.Mutter.DisplayConfig",
    "/org/gnome/Mutter/DisplayConfig",
    "org.gnome.Mutter.DisplayConfig",
];

fn reset_rotation_args(config: &CurrentConfig) -> Vec<&str> {
    let mut args = DISPLAY_CONFIG_CALL.to_vec();
    args.extend([
        "ApplyMonitorsConfig",
        APPLY_MONITORS_CONFIG_SIGNATURE,
        &config.serial,
        "1", // method: 1 = temporary, doesn't rewrite monitors.xml, so a
        // manual change made between two of our transitions is only
        // overridden until the next one rather than permanently clobbered
        "1",
        "0",
        "0",
        &config.scale,
        "0",
        "true", // logical_monitors[0]: x, y, scale, transform=normal, primary
        "1",
        CONNECTOR,
        &config.mode_id,
        "0", // monitors[0]: connector, mode_id, {}
        "0", // top-level properties: {}
    ]);
    args
}

/// setpriv's arguments for running busctl as `uid`/`gid` on that user's
/// session bus.
fn setpriv_args(uid: u32, gid: u32, busctl_args: &[&str]) -> Vec<String> {
    let mut args = vec![
        format!("--reuid={uid}"),
        format!("--regid={gid}"),
        "--clear-groups".to_string(),
        "--".to_string(),
        "busctl".to_string(),
        format!("--address=unix:path=/run/user/{uid}/bus"),
        "--json=short".to_string(),
    ];
    args.extend(busctl_args.iter().map(|a| a.to_string()));
    args
}

/// Runs busctl as the given user and returns its stdout.
fn busctl_as(uid: u32, gid: u32, args: &[&str]) -> io::Result<String> {
    let output = Command::new("setpriv")
        .args(setpriv_args(uid, gid, args))
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "busctl as uid {uid} exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Forces Mutter's monitor rotation back to normal (transform=0). Mutter
/// was empirically observed leaving an explicit 90-degree transform in
/// place after the Tablet->Laptop transition, overriding the kernel's
/// panel_orientation correction and showing portrait instead of the
/// correct landscape -- see README's Empirical validation section. This
/// is a workaround for that Mutter behavior, not a fix for our own code,
/// and is best-effort: a failure here doesn't affect keyboard/touchpad
/// safety, so callers should log and continue rather than treat it as fatal.
pub fn reset_rotation() -> io::Result<()> {
    let (uid, gid) = display_owner()?;
    let mut query = DISPLAY_CONFIG_CALL.to_vec();
    query.push("GetCurrentState");
    let config = parse_current_state(&busctl_as(uid, gid, &query)?).map_err(io::Error::other)?;
    busctl_as(uid, gid, &reset_rotation_args(&config)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from this unit's real reply at 60 Hz: one current and one
    /// other mode, with the screen rotated.
    const STATE: &str = r#"{"type":"ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv}","data":[7,[[["DSI-1","unknown","unknown","unknown"],[["1920x1200@59.950",1920,1200,59.95,1.5,[1.0,1.5],{}],["1920x1200@60.000",1920,1200,60.0,1.5,[1.0,1.5],{"is-current":{"type":"b","data":true},"is-preferred":{"type":"b","data":true}}]],{}]],[[0,0,1.5,1,true,[["DSI-1","unknown","unknown","unknown"]],{}]],{}]}"#;

    #[test]
    fn parses_the_live_mode_and_scale() {
        assert_eq!(
            parse_current_state(STATE).unwrap(),
            CurrentConfig {
                serial: "7".to_string(),
                mode_id: "1920x1200@60.000".to_string(),
                scale: "1.5".to_string(),
            }
        );
    }

    #[test]
    fn rejects_replies_without_the_built_in_display() {
        assert!(parse_current_state(&STATE.replace("DSI-1", "HDMI-1")).is_err());
        assert!(parse_current_state(&STATE.replace("is-current", "x")).is_err());
        assert!(parse_current_state("{}").is_err());
        assert!(parse_current_state("").is_err());
    }

    #[test]
    fn builds_expected_busctl_args() {
        let config = parse_current_state(STATE).unwrap();
        assert_eq!(
            reset_rotation_args(&config),
            vec![
                "call",
                "org.gnome.Mutter.DisplayConfig",
                "/org/gnome/Mutter/DisplayConfig",
                "org.gnome.Mutter.DisplayConfig",
                "ApplyMonitorsConfig",
                "uua(iiduba(ssa{sv}))a{sv}",
                "7",
                "1",
                "1",
                "0",
                "0",
                "1.5",
                "0",
                "true",
                "1",
                "DSI-1",
                "1920x1200@60.000",
                "0",
                "0",
            ]
        );
    }

    #[test]
    fn setpriv_targets_the_given_users_bus() {
        assert_eq!(
            setpriv_args(1001, 985, &["call", "x"]),
            vec![
                "--reuid=1001",
                "--regid=985",
                "--clear-groups",
                "--",
                "busctl",
                "--address=unix:path=/run/user/1001/bus",
                "--json=short",
                "call",
                "x",
            ]
        );
    }

    #[test]
    fn parses_loginctl_values() {
        assert_eq!(parse_loginctl_value("3\n"), Some("3"));
        assert_eq!(parse_loginctl_value("\n"), None);
    }
}
