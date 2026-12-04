// Everything about what dusky puts on switche's status bar .. (the values themselves, how they
// .. read, when they get refreshed, and the pipe they travel over)
//
// The wire format is {"cells": {"<key>": "<text>"}} for a bare value, or
// .. {"cells": {"<key>": {"text": "<text>", "tip": "<hover text>"}}} when there is also something
// .. to say on hover. switche matches the keys against its configured pipe-cells, so a new value
// .. here needs no changes over there.
//
// Note that this is deliberately not part of the gamma code: dusky hands over the two facts and
// .. this module decides how the bar words them, which keeps the formatting testable without a
// .. screen, a config or a running app.


use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use tracing::info;

use crate::config::{Config, GammaPresetSpec};
use crate::dusky::WinDusky;


const STATUS_PIPE : &str = r"\\.\pipe\switche_status_pipe";

const GAMMA_KEY : &str = "dusky.gamma";

/// how often the values are re-sent regardless of changes .. (switche may have restarted since the
/// .. last change-driven push, in which case the bar simply has no value to show)
const HEARTBEAT : Duration = Duration::from_secs (60);

/// whether anything gets pumped at all .. (decided once at startup, so that the gamma-change path
/// .. never has to take the config lock just to find out that it has nothing to do)
static ENABLED : AtomicBool = AtomicBool::new (false);




/// starts pumping, if the configs ask for it .. (called once at startup, after the app state
/// .. exists .. the setting is opt-in, so by default nothing below ever runs)
pub fn start_ticker () {
    if !Config::instance() .check_flag__switche_statusbar_enabled() {
        info! ("switche status bar integration is [DISABLED] .. (set 'switche_statusbar_enabled = true' in the configs to enable it)");
        return
    }
    info! ("switche status bar integration is [ENABLED]");
    ENABLED.store (true, Ordering::Relaxed);
    thread::spawn (|| loop {
        gamma_changed();
        thread::sleep (HEARTBEAT);
    });
}


/// the gamma profile changed .. (pushes immediately, so the bar does not wait for the heartbeat)
pub fn gamma_changed () {
    if !ENABLED.load (Ordering::Relaxed) { return }
    let wd = WinDusky::instance();
    let preset = wd.gamma_preset();
    let (active, name, spec) = (wd.gamma_active(), preset.name(), preset.get());
    push_cell (GAMMA_KEY, &gamma_text (active, name), Some (&gamma_tip (active, name, &spec)));
}





