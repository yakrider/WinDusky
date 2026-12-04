#![allow (non_snake_case, non_upper_case_globals)]

use std::ops::Not;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{OnceLock, RwLock};
use std::{fs, io};

use tracing::{info, warn, Level};
use tracing::metadata::LevelFilter;
use tracing_appender::non_blocking;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::fmt::time::LocalTime;
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload::Handle;
use tracing_subscriber::{reload, Layer, Registry};

use windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS;
use windows::Win32::UI::Magnification::MAGCOLOREFFECT;

use toml_edit::{DocumentMut, Item, Table, Value};
use itertools::Itertools;

use crate::*;
use crate::keys::VKey;



#[derive (Debug)]
pub struct Config {
    pub toml     : RwLock <Option <DocumentMut>>,
    pub default  : DocumentMut,
    pub loglevel : RwLock <Option <Handle <LevelFilter, Registry>>>,
}



#[derive ()]
pub struct HotKey {
    pub key : VKey,
    pub modifiers : Vec <VKey>,
}
impl std::fmt::Debug for HotKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mods = self.modifiers.iter().map (|m| format!("{:?}", m)) .join(" + ");
        write! (f, "{} + {:?}", mods, self.key)
    }
}
impl HotKey {
    pub fn hk_mod (&self) -> HOT_KEY_MODIFIERS {
        self.modifiers .iter() .flat_map (|&k| HOT_KEY_MODIFIERS::try_from(k).ok()) .reduce (|a, e| a | e) .unwrap_or_default()
    }
}


#[derive (Debug)]
pub struct AutoOverlayExe {
    pub exe : String,
    pub effect : Option<String>,
}


#[derive (Debug)]
pub struct AutoOverlayClass {
    pub class : String,
    pub effect : Option<String>,
    pub exclusion_exes : Vec<String>,
}



#[derive (Debug)]
pub struct DynamicEffectSpec {
    pub brightness : f32,   // brightness : -1.0 .. 1.0
    pub contrast   : f32,   // contrast   :  0.0 .. 2.0
    pub saturation : f32,   // saturation :  0.0 .. 2.0
    pub hue_rotate : f32,   // hue_rotate :    0 .. 360
}

impl DynamicEffectSpec {
    pub fn new (brightness:f32, contrast:f32, saturation:f32, hue_rotate:f32) -> DynamicEffectSpec {
        DynamicEffectSpec { brightness, contrast, saturation, hue_rotate }
    }
    pub fn effect (&self) -> MAGCOLOREFFECT {
        effects::compose_dynamic (self)
    }
}


#[derive (Debug)]
pub struct ColorEffectSpec {
    pub name   : String,
    pub effect : MAGCOLOREFFECT,
}


#[derive (Debug, Clone)]
pub struct GammaPresetSpec {
    pub preset : String,
    pub gbc : gamma::GBC,
    pub color_temp : u32,
}



// first some module level helper functions ..
/// Returns the directory of the currently running executable
fn get_app_dir () -> Option<PathBuf> {
    std::env::current_exe().ok() .and_then (|p| p.parent() .map (|p| p.to_path_buf()))
}

/// Checks whether a path is readonly .. note: this is not a good indicator of whether the path is writeable by a user
fn _is_writeable (path: &Path) -> bool {
    if let Ok(metadata) = fs::metadata(path) {
        metadata.permissions().readonly().not()
        // ^^ doesnt work .. its a direct read-only flag check, orthogonal to user-role based permissions
    } else { false }
}

/// Checks whether a path is writeable by the current user by attempting to open/create a file in write mode
fn is_writeable (path: &Path) -> bool {
    fs::OpenOptions::new().write(true).create(true).truncate(false).open(path).is_ok()
    // note that ^^ this is similar to 'touch' and will create an empty file if it doesnt exist
}

/// Returns the newest dated log file in the given directory (ignoring the rolling appender's 'latest' symlink)
fn get_newest_log_file (dir:&Path) -> Option <PathBuf> {
    fs::read_dir (dir) .ok()?
        .filter_map (|e| e.ok())
        .filter (|e| {
            let fname = e.file_name();
            let fname = fname.to_string_lossy();
            fname .starts_with ("WinDusky_log_")
                && fname .ends_with (".log")
                && fname .as_ref() != "WinDusky_log_latest_.log"
        })
        .filter_map (|e| e.metadata() .ok() .filter (|m| m.is_file()) .and_then (|m| m.modified() .ok()) .map (|t| (t, e.path())) )
        .max_by_key (|(t, _)| *t)
        .map (|(_, p)| p)
}


