#![allow (non_camel_case_types, non_snake_case, non_upper_case_globals)]

use itertools::Itertools;
use tracing::{debug, info, warn};

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

use crate::config::Config;
use crate::dusky::WinDusky;
use crate::effects::{ColorEffect, ColorEffects};
use crate::luminance::calculate_avg_luminance;
use crate::tray::*;
use crate::types::*;
use crate::win_utils::*;



#[derive (Debug, Clone, Hash, Ord, PartialOrd, Eq, PartialEq)]
pub enum RulesKey {
    Rule_ClassId (String),
    Rule_Exe (String),
}


#[derive (Debug, Clone)]
pub struct RulesValue {
    pub enabled   : bool,
    pub effect    : Option <ColorEffect>,
    pub excl_exes : Option <HashSet <String>>,
}


#[derive (Debug, Default, Copy, Clone)]
pub struct RulesResult {

    pub enabled : bool,
    pub effect  : Option <ColorEffect>,
    // ^^ these are typically derived from looked up rules .. (whether to apply overlay, and what effect to apply)

    pub overridden : bool,
    // ^^ we'll set these for manually un-toggled overlays, and treat as hwnd-exclusions from then on

    pub lum_based : bool,
    // ^^ whether the verdict came from the luminance check (as opposed to explicit exe/class rules)
    // .. only luminance based overlays are subject to post-apply verification / self-healing

    pub lum : Option <u8>,
    // ^^ avg luminance that triggered a luminance based verdict (kept around purely for logging)

    pub elev_excl : bool,
    // ^^ we calc this for hwnds if we're not-elevated, so we can print out warnings on impossible overlay attempts
}

impl From<&RulesValue> for RulesResult {
    fn from (rv: &RulesValue) -> Self {
        RulesResult { enabled:rv.enabled, effect: rv.effect, ..RulesResult::default() }
    }
}

static effect_none : LazyLock<RulesResult> = LazyLock::new (RulesResult::default);

static effect_overriden : LazyLock<RulesResult> = LazyLock::new (|| RulesResult { overridden: true, ..RulesResult::default() });


const AUTO_VERIFY__CREATE_TIMEOUT_MS : u32 = 1200;
// ^^ overlay creation is posted to the overlay-manager thread, so we wait up to this long for it to land
const AUTO_VERIFY__POLL_MS : u32 = 50;






pub struct AutoOverlay {

    pub elevated : bool,
    // ^^ we can capture elevation at init, so we can decide to ignore elevated hwnds if we're not elevated

    pub auto_overlay_enabled : Flag,
    // ^^ whether luminance/rules based auto-overlay is to be enabled .. otherwise, only manual toggles will be available

    pub auto_overlay_lum__thresh : u8,
    // ^^ if enabled, we'll capture and calculate avg luminance of hwnd when first seen (and trigger auto overlay if over threshold)
    // .. A value of 0 means luminance based auto-overlay is to be disabled

    pub auto_overlay_lum__use_bitblt : bool,
    // ^^ whether the confs specify to use BitBlt (the alternate method) instead of the default PrintWindow

    pub auto_overlay_lum__delay_ms : u32,
    // ^^ since many windows even for dark-mode apps come up white before they get painted, we'll add a configurable delay

    pub auto_overlay_lum__verify : bool,
    // ^^ whether to re-check an auto-applied overlay a couple of times to catch 'white flash' false positives

    pub auto_overlay_lum__verify_interval_ms : u32,
    pub auto_overlay_lum__verify_samples : u32,
    // ^^ how often to sample after applying, and how many post-apply samples to take overall
    // .. the first sample is taken one interval after the apply, and the overlay is removed
    // .. once two consecutive samples come up dark

    verifying : RwLock <HashSet <Hwnd>>,
    // ^^ hwnds for which a verification thread is currently in-flight (so we dont stack them)

    auto_overlay_lum__excl_exes : HashSet <String>,
    // ^^ we'll load exclusions to luminance based auto-overlay rule here
    // .. and since this is only loaded at init time, we'll use AtomicRefCell instead of RwLock for efficiency

    rules : HashMap <RulesKey, RulesValue>,
    // ^^ other rules based on exe or window class names can be loaded from config (to trigger auto overlays)

    eval_cache : RwLock <HashMap <Hwnd, RulesResult>>,
    // ^^ the results from evaluation of rules and/or luminance will be cached for efficiency

}


static AUTO_OVERLAY : OnceLock <AutoOverlay> = OnceLock::new();

impl AutoOverlay {