fn gamma_label (active:bool, name:&'static str) -> &'static str {
    if !active { "off" } else if name.is_empty() { "on" } else { name }
}

/// what the cell shows .. (the preset's name, or "off")
fn gamma_text (active:bool, name:&'static str) -> String {
    gamma_label (active, name) .to_string()
}

/// what the cell says on hover .. (the preset's values, so a glance at the bar does not need
/// .. the config to interpret it)
fn gamma_tip (active:bool, name:&'static str, spec:&GammaPresetSpec) -> String {
    if !active { return format! ("'{}' : display default ramp", gamma_label (active, name)) }
    let gbc = &spec.gbc;
    format! (
        "'{}' :  gamma {:.2},  bright {:.2},  contrast {:.2},  {}K",
        gamma_label (active, name), gbc.gamma(), gbc.bright(), gbc.contrast(), spec.color_temp
    )
}



/// sends one cell .. ('tip' is the hover text, or None for a bare value)
pub fn push_cell (key:&str, text:&str, tip:Option <&str>) {
    let payload = payload (key, text, tip);
    // note: the connect/write happens off-thread, so a slow (or absent) switche can never stall
    // .. our own message loop
    thread::spawn (move || {
        let Ok (mut pipe) = std::fs::OpenOptions::new() .write(true) .open (STATUS_PIPE) else { return };
        let _ = pipe.write_all (payload.as_bytes());
        let _ = pipe.flush();
    });
}


/// the whole json message for one cell .. (split out so the exact shape can be tested)
fn payload (key:&str, text:&str, tip:Option <&str>) -> String {
    // a tip turns the value into switche's "rich" form .. (the pipe is plain json, so either shape
    // .. can be sent at any time without any signalling)
    let value = match tip {
        Some (tip) => format! ("{{\"text\":\"{}\",\"tip\":\"{}\"}}", json_escape (text), json_escape (tip)),
        None => format! ("\"{}\"", json_escape (text)),
    };
    format! ("{{\"cells\":{{\"{}\":{}}}}}", json_escape (key), value)
}


fn json_escape (s:&str) -> String {
    let mut out = String::with_capacity (s.len());
    for ch in s.chars() {
        match ch {
            '"'  => out.push_str ("\\\""),
            '\\' => out.push_str ("\\\\"),
            '\n' => out.push_str ("\\n"),
            '\r' => out.push_str ("\\r"),
            '\t' => out.push_str ("\\t"),
            c if (c as u32) < 0x20 => out.push_str (&format! ("\\u{:04x}", c as u32)),
            c => out.push (c),
        }
    }
    out
}




#[cfg (test)]
mod tests {

    use super::*;

    use crate::config::GammaPresetSpec;
    use crate::gamma::GBC;
    /// just a preset's values .. (the whole reason the formatting takes plain values)
    fn spec (gamma:f32, bright:f32, contrast:f32, temp:u32) -> GammaPresetSpec {
        GammaPresetSpec {
            preset : String::new(),
            gbc : GBC::new (gamma, bright, contrast),
            color_temp : temp,
        }
    }

    #[test]
    fn the_cell_reads_the_preset_name () {
        assert_eq! (gamma_text (true, "Dark"), "Dark");
        assert_eq! (gamma_text (false, "Dark"), "off");
        // a preset with no name still has to render as something
        assert_eq! (gamma_text (true, ""), "on");
    }

    #[test]
    fn the_tip_spells_out_the_preset_values () {
        assert_eq! (
            gamma_tip (true, "Dark", &spec (1.10, 0.75, 0.90, 6000)),
            "'Dark' :  gamma 1.10,  bright 0.75,  contrast 0.90,  6000K"
        );
        // all values are always listed, even the neutral ones .. (a preset that only changes the
        // .. color temperature shouldn't look like it is missing something)
        assert_eq! (
            gamma_tip (true, "Normal", &spec (1.0, 1.0, 1.0, 6500)),
            "'Normal' :  gamma 1.00,  bright 1.00,  contrast 1.00,  6500K"
        );
        assert_eq! (gamma_tip (false, "Dark", &spec (1.10, 0.75, 0.90, 6000)), "'off' : display default ramp");
    }

    #[test]
    fn nothing_is_pumped_until_the_configs_ask_for_it () {
        // the integration is opt-in .. and a test process never initialises WinDusky, so a
        // .. missing guard here would panic rather than silently doing nothing
        assert! (!ENABLED.load (Ordering::Relaxed));
        gamma_changed();
    }

    #[test]
    fn plain_values_send_a_bare_string () {
        assert_eq! (payload ("dusky.gamma", "Night", None), r#"{"cells":{"dusky.gamma":"Night"}}"#);
    }

    #[test]
    fn a_tip_sends_the_rich_form () {
        assert_eq! (
            payload ("dusky.gamma", "Dark", Some ("'Dark' :  gamma 1.10,  bright 0.75,  contrast 0.90,  6000K")),
            r#"{"cells":{"dusky.gamma":{"text":"Dark","tip":"'Dark' :  gamma 1.10,  bright 0.75,  contrast 0.90,  6000K"}}}"#
        );
    }

    #[test]
    fn quotes_and_newlines_are_escaped () {
        // a preset name is user config, and a tip may be multi-line
        assert_eq! (json_escape ("a\"b\nc\\d"), "a\\\"b\\nc\\\\d");
        assert_eq! (
            payload ("k", "x\"y", Some ("one\ntwo")),
            r#"{"cells":{"k":{"text":"x\"y","tip":"one\ntwo"}}}"#
        );
    }
}