// TOML distinguishes integers from floats .. so when reading numeric config values, accept either form
// (e.g. a value written as `1` rather than `1.0`, or vice versa)
fn value_as_float (v:&Value) -> Option <f32> {
    v.as_float() .map (|n| n as f32)
        .or_else (|| v.as_integer() .map (|n| n as f32))
}
fn item_as_float (item:&Item) -> Option <f32> {
    item.as_float() .map (|n| n as f32)
        .or_else (|| item.as_integer() .map (|n| n as f32))
}
fn value_as_u32 (v:&Value) -> Option <u32> {
    v.as_integer() .map (|n| n as u32)
        .or_else (|| v.as_float() .map (|n| n as u32))
}




impl Config {

    pub fn instance () -> &'static Config {
        static INSTANCE: OnceLock <Config> = OnceLock::new();
        INSTANCE .get_or_init ( || {
            let conf = Config {
                toml    : RwLock::new (None),
                default : DocumentMut::from_str (include_str!("../WinDusky.conf.toml")).unwrap(),
                // ^^ our switche.conf.toml is at root of project, the include_str macro will load the contents at compile time
                loglevel : RwLock::new (None),
            };
            conf.load();
            conf
        } )
    }

    pub const CONF_FILE_NAME  : &'static str = "WinDusky.conf.toml";

    /// Suffix we append to the config-file name for its (single-slot) backup, which lives in the same
    /// directory as the config itself .. e.g. 'WinDusky.conf.toml.bkp'
    pub const CONF_BKP_SUFFIX : &'static str = ".bkp";


    fn get_config_file (&self) -> Option<PathBuf> {
        let app_dir_loc = get_app_dir() .map (|p| p.join (Self::CONF_FILE_NAME));
        //println! ("app_dir_loc: {:?}", app_dir_loc);
        //win_apis::write_win_dbg_string (&format!("SWITCHE : app_dir_loc: {:?}", &app_dir_loc));
        if app_dir_loc.as_ref() .is_some_and (|p| is_writeable(p)) {
            return app_dir_loc;
        }
        let app_data_dir = dirs::data_local_dir() .map (|p| p.join ("WinDusky"));
        if app_data_dir .as_ref() .is_some_and (|p| !p.exists()) {
            let _ = fs::create_dir (app_data_dir.as_ref().unwrap());
        }
        let app_data_dir_loc = app_data_dir .map (|p| p.join (Self::CONF_FILE_NAME));
        //println! ("app_data_dir_loc: {:?}", app_data_dir_loc);
        //win_apis::write_win_dbg_string (&format!("WINDUSKY : app_data_dir_loc: {:?}", &app_data_dir_loc));

        if app_data_dir_loc .as_ref() .is_some_and (|p| is_writeable(p)) {
            return app_data_dir_loc;
        }
        None
    }
    pub fn get_config_loc (&self) -> Option<PathBuf> {
        if let Some (conf_path) = self.get_config_file() {
            if let Some (conf_loc) = conf_path.parent() {
                return Some (conf_loc.to_path_buf());
        } }
        None
    }
    /// Path of the config's single-slot backup file, which is kept right next to the config itself
    pub fn get_config_bkp_file (&self) -> Option<PathBuf> {
        let conf_path = self.get_config_file()?;
        let mut bkp_name = conf_path.file_name()?.to_os_string();
        bkp_name.push (Self::CONF_BKP_SUFFIX);
        Some (conf_path.with_file_name (bkp_name))
    }


    pub fn trigger_config_loc_open (&'static self) {
        if let Some(conf_loc) = self.get_config_loc() {
            if let Err (code) = win_utils::shell_open_path (&conf_loc) {
                warn! ("[open-conf-loc] could not open {:?} (shell-execute code {})", conf_loc, code);
            }
        }
    }
    pub fn trigger_config_file_edit (&'static self) {
        if let Some(conf_path) = self.get_config_file() {
            if let Err (code) = win_utils::shell_open_path (&conf_path) {
                warn! ("[edit-config] could not open {:?} (shell-execute code {})", conf_path, code);
            }
        }
    }
    /// Opens the latest log file (the rolling appender's 'latest' symlink) in its default application
    pub fn trigger_log_file_open (&'static self) {
        let Some (log_loc) = self.get_config_loc() else {
            warn! ("[open-log] no usable log location");
            return
        };
        let latest_log = log_loc .join ("WinDusky_log_latest_.log");
        // note: we open the symlink's target rather than the symlink itself .. shell-execute refuses
        // .. symlink paths outright, and the appender rotates the link anyway, so the dated log is what we want to show
        let latest_target = fs::read_link (&latest_log) .ok()
            .map (|t| if t.is_absolute() { t } else { log_loc .join (t) });
        let Some (log_file) = latest_target .filter (|t| t.is_file()) .or_else (|| get_newest_log_file (&log_loc)) else {
            warn! ("[open-log] no log files found in {:?} .. opening the folder instead", log_loc);
            if let Err (code) = win_utils::shell_open_path (&log_loc) {
                warn! ("[open-log] could not open the log folder either (shell-execute code {})", code);
            }
            return
        };
        info! ("[open-log] opening {:?}", log_file);
        if let Err (code) = win_utils::shell_open_path (&log_file) {
            warn! ("[open-log] shell-open failed for {:?} (shell-execute code {})", log_file, code);
        }
    }
    /// Copies the current on-disk config out to its single-slot backup (same dir), and reports whether
    /// the config file is therefore safe to overwrite.
    ///
    /// We only skip the copy when there is nothing to lose, i.e. when the config file does not exist
    /// (first run), is empty, or is still exactly the packaged default. In that last case we also
    /// deliberately leave any existing backup alone, so a second (or third) reset cannot replace a
    /// backup holding the user's real customizations with default content.
    fn backup_config_file (&self) -> bool {
        let Some (conf_path) = self.get_config_file() else {
            return true // no usable config location .. nothing can be persisted (nor protected)
        };
        let Ok (metadata) = fs::metadata (&conf_path) else {
            return true // no existing config file .. nothing to back up
        };
        if !metadata.is_file() || metadata.len() == 0 {
            return true
        }
        match fs::read_to_string (&conf_path) {
            Ok (cfg_str) if cfg_str == self.default.to_string() => return true,
            Ok (_) => {}
            // if we cant read it as text, we'll still copy it byte for byte below .. (eg non-utf8 edits)
            Err (e) => warn! ("[conf-backup] could not read {:?} ({}) .. copying it as raw bytes", conf_path, e),
        }
        let Some (bkp_path) = self.get_config_bkp_file() else {
            warn! ("[conf-backup] could not determine a backup path for {:?}", conf_path);
            return false
        };
        if let Err (e) = fs::copy (&conf_path, &bkp_path) {
            warn! ("[conf-backup] failed to copy {:?} to {:?} : {}", conf_path, bkp_path, e);
            return false
        }
        info! ("[conf-backup] backed up {:?} to {:?}", conf_path, bkp_path);
        true
    }


    /// Resets the config to the packaged default and writes that back over the on-disk config.
    ///
    /// Since a reset discards all user customizations, the config being reset is first copied to its
    /// single-slot backup (see backup_config_file), and the overwrite only proceeds if that copy
    /// succeeded .. (returns whether the reset was applied)
    pub fn trigger_config_file_reset (&self) -> bool {
        if !self.backup_config_file() {
            warn! ("[conf-reset] could not back up the existing config .. leaving it untouched rather than overwriting it");
            return false
        }
        self.toml.write().unwrap() .replace (self.default.clone());
        if !self.write_back_toml() {
            warn! ("[conf-reset] config was reset in memory, but could not be written to disk");
            return false
        }
        true
    }


    pub fn load (&self) {
        let Some (toml) = self.read_config_file() else {
            // there's no writeable location, or the file was empty, or we failed to read or parse it ..
            // .. so we'll load the packaged defaults and write those back (keeping a backup of whatever
            // .. the config file held before, see trigger_config_file_reset)
            self.trigger_config_file_reset();
            return
        };
        self.toml.write().unwrap().replace(toml);
    }

    /// Reads and parses the config file, logging why it couldnt be used (in which case it returns None)
    fn read_config_file (&self) -> Option <DocumentMut> {
        let Some (conf_path) = self.get_config_file() else {
            warn! ("[conf-load] no writeable config location found .. falling back to packaged defaults");
            return None
        };
        let cfg_str = match fs::read_to_string (&conf_path) {
            Ok (cfg_str) => cfg_str,
            Err (e) if e.kind() == io::ErrorKind::NotFound => {
                info! ("[conf-load] no config file at {:?} .. using packaged defaults", conf_path);
                return None
            }
            Err (e) => {
                warn! ("[conf-load] could not read {:?} ({}) .. using packaged defaults", conf_path, e);
                return None
            }
        };
        if cfg_str.trim().is_empty() {
            info! ("[conf-load] config file at {:?} is empty .. using packaged defaults", conf_path);
            return None
        }
        match DocumentMut::from_str (&cfg_str) {
            Ok (toml) => Some (toml),
            Err (e) => {
                warn! ("[conf-load] could not parse {:?} ({}) .. using packaged defaults", conf_path, e);
                None
        }   }
    }

    pub fn _reload_log_level (&self) {
        // we'll revisit log-subscriber setup in case there was a switch from disabled to enabled
        // (but note we still want to have the initial setup_log_subscriber called direct from main first to keep around the flush guard)
        let _ = self.setup_log_subscriber();
        let log_level = self.get_log_level();
        warn! ("Setting log-level to {:?}", log_level.into_level());
        self.loglevel.write().unwrap().as_ref() .map (|h| {
            h.modify (|f| *f = log_level)
        } );
    }

    // ^^ todo .. this is weird .. looks like it was setup so logging could be switched to enabled later, but doing so doesnt save the guard
    // .. either check to ensure all's still well, or make it such that 'disabled' simply means log-level  error, or disallow runtime changes

    #[ allow (clippy::result_unit_err) ]
    pub fn setup_log_subscriber (&self) -> Result <WorkerGuard, ()> {
        // todo .. ^^ prob use actual errors, though little utility here

        if self.check_flag__logging_enabled().not() ||  self.loglevel.read().unwrap().is_some() {
            return Err(())
        }

        if let Some(log_loc) = self.get_config_loc() {

            let log_appender = RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("WinDusky_log_")
                .filename_suffix("log")
                .latest_symlink ("WinDusky_log_latest_.log")
                .max_log_files(7)
                .build(log_loc)
                .map_err (|_e| ())?;

            let (nb_log_appender, guard) = non_blocking (log_appender);

            let (level_filter, filter_handle) = reload::Layer::new(self.get_log_level());

            *self.loglevel.write().unwrap() = Some(filter_handle.clone());

            let timer = LocalTime::new ( ::time::format_description::parse (
                "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]"
            ).unwrap() );

            let file_subscriber = tracing_subscriber::fmt::Layer::new()
                .with_writer(nb_log_appender)
                .with_ansi(false) .with_timer(timer.clone()) .with_filter(level_filter);

            let console_subscriber = tracing_subscriber::fmt::Layer::new()
                .with_ansi(true) .with_timer(timer.clone()) //.with_filter(filter_handle)
                .with_writer ( io::stderr.with_min_level(Level::WARN) .or_else(io::stdout) );

            tracing_subscriber::registry() .with (file_subscriber) .with (console_subscriber) .init();

            return Ok(guard)
        }
        Err(())
    }


    fn write_back_toml (&self) -> bool {
        //debug! ("write_back_toml");
        let Some (conf_path) = self.get_config_file() else { return false };
        let toml_str = self.toml.read().unwrap().as_ref() .map (|d| d.to_string()) .unwrap_or_default();
        if let Err (e) = fs::write (&conf_path, toml_str) {
            warn! ("[conf-write] failed to write {:?} : {}", conf_path, e);
            return false
        }
        true
    }
    #[allow (dead_code)]
    fn write_back_toml_if_changed (&'static self) {
        let conf_path = self.get_config_file();
        if conf_path.is_none() { return }
        let toml_str = self.toml.read().unwrap().as_ref() .map (|d| d.to_string()) .unwrap_or_default();
        let old_toml_str = fs::read_to_string (conf_path.as_ref().unwrap()) .unwrap_or_default();
        if toml_str != old_toml_str {
            let _ = fs::write (conf_path.as_ref().unwrap(), toml_str);
        }
    }



    fn check_flag (&self, flag_name:&str) -> bool {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(flag_name))
            .and_then (|t| t.as_bool())
            .unwrap_or (self.default.get(flag_name).unwrap().as_bool().unwrap())
    }

    fn get_float (&self, key:&str) -> f32 {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(key)) .and_then (item_as_float)
            .unwrap_or_else (|| self.default.get(key) .and_then (item_as_float) .unwrap_or_default())
    }

    fn get_string (&self, key:&str) -> String {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(key))
            .and_then (|t| t.as_str()) .map (|s| s.to_string())
            .unwrap_or ( self.default.get(key) .and_then (|t| t.as_str()) .map (|s| s.to_string()) .unwrap_or_default() )
    }

    fn get_string_array (&self, key:&str) -> Vec<String> {
        self.toml.read().unwrap() .as_ref()
            .and_then (|t| t.get(key))
            .and_then (|t| t.as_array())
            .map (|t| t.iter() .filter_map (|v| v.as_str().map(|s| s.to_string())) .collect())
            .unwrap_or (
                self.default.get(key) .and_then (|t| t.as_array())
                    .map (|t| t.iter() .filter_map (|v| v.as_str().map(|s| s.to_string())) .collect())
                    .unwrap_or_default()
            )
    }


    pub fn check_dusky_conf_version_match (&self) -> bool {
        let toml_guard = self.toml.read().unwrap();
        let Some (toml) = toml_guard.as_ref() else { return true };
        // ^^ nothing is loaded when even the reset fallback couldnt be written (eg no config path at all)
        let conf_version = toml .get("dusky_conf_version")
            .and_then (item_as_float) .unwrap_or_default();
        info! ("Using user conf WinDusky.conf.toml with version string : {:?}", conf_version);

        let default_conf_version = self.default.get("dusky_conf_version")
            .and_then (item_as_float) .unwrap_or_default();

        if conf_version != default_conf_version {
            warn! (" !!! WARNING !!! CONF VERSION MISMATCH : Expected {:?} .. Found {:?}", default_conf_version, conf_version);
            return false
        }
        true
    }


    pub fn check_flag__logging_enabled (&self) -> bool {
        self.check_flag ("logging_enabled")
    }
    /// whether we push anything to switche's status bar .. (opt-in: running switche is not a
    /// .. requirement of running dusky, so nothing is pumped unless the configs ask for it)
    pub fn check_flag__switche_statusbar_enabled (&self) -> bool {
        self.check_flag ("switche_statusbar_enabled")
    }
    pub fn get_log_level (&self) -> LevelFilter {
        if !self.check_flag__logging_enabled() {
            return LevelFilter::OFF;
        }
        match self.get_string("logging_level").as_str() {
            "TRACE" => LevelFilter::TRACE,
            "DEBUG" => LevelFilter::DEBUG,
            "WARN"  => LevelFilter::WARN,
            "ERROR" => LevelFilter::ERROR,
            "OFF"   => LevelFilter::OFF,
        //  "INFO"  => LevelFilter::INFO,
            _       => LevelFilter::INFO,
        }
    }



    fn get_hotkey (&self, conf_key:&str) -> Option<HotKey> {
        if let Some(toml) = self.toml.read().unwrap() .as_ref() {
            if let Some(key) = {
                toml .get(conf_key) .and_then (|t| t.get("key")) .and_then (|k| k.as_str()) .and_then (|s| VKey::from_str(s).ok())
            } {
                let modifiers = toml .get(conf_key) .and_then (|t| t.get("modifiers"))
                    .and_then (|ms| ms.as_array())
                    .map (|t| t.iter() .filter_map (|m| m.as_str() .and_then (|s| VKey::from_str(s).ok())) .collect())
                    .unwrap_or_default();
                return Some ( HotKey {key, modifiers} )
            }
        }
        None
    }

    pub fn get_hotkey__effect_toggle (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__effect_toggle") }

    pub fn get_hotkey__fullscreen_toggle (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__fullscreeen_toggle") }

    pub fn get_hotkey__next_effect  (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__next_effect") }
    pub fn get_hotkey__prev_effect  (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__prev_effect") }

    pub fn get_hotkey__clear_overlays  (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__clear_overlays") }
    pub fn get_hotkey__clear_overrides (&self)  -> Option<HotKey> { self.get_hotkey ("hotkey__clear_overrides") }

    pub fn get_hotkey__gamma_preset_toggle  (&self) -> Option<HotKey> { self.get_hotkey ("hotkey__gamma_preset_toggle") }
    pub fn get_hotkey__gamma_preset_reapply (&self) -> Option<HotKey> { self.get_hotkey ("hotkey__gamma_preset_reapply") }
    pub fn get_hotkey__next_gamma_preset (&self)    -> Option<HotKey> { self.get_hotkey ("hotkey__next_gamma_preset") }
    pub fn get_hotkey__prev_gamma_preset (&self)    -> Option<HotKey> { self.get_hotkey ("hotkey__prev_gamma_preset") }

    pub fn get_hotkey__screen_mag_toggle (&self) -> Option<HotKey> { self.get_hotkey ("hotkey__screen_magnification_toggle") }
    pub fn get_hotkey__next_mag_level (&self)    -> Option<HotKey> { self.get_hotkey ("hotkey__next_magnification_level") }
    pub fn get_hotkey__prev_mag_level (&self)    -> Option<HotKey> { self.get_hotkey ("hotkey__prev_magnification_level") }



    pub fn get_auto_overlay_luminance__threshold (&self) -> u8 {
        let lum_fl = self.get_float ("auto_overlay_luminance__threshold");
        (u8::MAX as f32 * lum_fl.clamp(0.0, 1.0)) as u8
    }

    pub fn get_auto_overlay_luminance__delay_ms (&self) -> u32 {
        self.get_float ("auto_overlay_luminance__delay_ms") as u32
    }

    pub fn get_auto_overlay_luminance__exclusion_exes (&self) -> Vec<String> {
        self.get_string_array ("auto_overlay_luminance__exclusion_exes")
    }

    pub fn get_auto_overlay_luminance__verify_after_apply (&self) -> bool {
        self.check_flag ("auto_overlay_luminance__verify_after_apply")
    }
    pub fn get_auto_overlay_luminance__verify_interval_ms (&self) -> u32 {
        self.get_float ("auto_overlay_luminance__verify_interval_ms") .max(0.0) as u32
    }
    pub fn get_auto_overlay_luminance__verify_samples (&self) -> u32 {
        (self.get_float ("auto_overlay_luminance__verify_samples") as u32) .max(2)
    }

    pub fn get_auto_overlay_luminance__use_alternate (&self) -> bool {
        self.check_flag ("auto_overlay_luminance__use_alternate_method")
    }


    fn parse_auto_overlay_exe (v : &Value) -> Option <AutoOverlayExe> {
        if let Some(entry) = v .as_inline_table() {
            if let Some(exe) = entry .get("exe") .and_then (|s| s.as_str() .map (|s| s.to_string())) {
                let effect = entry .get("effect") .and_then (|s| s.as_str() .map (|s| s.to_string())) .filter (|eff| eff != "default");
                let result = AutoOverlayExe {exe, effect};
                //tracing::debug! ("parsed auto-overlay-exe entry: {:?}", &result);
                return Some ( result )
            }
        }
        None
    }
    pub fn get_auto_overlay_exes (&self) -> Vec<AutoOverlayExe> {
        if let Some(toml) = self.toml.read().unwrap().as_ref() {
            return toml .get ("auto_overlay_exes") .and_then (|t| t.as_array())
                .map (|t| t.iter() .filter_map (Self::parse_auto_overlay_exe) .collect())
                .unwrap_or_default()
        }
        vec![]
    }


    fn parse_auto_overlay_window_class (v : &Value) -> Option <AutoOverlayClass> {
        if let Some(entry) = v .as_inline_table() {
            if let Some(class) = entry .get("class_name") .and_then (|s| s.as_str() .map (|s| s.to_string())) {
                let effect = entry .get("effect")
                    .and_then (|s| s.as_str() .map (|s| s.to_string()))
                    .filter (|eff| eff != "default");
                let exclusion_exes = entry .get("exclusion_exes")
                    .and_then (|s| s.as_array())
                    .map (|a| a.iter() .filter_map (|s| s.as_str().map(|s| s.to_string())) .collect::<Vec<_>>())
                    .unwrap_or_default();
                let result = AutoOverlayClass { class, effect, exclusion_exes };
                //tracing::debug! ("parsed auto-overlay-class entry: {:?}", &result);
                return Some (result)
            }
        }
        None
    }
    pub fn get_auto_overlay_window_classes (&self) -> Vec<AutoOverlayClass> {
        if let Some(toml) = self.toml.read().unwrap().as_ref() {
            return toml .get ("auto_overlay_window_classes") .and_then (|t| t.as_array())
                .map (|t| t.iter() .filter_map (Self::parse_auto_overlay_window_class) .collect())
                .unwrap_or_default()
        }
        vec![]
    }



    pub fn parse_color_effect (table : &Table) -> Option <ColorEffectSpec> {
        if let Some (name) = table .get("effect") .and_then (|s| s.as_str() .map (|s| s.to_string())) {
            if let Some (Item::Value (Value::Array(arr))) = table .get("transform") {
                let matrix: Vec<f32> = arr.iter() .filter_map (|v|
                    v.as_float() .or_else (|| v.as_integer() .map (|i| i as f64)) .map (|f| f as f32)
                ) .collect();
                if matrix.len() == 25 {
                    let mut transform = [0.0f32; 25];
                    transform.copy_from_slice (&matrix);
                    let effect = MAGCOLOREFFECT { transform };
                    return Some ( ColorEffectSpec { name, effect } )
                }
            }
            else if let Some (Item::Value (Value::InlineTable(table))) = table .get("dynamic") {
                let brightness = table .get("brightness") .and_then (value_as_float) .unwrap_or (1.0);
                let contrast   = table .get("contrast")   .and_then (value_as_float) .unwrap_or (1.0);
                let saturation = table .get("saturation") .and_then (value_as_float) .unwrap_or (1.0);
                let hue_rotate = table .get("hue_rotate") .and_then (value_as_float) .unwrap_or (0.0);

                let spec = DynamicEffectSpec::new (brightness, contrast, saturation, hue_rotate);
                //tracing::debug! ("loading: {spec:?}");
                return Some ( ColorEffectSpec { name, effect: spec.effect() } )
            }
        }
        None
    }
    pub fn get_color_effects (&self) -> Vec<ColorEffectSpec> {
        if let Some(toml) = self.toml.read().unwrap().as_ref() {
            return toml .get ("effects") .and_then (|t| t.as_array_of_tables())
                .map (|t| t.iter() .filter_map (Self::parse_color_effect) .collect())
                .unwrap_or_default()
        }
        vec![]
    }


    pub fn get_effects_cycle_order (&self) -> Vec<String> {
        self.get_string_array ("effects_cycle_order")
    }

    pub fn get_effects_default (&self) -> String {
        self.get_string ("effects_default")
    }
    pub fn get_effects_full_screen_default (&self) -> String {
        self.get_string ("effects_full_screen_default")
    }




    pub fn get_gamma_cycle_order (&self) -> Vec<String> {
        self.get_string_array ("gamma_presets_cycle_order")
    }

    pub fn get_gamma_default (&self) -> String {
        self.get_string ("gamma_preset_default")
    }

    pub fn check_flag__gamma_at_startup (&self) -> bool {
        self.check_flag ("apply_gamma_preset_at_startup")
    }
    pub fn check_flag__gamma_guard_enabled (&self) -> bool {
        self.check_flag ("gamma_guard_enabled")
    }

    fn parse_gamma_preset (v: &Value) -> Option <GammaPresetSpec> {
        let entry = v .as_inline_table()?;
        let preset     = entry .get ("preset")     .and_then (|s| s.as_str()     .map(|s| s.to_string()))?;
        let gamma      = entry .get ("gamma")      .and_then (value_as_float)?;
        let bright     = entry .get ("brightness") .and_then (value_as_float)?;
        let contrast   = entry .get ("contrast")   .and_then (value_as_float)?;
        let color_temp = entry .get ("color_temp") .and_then (value_as_u32)?;

        let gbc = gamma::GBC::new (gamma, bright, contrast);
        Some ( GammaPresetSpec { preset, gbc, color_temp } )
    }

    pub fn get_gamma_presets (&self) -> Vec <GammaPresetSpec> {
        if let Some(toml) = self.toml.read().unwrap().as_ref() {
            return toml .get ("gamma_presets") .and_then (|t| t.as_array())
                .map (|t| t.iter() .filter_map (Self::parse_gamma_preset) .collect())
                .unwrap_or_default();
        }
        vec![]
    }


}
