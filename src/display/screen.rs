//! Switching the screen's output on and off, so a monitor with no signal
//! goes into standby by itself.
//!
//! The tool is found at run time rather than assumed, so nothing here is tied
//! to one machine:
//! - `REFLECTION_SCREEN_ON` / `REFLECTION_SCREEN_OFF`, if set, are run as
//!   shell commands in place of the tools below.
//! - Under Wayland, `wlopm` (wlr-output-power-management) powers every
//!   output down and up again. The outputs and the window on them are left
//!   as they are, so switching back on restores the picture exactly.
//! - Failing that, `wlr-randr` disables and re-enables each output.
//! - Under X11, `xset dpms force off|on`.

use std::process::Command;

/// Switch every output on or off. Blocking: call it off the UI thread.
/// Returns the tool that did it, or why none could.
pub fn set_power(on: bool) -> Result<&'static str, String> {
    let override_var = if on { "REFLECTION_SCREEN_ON" } else { "REFLECTION_SCREEN_OFF" };
    if let Ok(command) = std::env::var(override_var) {
        return run(Command::new("sh").arg("-c").arg(&command))
            .map(|_| override_var)
            .map_err(|error| format!("{override_var} ({command}): {error}"));
    }

    let state = if on { "on" } else { "off" };
    let mut failures = Vec::new();

    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        match run(Command::new("wlopm").arg(format!("--{state}")).arg("*")) {
            Ok(()) => return Ok("wlopm"),
            Err(error) => failures.push(format!("wlopm: {error}")),
        }

        match wlr_randr(on) {
            Ok(()) => return Ok("wlr-randr"),
            Err(error) => failures.push(format!("wlr-randr: {error}")),
        }
    }

    if std::env::var_os("DISPLAY").is_some() {
        match run(Command::new("xset").args(["dpms", "force", state])) {
            Ok(()) => return Ok("xset"),
            Err(error) => failures.push(format!("xset: {error}")),
        }
    }

    if failures.is_empty() {
        failures.push("no Wayland or X11 display to control".to_string());
    }
    Err(failures.join("; "))
}

/// Run a command to completion, failing on a non-zero exit
fn run(command: &mut Command) -> Result<(), String> {
    let output = command.output().map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{}: {}", output.status, stderr.trim()))
    }
}

/// Toggle each output `wlr-randr` lists (its unindented lines start with the
/// output's name)
fn wlr_randr(on: bool) -> Result<(), String> {
    let listing = Command::new("wlr-randr").output().map_err(|error| error.to_string())?;
    if !listing.status.success() {
        return Err(format!("listing outputs: {}", listing.status));
    }

    let outputs: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    if outputs.is_empty() {
        return Err("no outputs listed".to_string());
    }

    for output in outputs {
        run(Command::new("wlr-randr")
            .arg("--output")
            .arg(&output)
            .arg(if on { "--on" } else { "--off" }))?;
    }
    Ok(())
}
