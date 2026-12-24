//! Enhanced local Windows TTS engine supporting both Windows OneCore voices
//! (`Yaoyao`, `Kangkang`, Win11 Natural Voices) and classic SAPI5 voices (`Huihui`, `Zira`),
//! speaking cleaned text via SSML (`SPF_IS_XML`) with natural clause/sentence pauses.

use crate::platform::speech::preprocess::{build_sapi_ssml, SpeechSegment};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Speech::{
    IEnumSpObjectTokens, ISpObjectToken, ISpObjectTokenCategory, ISpVoice, SpObjectTokenCategory,
    SpVoice, SPCAT_VOICES, SPF_ASYNC, SPF_IS_NOT_XML, SPF_IS_XML, SPF_PURGEBEFORESPEAK, SPRS_DONE,
    SPVOICESTATUS,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SapiWaitOutcome {
    Completed,
    Cancelled,
    FallbackPoll,
}

/// Zero-poll kernel wait on SAPI5's `ISpVoice::SpeakCompleteEvent()` + `cancel_event`.
///
/// **Ownership contract**: `complete_event` is owned by SAPI5 (`ISpVoice`) and MUST NEVER
/// be passed to `CloseHandle`.
unsafe fn wait_sapi_completion_handles(
    complete_event: HANDLE,
    cancel_event: HANDLE,
    cancel: &AtomicBool,
) -> SapiWaitOutcome {
    if cancel.load(Ordering::Relaxed) {
        return SapiWaitOutcome::Cancelled;
    }
    if complete_event.0.is_null() || complete_event.is_invalid() {
        return SapiWaitOutcome::FallbackPoll;
    }
    let has_cancel_event = !cancel_event.0.is_null() && !cancel_event.is_invalid();
    if has_cancel_event {
        let handles = [complete_event, cancel_event];
        let waited = WaitForMultipleObjects(&handles, false, INFINITE);
        if waited == WAIT_OBJECT_0 {
            return if cancel.load(Ordering::Relaxed) {
                SapiWaitOutcome::Cancelled
            } else {
                SapiWaitOutcome::Completed
            };
        }
        if waited.0 == WAIT_OBJECT_0.0 + 1 {
            return if cancel.load(Ordering::Relaxed) {
                SapiWaitOutcome::Cancelled
            } else {
                SapiWaitOutcome::FallbackPoll
            };
        }
        return SapiWaitOutcome::FallbackPoll;
    }
    // Defensive fallback when caller passed no cancel_event handle: wait directly on
    // SAPI's complete_event in short slices so AtomicBool cancellation still works.
    loop {
        if cancel.load(Ordering::Relaxed) {
            return SapiWaitOutcome::Cancelled;
        }
        if WaitForSingleObject(complete_event, 50) == WAIT_OBJECT_0 {
            return SapiWaitOutcome::Completed;
        }
    }
}

const ONECORE_VOICES_CAT: PCWSTR =
    w!("HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech_OneCore\\Voices");

/// Cached local COM `ISpVoice` session owned by the speech worker thread (STA COM apartment).
#[derive(Default)]
pub struct LocalSapiSession {
    voice: Option<ISpVoice>,
    default_voice: Option<ISpObjectToken>,
    voice_cache: HashMap<&'static str, Option<ISpObjectToken>>,
}

impl LocalSapiSession {
    pub fn new() -> Self {
        Self {
            voice: None,
            default_voice: None,
            voice_cache: HashMap::new(),
        }
    }

    pub fn purge(&self) {
        if let Some(ref v) = self.voice {
            unsafe {
                let _ = v.Speak(
                    PCWSTR::null(),
                    (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                    None,
                );
            }
        }
    }

    fn ensure_voice(&mut self) -> Result<(), String> {
        if self.voice.is_some() {
            return Ok(());
        }
        let v: ISpVoice = unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_ALL) }
            .map_err(|_| "Windows 本地语音引擎不可用，请检查系统语音功能。".to_string())?;
        self.default_voice = unsafe { v.GetVoice().ok() };
        self.voice = Some(v);
        Ok(())
    }

    /// Speak pre-cleaned `segments` grouped by language, selecting the highest-quality
    /// available OneCore or SAPI5 voice per language and honoring `<break>` SSML pauses.
    pub fn speak_segments(
        &mut self,
        segments: &[SpeechSegment],
        sapi_rate: i32,
        cancel: &AtomicBool,
        cancel_event: HANDLE,
    ) -> Result<(), String> {
        if segments.is_empty() || cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.ensure_voice()?;

        // Group consecutive same-language segments into SSML batches for seamless voice switching
        let mut idx = 0usize;
        while idx < segments.len() {
            if cancel.load(Ordering::Relaxed) {
                self.purge();
                return Ok(());
            }
            let lang = segments[idx].lang;
            let mut end = idx + 1;
            while end < segments.len() && segments[end].lang == lang {
                end += 1;
            }
            let group = &segments[idx..end];
            idx = end;

            let matched = self
                .voice_cache
                .entry(lang)
                .or_insert_with(|| unsafe { find_best_local_voice_for_lang(lang) });

            let Some(ref v) = self.voice else {
                return Err("Windows 本地语音引擎未就绪。".into());
            };
            unsafe {
                let _ = v.SetRate(sapi_rate.clamp(-10, 10));
                if let Some(ref tok) = matched {
                    let _ = v.SetVoice(tok);
                } else if let Some(ref def_tok) = self.default_voice {
                    let _ = v.SetVoice(def_tok);
                }

                let ssml = build_sapi_ssml(group);
                let wide_xml = HSTRING::from(ssml.as_str());
                let xml_flags = (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0 | SPF_IS_XML.0) as u32;
                let spoke = if v.Speak(PCWSTR(wide_xml.as_ptr()), xml_flags, None).is_ok() {
                    true
                } else {
                    // Fallback to plain text if a third-party SAPI5 voice rejects SSML
                    let plain = group
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let wide_plain = HSTRING::from(plain.as_str());
                    let plain_flags =
                        (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0 | SPF_IS_NOT_XML.0) as u32;
                    v.Speak(PCWSTR(wide_plain.as_ptr()), plain_flags, None)
                        .is_ok()
                };

                if !spoke {
                    return Err("Windows 本地朗读失败，请检查系统语音包。".into());
                }

                // Zero-poll kernel event wait via ISpVoice::SpeakCompleteEvent().
                // IMPORTANT: `complete_event` is owned by SAPI5 — NEVER call CloseHandle on it!
                let complete_event = v.SpeakCompleteEvent();
                match wait_sapi_completion_handles(complete_event, cancel_event, cancel) {
                    SapiWaitOutcome::Completed => {}
                    SapiWaitOutcome::Cancelled => {
                        let _ = v.Speak(
                            PCWSTR::null(),
                            (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                            None,
                        );
                        return Ok(());
                    }
                    SapiWaitOutcome::FallbackPoll => loop {
                        if cancel.load(Ordering::Relaxed) {
                            let _ = v.Speak(
                                PCWSTR::null(),
                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                                None,
                            );
                            return Ok(());
                        }
                        let mut st = SPVOICESTATUS::default();
                        let done = if v.GetStatus(&mut st, std::ptr::null_mut()).is_ok() {
                            st.dwRunningState == (SPRS_DONE.0 as u32)
                        } else {
                            true
                        };
                        if done {
                            break;
                        }
                        let _ = WaitForSingleObject(cancel_event, 35);
                    },
                }
            }
        }
        Ok(())
    }
}

fn match_lcid_rank(lang_attr: &str, preferred: &[&str]) -> Option<i32> {
    let mut best: Option<i32> = None;
    for part in lang_attr.split(';') {
        let norm = part.trim().trim_start_matches('0');
        if norm.is_empty() {
            continue;
        }
        if let Some(pos) = preferred.iter().position(|&p| p.eq_ignore_ascii_case(norm)) {
            let score = (pos as i32) * 10;
            if best.is_none_or(|b| score < b) {
                best = Some(score);
            }
        }
    }
    best
}

fn voice_quality_bonus(id_lower: &str, is_onecore: bool) -> i32 {
    let mut bonus = if is_onecore { -15 } else { 0 };
    if id_lower.contains("natural") {
        bonus -= 100;
    } else if id_lower.contains("yaoyao")
        || id_lower.contains("xiaoxiao")
        || id_lower.contains("yunxi")
        || id_lower.contains("aria")
        || id_lower.contains("jenny")
        || id_lower.contains("guy")
    {
        bonus -= 30;
    } else if id_lower.contains("kangkang")
        || id_lower.contains("haruka")
        || id_lower.contains("heami")
    {
        bonus -= 20;
    }
    bonus
}

fn match_token_id_rank(token_id_lower: &str, lang: &str) -> Option<i32> {
    let patterns: &[&str] = match lang {
        "zh" => &[
            "zh-cn", "zh_cn", "zhcn", "yaoyao", "kangkang", "huihui", "zh-tw", "zhtw", "zh-hk",
            "zhhk",
        ],
        "ja" => &["ja-jp", "ja_jp", "jajp", "haruka", "ayumi", "ichiro", "nanami"],
        "ko" => &["ko-kr", "ko_kr", "kokr", "heami", "sunhi"],
        "es" => &["es-es", "es_es", "eses", "es-mx", "esmx", "helena", "sabina"],
        "fr" => &["fr-fr", "fr_fr", "frfr", "hortense", "julie", "paul"],
        "de" => &["de-de", "de_de", "dede", "hedda", "katja", "stefan"],
        "ru" => &["ru-ru", "ru_ru", "ruru", "irina", "pavel"],
        "it" => &["it-it", "it_it", "itit", "elsa", "cosimo"],
        "pt" => &["pt-br", "pt_br", "ptbr", "pt-pt", "maria", "daniel"],
        _ => &[
            "en-us", "en_us", "enus", "aria", "jenny", "guy", "zira", "david", "mark", "en-gb",
            "engb", "hazel", "george",
        ],
    };
    patterns
        .iter()
        .position(|p| token_id_lower.contains(p))
        .map(|idx| 20 + (idx as i32) * 5)
}

unsafe fn scan_voice_category(
    cat_id: PCWSTR,
    is_onecore: bool,
    lang: &str,
    preferred_lcids: &[&str],
    best: &mut Option<(i32, ISpObjectToken)>,
) {
    let Ok(cat) = CoCreateInstance::<_, ISpObjectTokenCategory>(
        &SpObjectTokenCategory,
        None,
        CLSCTX_ALL,
    ) else {
        return;
    };
    if cat.SetId(cat_id, false).is_err() {
        return;
    }
    let Ok(tokens): Result<IEnumSpObjectTokens, _> =
        cat.EnumTokens(PCWSTR::null(), PCWSTR::null())
    else {
        return;
    };
    let mut count = 0u32;
    if tokens.GetCount(&mut count).is_err() {
        return;
    }

    for i in 0..count {
        let Ok(token) = tokens.Item(i) else {
            continue;
        };
        let mut id_lower = String::new();
        if let Ok(pwstr) = token.GetId() {
            if !pwstr.is_null() {
                id_lower = pwstr.to_string().unwrap_or_default().to_ascii_lowercase();
                CoTaskMemFree(Some(pwstr.0 as *const _));
            }
        }

        let mut base_rank: Option<i32> = None;
        if let Ok(attrs) = token.OpenKey(w!("Attributes")) {
            if let Ok(pwstr) = attrs.GetStringValue(w!("Language")) {
                if !pwstr.is_null() {
                    let s = pwstr.to_string().unwrap_or_default().to_ascii_lowercase();
                    CoTaskMemFree(Some(pwstr.0 as *const _));
                    base_rank = match_lcid_rank(&s, preferred_lcids);
                }
            }
        }
        if base_rank.is_none() && !id_lower.is_empty() {
            base_rank = match_token_id_rank(&id_lower, lang);
        }

        if let Some(r) = base_rank {
            let final_score = r + voice_quality_bonus(&id_lower, is_onecore);
            if best.as_ref().is_none_or(|(br, _)| final_score < *br) {
                *best = Some((final_score, token));
            }
        }
    }
}

unsafe fn find_best_local_voice_for_lang(lang: &str) -> Option<ISpObjectToken> {
    let preferred_lcids: &[&str] = match lang {
        "zh" => &["804", "404", "c04", "1004", "4"],
        "ja" => &["411", "11"],
        "ko" => &["412", "12"],
        "es" => &["c0a", "40a", "80a", "a"],
        "fr" => &["40c", "c0c", "c"],
        "de" => &["407", "7"],
        "ru" => &["419", "19"],
        "it" => &["410", "10"],
        "pt" => &["416", "816", "16"],
        _ => &["409", "809", "c09", "1009", "9"],
    };

    let mut best: Option<(i32, ISpObjectToken)> = None;
    // Scan modern OneCore voices first (Yaoyao / Kangkang / Win11 Natural Voices),
    // then classic SAPI5 voices as fallback.
    scan_voice_category(ONECORE_VOICES_CAT, true, lang, preferred_lcids, &mut best);
    scan_voice_category(SPCAT_VOICES, false, lang, preferred_lcids, &mut best);
    best.map(|(_, tok)| tok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

    #[test]
    fn sapi_event_wait_wakes_immediately_on_completion_and_never_closes_handle() {
        unsafe {
            let complete = CreateEventW(None, true, false, None).expect("create complete event");
            let cancel_ev = CreateEventW(None, true, false, None).expect("create cancel event");
            let cancel = Arc::new(AtomicBool::new(false));

            let complete_raw = complete.0 as usize;
            let t0 = Instant::now();
            let signaler = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                let _ = SetEvent(HANDLE(complete_raw as _));
            });

            let outcome = wait_sapi_completion_handles(complete, cancel_ev, &cancel);
            let elapsed = t0.elapsed();
            let _ = signaler.join();

            assert_eq!(outcome, SapiWaitOutcome::Completed);
            assert!(elapsed < Duration::from_millis(200), "waited too long: {elapsed:?}");
            // Verify SAPI-owned complete handle was NOT closed (ResetEvent still succeeds)
            assert!(
                ResetEvent(complete).is_ok(),
                "complete_event handle must remain open and owned by SAPI"
            );

            let _ = CloseHandle(complete);
            let _ = CloseHandle(cancel_ev);
        }
    }

    #[test]
    fn sapi_event_wait_cancels_instantly_and_handles_edge_cases() {
        unsafe {
            let complete = CreateEventW(None, true, false, None).expect("create complete event");
            let cancel_ev = CreateEventW(None, true, false, None).expect("create cancel event");

            // 1. Pre-cancelled returns Cancelled immediately without blocking
            let pre_cancel = AtomicBool::new(true);
            let t0 = Instant::now();
            assert_eq!(
                wait_sapi_completion_handles(complete, cancel_ev, &pre_cancel),
                SapiWaitOutcome::Cancelled
            );
            assert!(t0.elapsed() < Duration::from_millis(20));

            // 2. Concurrent cancellation via cancel_event wakes immediately
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_bg = Arc::clone(&cancel);
            let cancel_raw = cancel_ev.0 as usize;
            let t1 = Instant::now();
            let killer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                cancel_bg.store(true, Ordering::Release);
                let _ = SetEvent(HANDLE(cancel_raw as _));
            });
            let outcome = wait_sapi_completion_handles(complete, cancel_ev, &cancel);
            let elapsed = t1.elapsed();
            let _ = killer.join();
            assert_eq!(outcome, SapiWaitOutcome::Cancelled);
            assert!(elapsed < Duration::from_millis(200), "cancel took too long: {elapsed:?}");

            // 3. Invalid/null complete_event cleanly falls back to polling mode
            let no_cancel = AtomicBool::new(false);
            assert_eq!(
                wait_sapi_completion_handles(HANDLE::default(), cancel_ev, &no_cancel),
                SapiWaitOutcome::FallbackPoll
            );

            let _ = CloseHandle(complete);
            let _ = CloseHandle(cancel_ev);
        }
    }
}