    #[allow (dead_code)]
    pub fn instance() -> &'static AutoOverlay {
        AUTO_OVERLAY .get() .expect ("AutoOverlay not initialised yet !!")
    }

    pub fn init (conf: &Config, effects:&ColorEffects) -> &'static AutoOverlay {

        let elevated = check_cur_proc_elevated().unwrap_or_default();

        let auto_overlay_lum__thresh     = conf.get_auto_overlay_luminance__threshold();
        let auto_overlay_lum__delay_ms   = conf.get_auto_overlay_luminance__delay_ms();
        let auto_overlay_lum__use_bitblt = conf.get_auto_overlay_luminance__use_alternate();

        let auto_overlay_lum__verify             = conf.get_auto_overlay_luminance__verify_after_apply();
        let auto_overlay_lum__verify_interval_ms = conf.get_auto_overlay_luminance__verify_interval_ms();
        let auto_overlay_lum__verify_samples     = conf.get_auto_overlay_luminance__verify_samples();

        info! (
            "lum auto-ov verify: {:?} (interval {}ms, samples {})",
            auto_overlay_lum__verify, auto_overlay_lum__verify_interval_ms, auto_overlay_lum__verify_samples
        );

        let mut auto_overlay_lum__excl_exes : HashSet <String> = HashSet::new();
        conf.get_auto_overlay_luminance__exclusion_exes() .into_iter() .for_each (|s| { auto_overlay_lum__excl_exes .insert(s); } );
        info! ("lum auto-ov excl exes: {:?}", &auto_overlay_lum__excl_exes);

        let mut rules : HashMap <RulesKey, RulesValue> = HashMap::new();
        for exe in conf.get_auto_overlay_exes() {
            //tracing::debug! ("loading auto-overlay exe rule : {:?}", exe);
            let effect = exe.effect .as_ref() .map (|s| effects.find_by_name(s));
            let _ = rules .insert (
                RulesKey::Rule_Exe (exe.exe),
                RulesValue { enabled: true, effect, excl_exes: None }
            );
        }
        for class in conf.get_auto_overlay_window_classes() {
            //tracing::debug! ("loading auto-overlay exe rule : {:?}", class);
            let excl_exes =  (!class.exclusion_exes.is_empty()) .then_some (class.exclusion_exes.into_iter().collect::<HashSet<String>>());
            let effect = class.effect .as_ref() .map (|s| effects.find_by_name(s));
            let _ = rules .insert (
                RulesKey::Rule_ClassId (class.class),
                RulesValue { enabled: true, effect, excl_exes }
            );
        }
        info! ("The following auto-overlay rules were loaded :");
        rules .iter() .sorted_by_key (|t| t.0) .enumerate() .for_each (|(i,t)| info!("{:?}.{:?}", i+1, t));

        let auto_overlay_enabled = Flag::new (auto_overlay_lum__thresh > 0  ||  !rules.is_empty());

        let eval_cache = RwLock::new (HashMap::default());

        AUTO_OVERLAY.get_or_init ( move ||
            AutoOverlay {
                elevated, auto_overlay_enabled, auto_overlay_lum__thresh, auto_overlay_lum__excl_exes,
                auto_overlay_lum__use_bitblt, auto_overlay_lum__delay_ms, rules, eval_cache,
                auto_overlay_lum__verify, auto_overlay_lum__verify_interval_ms,
                auto_overlay_lum__verify_samples, verifying : RwLock::new (HashSet::new()),
            }
        )

    }

    pub fn toggle_auto_overlay_enabled (&self) -> bool {
        let enabled = !self.auto_overlay_enabled.toggle();
        info! ("Auto-overlay [{}]", if enabled {"enabled"} else {"disabled"});
        update_tray__auto_overlay_enable (enabled);
        enabled
    }


    pub fn register_user_unapplied (&self, hwnd:Hwnd) {
        info! ("Registering user un-toggle of overlay: {hwnd:?} .. (Override added!)");
        let mut eval_cache = self.eval_cache.write().unwrap();
        if let Some(result) = eval_cache .get_mut (&hwnd) {
            result.enabled = false; result.overridden = true;
        } else {
            eval_cache .insert (hwnd, *effect_overriden);
        }
        let n_overrides = eval_cache .iter() .filter (|(_,r)| r.overridden) .count();
        update_tray__override_added (hwnd);
        update_tray__overrides_count (n_overrides);
    }
    pub fn remove_override (&self, hwnd:Hwnd) {
        info! ("Removing user override record for {hwnd:?}!");
        let mut eval_cache = self.eval_cache.write().unwrap();
        if eval_cache.remove (&hwnd) .is_some() {
            update_tray__override_removed (hwnd);
        };
        let n_overrides = eval_cache .iter() .filter (|(_,r)| r.overridden) .count();
        update_tray__overrides_count(n_overrides);
    }
    pub fn clear_user_overrides (&self) {
        let mut eval_cache = self.eval_cache.write().unwrap();
        let n_overrides = eval_cache .iter() .filter (|(_,r)| r.overridden) .count();
        info! ("Clearing all {:?} user-initiated rules overrides (and {:?} hwnd eval results)!", n_overrides, eval_cache.len());
        eval_cache .clear();
        update_tray__overrides_count(0);
    }


    pub fn check_rule_cached (&self, hwnd: Hwnd) -> Option <RulesResult> {
        let eval_cache = self.eval_cache.read().unwrap();
        eval_cache .get (&hwnd) .copied()
    }
    pub fn update_cached_rule_result_effect (&self, hwnd: Hwnd, effect:ColorEffect) {
        if let Some(result) = self.eval_cache.write().unwrap().get_mut(&hwnd) {
            //tracing::debug!("found cached result for {:?} .. {:?}", hwnd, &result);
            result.effect.replace(effect);
        }
    }

    /// Remember that an auto-overlay on this hwnd turned out to be a false positive (i.e. under the flash the window is dark)
    /// .. the verdict is cached as 'dark', so it wont be re-applied on subsequent foregrounds (until user clears overrides)
    fn mark_auto_dark (&self, hwnd:Hwnd) {
        let mut eval_cache = self.eval_cache.write().unwrap();
        let entry = eval_cache .entry (hwnd) .or_default();
        if !entry.overridden {
            entry.enabled = false;
            entry.effect = None;
            debug! ("Cached 'dark' verdict for {:?} .. auto-overlay will not re-apply until overrides are cleared", hwnd);
        }
    }

    /// After an auto-applied overlay lands, re-check the target a couple times .. if it has settled dark, remove the overlay
    /// This handles 'dark-mode windows that briefly paint white when restored from a cold hideaway' false positives
    fn schedule_auto_verify (&'static self, hwnd:Hwnd, wd:&'static WinDusky) {
        if !self.auto_overlay_lum__verify || self.auto_overlay_lum__thresh == 0 { return }
        // only ever have one verification run in-flight per hwnd
        if !self.verifying.write().unwrap().insert (hwnd) {
            debug! ("Auto-verify already in-flight for {:?} .. not scheduling another", hwnd);
            return
        }
        thread::spawn ( move || {
            self.verify_auto_overlay (hwnd, wd);
            self.verifying.write().unwrap().remove (&hwnd);
        } );
    }

    /// Waits for the (async) overlay creation to land, confirming meanwhile that the window still exists and the user hasnt taken over
    fn wait_for_auto_overlay (&self, hwnd:Hwnd, wd:&WinDusky, timeout_ms:u32) -> bool {
        let mut waited_ms = 0;
        while waited_ms < timeout_ms {
            if !check_window_exists (hwnd) { return false }
            if self.check_rule_cached (hwnd) .is_some_and (|r| r.overridden) { return false }
            if wd.is_auto_overlay (hwnd) { return true }
            thread::sleep (Duration::from_millis (AUTO_VERIFY__POLL_MS as _));
            waited_ms += AUTO_VERIFY__POLL_MS;
        }
        false
    }

    fn verify_auto_overlay (&'static self, hwnd:Hwnd, wd:&'static WinDusky) {

        if !self.wait_for_auto_overlay (hwnd, wd, AUTO_VERIFY__CREATE_TIMEOUT_MS) {
            debug! ("Auto-verify for {:?} bailing .. overlay never landed (or window/user changed meanwhile)", hwnd);
            return
        }

        let mut dark_streak = 0u32;
        let mut samples_taken = 0u32;

        for sample in 1..=self.auto_overlay_lum__verify_samples {

            // space the samples out .. note the first one is also taken one interval after the apply,
            // which gives the target a bit of time to finish whatever transition it was doing
            thread::sleep (Duration::from_millis (self.auto_overlay_lum__verify_interval_ms as _));

            // bail if the window went away, the overlay is gone, or the user manually took the overlay over
            if !check_window_exists (hwnd)
                || !wd.is_auto_overlay (hwnd)
                || self.check_rule_cached (hwnd) .is_some_and (|r| r.overridden)
            {
                debug! ("Auto-verify for {:?} aborted at sample {} .. window/overlay/user state changed", hwnd, sample);
                return
            }

            samples_taken = sample;

            match calculate_avg_luminance (hwnd, self.auto_overlay_lum__use_bitblt) {
                Some (lum) if lum != u8::MIN && lum != u8::MAX => {
                    debug! ("Auto-verify sample {} for {:?}: avg lum {} (thresh {})", sample, hwnd, lum, self.auto_overlay_lum__thresh);
                    if lum > self.auto_overlay_lum__thresh {
                        // the window is bright at this point .. our overlay may well be correct, so reset the streak
                        // (if it goes dark again later, we'll need two more consecutive dark samples to act on it)
                        dark_streak = 0;
                    } else {
                        dark_streak += 1;
                        // two consecutive dark samples mean the window has settled dark under the transient flash
                        if dark_streak >= 2 { break }
                    }
                }
                other => {
                    debug! ("Auto-verify sample {} for {:?}: inconclusive ({:?}) .. ignoring", sample, hwnd, other);
                    dark_streak = 0
                }
            }
        }

        // only strip the overlay once we've confirmed it settled dark
        if dark_streak < 2 {
            debug! ("Auto-applied overlay on {:?} passed verification in {} samples .. keeping it", hwnd, samples_taken);
            return
        }

        let exe = get_exe_by_hwnd (hwnd) .unwrap_or_else (|| "?".into());
        warn! ( "Auto-applied overlay on {:?} [{:?}] verified dark across {} consecutive samples (threshold {}, after {} samples) .. removing overlay!",
                hwnd, exe, dark_streak, self.auto_overlay_lum__thresh, samples_taken
        );
        self.mark_auto_dark (hwnd);
        wd.post_req__overlay_remove_auto (hwnd);
    }

    pub fn re_check_rule (&self, hwnd: Hwnd, info: &ProcessInfo) -> RulesResult {

        let mut result = self.eval_rules (hwnd, info);

        let mut eval_cache = self.eval_cache.write().unwrap();
        if result.enabled && result.effect.is_none() {
            let effect = Some (ColorEffects::instance().default);
            result = RulesResult { overridden: false, effect, ..result }
        }
        eval_cache .insert (hwnd, result);
        result
    }

    fn eval_rules (&self, hwnd:Hwnd, info:&ProcessInfo) -> RulesResult {

        //tracing::debug! ("Evaluating rules for new {:?}", hwnd);

        if !check_window_visible(hwnd) || check_window_cloaked(hwnd) {
            return *effect_none
        }

        let elev_excl = !self.elevated && info.elev;

        // resolve any explicit exe/class rule first .. those are deliberate user intent, so they take precedence
        // for classification (and are never subjected to the luminance false-positive self-healing)
        // .. and since a rule verdict always beats luminance, we can skip the screen capture entirely for these
        let class = get_win_class_by_hwnd (hwnd);
        if let Some (result) = self.rules .get (& RulesKey::Rule_ClassId (class)) {
            if result.excl_exes.as_ref() .is_some_and (|h| h.contains(&info.exe)) {
                // explicitly excluded from this class rule .. treat as a hard exclusion, no capture needed
                return *effect_none
            }
            return RulesResult { elev_excl, ..result.into() }
        }
        if let Some (result) = self.rules .get (& RulesKey::Rule_Exe (info.exe.clone())) {
            return RulesResult { elev_excl, ..result.into() }
        }

        // no explicit rule applies, so we fall back to luminance based classification (unless disabled for this exe)
        if self.auto_overlay_lum__thresh > 0  &&  !self.auto_overlay_lum__excl_exes .contains (&info.exe) {
            if let Some (measured) = calculate_avg_luminance (hwnd, self.auto_overlay_lum__use_bitblt) {
                //tracing::debug! ("got luminance {:?} for {:?}", measured, hwnd);
                if measured != u8::MIN  &&  measured != u8::MAX  &&  measured > self.auto_overlay_lum__thresh {
                    // ^^ we disable [0, 255] values as that typically means the window hasnt painted itself etc
                    // ^^ and since we do multiple evals for first-seen hwnds, we'll just come back to this later
                    return RulesResult { enabled:true, lum_based:true, lum:Some (measured), elev_excl, ..RulesResult::default() }
                }
                // we keep the measured lum around for logging, even when it doesnt clear the threshold
                return RulesResult { lum:Some (measured), ..*effect_none }
            }
        }

        *effect_none
    }


    /// Log an enabled auto-overlay verdict (with its pass and reason), then post the (async) creation request
    /// .. luminance based verdicts also schedule a post-apply verification so a transient white flash can be self-healed
    fn apply_auto_overlay (&'static self, hwnd:Hwnd, result:RulesResult, pass:u8, exe:&str, wd:&'static WinDusky) {
        let RulesResult { effect, lum_based, lum, .. } = result;
        let effect = effect.unwrap_or (wd.effects.default);
        let reason = if lum_based { format!("lum {}", lum.unwrap_or_default()) } else { "rule matched".into() };
        info! ( "Auto-overlay (check {}) for {:?} [{:?}] : {} .. applying overlay", pass, hwnd, exe, reason );
        wd.post_req__overlay_create_auto (hwnd, effect);
        if lum_based { self.schedule_auto_verify (hwnd, wd); }
    }


    pub fn handle_auto_overlay (&'static self, hwnd:Hwnd, info:ProcessInfo, wd: &'static WinDusky) {

        // So we got an hwnd that doesnt have overlay yet, and we wanna see if auto-overlay rules apply to it

        if wd.check_fs_mode() { return }
        if !self.auto_overlay_enabled.is_set() { return }

        // next we'll check if we have have evaluated auto-overlay rules for this previously
        let result = self.check_rule_cached (hwnd);

        if let Some ( RulesResult { enabled: false, .. } ) = result {
            return;
        }

        if let Some ( r @ RulesResult { enabled: true, ..} ) = result {
            // a prior verdict is on record (e.g. the overlay was dropped when the window was hidden/cloaked) ..
            // .. so this is a re-apply rather than a new discovery, and we keep it at debug to limit log noise
            info! ("Re-applying cached auto-overlay result for {:?} [{:?}] (lum-based: {})", hwnd, &info.exe, r.lum_based);
            wd.post_req__overlay_create_auto (hwnd, r.effect.unwrap_or (wd.effects.default));
            if r.lum_based { self.schedule_auto_verify (hwnd, wd); }
            return
        }


        // so looks like this is first ever fgnd for this, so we'd like to eval from scratch ..
        // .. but eval for luminance requires screen cap, so we'll spawn thread to do all that
        // (we pass along the already fetched proc-info so the eval and its retries wont have to re-query the process)
        thread::spawn ( move || {

            debug! ("Evaluating auto-overlay for newly fgnd {:?} (initial delay {}ms)", hwnd, self.auto_overlay_lum__delay_ms);

            // further, doing a screen cap too early (esp with BitBlt) can capture not-quite-painted hwnds
            // .. so we'll put up a small delay before we go about the hwnd screen capture business
            thread::sleep (Duration::from_millis (self.auto_overlay_lum__delay_ms as _));

            let result = self.re_check_rule(hwnd, &info);

            // but we'll ditch early if elevation restrictions apply (i.e this guy is elev but we're not)
            if let RulesResult { elev_excl: true, .. } = result {
                warn! ("!! WARNING !! .. WinDusky is NOT Elevated. Cannot overlay elevated {:?}", hwnd);
                return;
            }

            // otherwise, if it passed rules, we can go ahead and request an overlay creation
            if result.enabled {
                self.apply_auto_overlay (hwnd, result, 1, &info.exe, wd);
                return
            }
            debug! ("No auto-overlay indicated for {:?} [{:?}] [lum:{:?}] on pass 1 .. retrying in 300ms", hwnd, &info.exe, result.lum);

            // however, as seen before, it takes time for some windows to get all their properties after newly created hwnds report fgnd
            // .. so we'll just sit on delays and check it a couple times (just like done in switche/krusty etc)
            // The easiest way to test the utility of this is prob to start something like perfmon.exe w/ and w/o delay-waits
            // (note these retries are for the 'not bright yet' case, e.g. a light app captured before it painted)

            thread::sleep (Duration::from_millis(300));

            if wd.has_overlay (&hwnd) { return }
            let result = self.re_check_rule(hwnd, &info);
            if result.enabled {
                self.apply_auto_overlay (hwnd, result, 2, &info.exe, wd);
                return
            }
            debug! ("No auto-overlay indicated for {:?} [{:?}] [lum:{:?}] on pass 2 .. retrying in 500ms", hwnd, &info.exe, result.lum);

            thread::sleep (Duration::from_millis(500));

            if wd.has_overlay(&hwnd) { return }
            let result = self.re_check_rule(hwnd, &info);
            if result.enabled {
                self.apply_auto_overlay (hwnd, result, 3, &info.exe, wd);
            } else {
                info! ("No auto-overlay indicated for {:?} [{:?}] [lum:{:?}] after 3 checks!", hwnd, &info.exe, result.lum);
            }

        } );

    }


}







