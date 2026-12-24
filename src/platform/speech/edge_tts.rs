//! Native Windows WinHTTP WebSocket client for Microsoft Edge online Neural TTS.
//!
//! Zero external crates: uses Windows `winhttp.dll` WebSocket upgrade APIs,
//! exact v2 `Sec-MS-GEC` (`CS64` + salted `SHA-256`) authentication with automatic
//! server `Date`-header clock-skew correction, proxy support (`ProxyMode`), and
//! `<10ms` instant cancellation by closing the active `HINTERNET` handle.

use crate::core::cancel::{CancelToken, HookGuard};
use crate::platform::speech::preprocess::build_edge_ssml;
use crate::platform::winhttp::ProxyMode;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, NO_ERROR};
use windows::Win32::Networking::WinHttp::{
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts, WinHttpWebSocketClose, WinHttpWebSocketCompleteUpgrade,
    WinHttpWebSocketReceive, WinHttpWebSocketSend, WINHTTP_ACCESS_TYPE,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, WINHTTP_QUERY_DATE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE, WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_BUFFER_TYPE, WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE, WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
};

const EDGE_HOST: &str = "speech.platform.bing.com";
const EDGE_WS_PATH: &str = "/consumer/speech/synthesize/readaloud/edge/v1";
const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const EDGE_ORIGIN: &str = "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold";

/// Ordered compatible `(Sec-MS-GEC-Version, User-Agent)` profiles used for automatic
/// protocol resilience when Microsoft rotates Edge WebSocket version checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeClientProfile {
    pub gec_version: &'static str,
    pub user_agent: &'static str,
}

pub const EDGE_CLIENT_PROFILES: &[EdgeClientProfile] = &[
    EdgeClientProfile {
        gec_version: "2-143.0.3650.75",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0",
    },
    EdgeClientProfile {
        gec_version: "2-145.0.3800.58",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.0.0 Safari/537.36 Edg/145.0.0.0",
    },
    EdgeClientProfile {
        gec_version: "2-140.0.3485.54",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0",
    },
];

const MAX_EDGE_AUDIO_BYTES: usize = 12 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;
const WIN_EPOCH_SECS: f64 = 11_644_473_600.0;
const EDGE_POOL_IDLE_TTL: Duration = Duration::from_secs(22);
const EDGE_PREWARM_FRESH_TTL: Duration = Duration::from_secs(15);
const EDGE_OFFLINE_BREAKER_SECS: u64 = 60;
const EDGE_RESOLVE_TIMEOUT_MS: i32 = 2_500;
const EDGE_CONNECT_TIMEOUT_MS: i32 = 2_500;
const EDGE_HANDSHAKE_SEND_TIMEOUT_MS: i32 = 3_000;
const EDGE_HANDSHAKE_RECV_TIMEOUT_MS: i32 = 3_000;
const EDGE_STREAM_SEND_TIMEOUT_MS: i32 = 8_000;
const EDGE_STREAM_RECV_TIMEOUT_MS: i32 = 12_000;

static CLOCK_SKEW_SECS: AtomicI64 = AtomicI64::new(0);
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);
static EDGE_PREWARMING: AtomicBool = AtomicBool::new(false);
static PREFERRED_PROFILE_IDX: AtomicUsize = AtomicUsize::new(0);
static EDGE_BREAKER_EPOCH: OnceLock<Instant> = OnceLock::new();
/// Monotonic millisecond deadline (offset by +1; `0` = breaker closed / online)
/// during which Edge TTS handshakes are short-circuited after complete transport failure.
static EDGE_OFFLINE_UNTIL: AtomicU64 = AtomicU64::new(0);

fn monotonic_breaker_ms_now() -> u64 {
    let elapsed_ms = EDGE_BREAKER_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis();
    (elapsed_ms.min(u64::MAX as u128 - 1) as u64).saturating_add(1)
}

/// Return `true` while the 60-second Edge TTS offline circuit breaker is open,
/// allowing callers to skip network handshakes and fall back to local speech in `<5ms`.
pub fn is_edge_offline_circuit_open() -> bool {
    let until = EDGE_OFFLINE_UNTIL.load(Ordering::Acquire);
    until != 0 && until > monotonic_breaker_ms_now()
}

/// Return the remaining open duration of the Edge TTS offline circuit breaker, if open.
pub fn edge_offline_remaining() -> Option<Duration> {
    let until = EDGE_OFFLINE_UNTIL.load(Ordering::Acquire);
    let now = monotonic_breaker_ms_now();
    if until > now {
        Some(Duration::from_millis(until - now))
    } else {
        None
    }
}

/// Reset the Edge TTS offline circuit breaker so the next request probes Edge immediately
/// (e.g. after switching proxy/engine settings, network recovery, or in unit tests).
pub fn reset_edge_offline_breaker() {
    EDGE_OFFLINE_UNTIL.store(0, Ordering::Release);
}

fn trip_edge_offline_breaker_for(duration: Duration) {
    let dur_ms = duration.as_millis().min(u64::MAX as u128 / 2) as u64;
    let until = monotonic_breaker_ms_now().saturating_add(dur_ms.max(1));
    EDGE_OFFLINE_UNTIL.store(until, Ordering::Release);
    let mut guard = EDGE_WS_POOL.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

#[cfg(test)]
pub(super) static BREAKER_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(super) fn trip_edge_offline_breaker_for_test() {
    trip_edge_offline_breaker();
}

fn trip_edge_offline_breaker() {
    trip_edge_offline_breaker_for(Duration::from_secs(EDGE_OFFLINE_BREAKER_SECS));
}

/// Build the ordered `(profile_index, ProxyMode)` handshake retry plan:
/// 1. Try the last known working `Sec-MS-GEC-Version` profile first on `requested_proxy`.
/// 2. If rejected (e.g. HTTP 403 / version rotation), rotate through remaining compatible profiles.
/// 3. When `requested_proxy == ProxyMode::Auto`, also fall back to `ProxyMode::Direct` so a broken
///    system proxy or PAC script never blocks Edge Neural TTS unnecessarily.
pub fn build_edge_attempt_plan(
    requested_proxy: ProxyMode,
    preferred_profile_idx: usize,
) -> Vec<(usize, ProxyMode)> {
    let n = EDGE_CLIENT_PROFILES.len();
    let start = if n == 0 { 0 } else { preferred_profile_idx % n };
    let mut profile_order = Vec::with_capacity(n);
    for offset in 0..n {
        profile_order.push((start + offset) % n);
    }

    let mut plan = Vec::with_capacity(n * 2);
    for &idx in &profile_order {
        plan.push((idx, requested_proxy));
    }
    if requested_proxy == ProxyMode::Auto {
        for &idx in &profile_order {
            plan.push((idx, ProxyMode::Direct));
        }
    }
    plan
}

// ---------------------------------------------------------------------------
// Microsoft Edge v2 Sec-MS-GEC token generator (`CS64` + salted `SHA-256`)
// ---------------------------------------------------------------------------

const SHA256_INITIAL: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const SHA256_STATE: [u32; 8] = [
    0xFD9F_BEA2,
    0x9124_3CE7,
    0xBE49_9094,
    0xCD2E_1E0A,
    0x6C00_6F49,
    0x04BD_35AB,
    0xFEB0_A7E4,
    0x03EF_FBD2,
];

const SHA256_SCHEDULE: [u32; 14] = [
    0xEB24_BF9E,
    0x1558_691F,
    0xA0C0_9EE2,
    0x0CFA_32BA,
    0xA622_EE8C,
    0xD1DD_9491,
    0xC0DD_25A0,
    0xF9E7_0AB6,
    0xF0C3_1573,
    0x7058_CE4E,
    0x7188_E606,
    0x00E5_AB33,
    0xD258_B060,
    0x7276_6564,
];

const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A_2F98,
    0x7137_4491,
    0xB5C0_FBCF,
    0xE9B5_DBA5,
    0x3956_C25B,
    0x59F1_11F1,
    0x923F_82A4,
    0xAB1C_5ED5,
    0xD807_AA98,
    0x1283_5B01,
    0x2431_85BE,
    0x550C_7DC3,
    0x72BE_5D74,
    0x80DE_B1FE,
    0x9BDC_06A7,
    0xC19B_F174,
    0xE49B_69C1,
    0xEFBE_4786,
    0x0FC1_9DC6,
    0x240C_A1CC,
    0x2DE9_2C6F,
    0x4A74_84AA,
    0x5CB0_A9DC,
    0x76F9_88DA,
    0x983E_5152,
    0xA831_C66D,
    0xB003_27C8,
    0xBF59_7FC7,
    0xC6E0_0BF3,
    0xD5A7_9147,
    0x06CA_6351,
    0x1429_2967,
    0x27B7_0A85,
    0x2E1B_2138,
    0x4D2C_6DFC,
    0x5338_0D13,
    0x650A_7354,
    0x766A_0ABB,
    0x81C2_C92E,
    0x9272_2C85,
    0xA2BF_E8A1,
    0xA81A_664B,
    0xC24B_8B70,
    0xC76C_51A3,
    0xD192_E819,
    0xD699_0624,
    0xF40E_3585,
    0x106A_A070,
    0x19A4_C116,
    0x1E37_6C08,
    0x2748_774C,
    0x34B0_BCB5,
    0x391C_0CB3,
    0x4ED8_AA4A,
    0x5B9C_CA4F,
    0x682E_6FF3,
    0x748F_82EE,
    0x78A5_636F,
    0x84C8_7814,
    0x8CC7_0208,
    0x90BE_FFFA,
    0xA450_6CEB,
    0xBEF9_A3F7,
    0xC671_78F2,
];

const SHA256_ADJUSTMENT: u32 = 0xC9DC_06A7;
const SHA256_SIGMA0_ADJUSTMENT: u32 = 0x059C_0B80;
const SHA256_SIGMA1_ADJUSTMENT: u32 = 0x000B_92C0;

const CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E_91B1, 0xB327_00D0),
    (0x44DE_24C6, 0x88DF_F51D),
    (0x3BEB_65BC, 0x2951_4038),
    (0xC89C_5933, 0xB328_CBDF),
    (0x8D1E_C211, 0xD405_B4D5),
    (0x314E_F5D5, 0x26E5_5F3C),
    (0xE924_91B1, 0x6078_01C6),
    (0xF0A5_B9D5, 0x82B2_C1FB),
    (0x0606_4CF3, 0xFA51_A3DA),
    (0xDA79_FA60, 0x207C_C464),
    (0xBED2_0560, 0x3C3C_74F3),
    (0x89F9_C9F8, 0xD2D1_4B61),
    (0x35FA_38C6, 0xBB04_A2C1),
    (0xCB49_E3C6, 0xC562_6167),
];
const CS64_FACTOR: u32 = 0x8289_3933;
const CS64_ADJUSTMENT0: u32 = 0xF2F9_0B1A;
const CS64_ADJUSTMENT1: u32 = 0x0B1A_0000;

#[inline]
fn rol16(v: u32) -> u32 {
    v.rotate_left(16)
}

#[inline]
fn sigma0(v: u32) -> u32 {
    v.rotate_right(7) ^ v.rotate_right(18) ^ (v >> 3)
}

#[inline]
fn sigma1(v: u32) -> u32 {
    v.rotate_right(17) ^ v.rotate_right(19) ^ (v >> 10)
}

fn expand_sha256_schedule(words: &mut [u32; 64], first_word: usize) {
    for i in first_word..64 {
        words[i] = sigma1(words[i - 2])
            .wrapping_add(words[i - 7])
            .wrapping_add(sigma0(words[i - 15]))
            .wrapping_add(words[i - 16]);
    }
}

fn sha256_rounds(state: [u32; 8], words: &[u32; 64], first_round: usize) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
    for i in first_round..64 {
        let k = if first_round == 14 && i == 14 {
            SHA256_ADJUSTMENT
        } else {
            SHA256_ROUND_CONSTANTS[i]
        };
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(words[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    [a, b, c, d, e, f, g, h]
}

fn sha256_init(data7: &[u8]) -> [u32; 8] {
    let mut words = [0u32; 64];
    words[14] = u32::from_be_bytes([0, data7[0], data7[1], data7[2]]);
    words[15] = u32::from_be_bytes([data7[3], data7[4], data7[5], data7[6]]);

    for i in 16..30 {
        let mut value = SHA256_SCHEDULE[i - 16];
        if i >= 16 {
            let s1 = if i == 16 {
                sigma1(words[i - 2]) ^ SHA256_SIGMA1_ADJUSTMENT
            } else {
                sigma1(words[i - 2])
            };
            value = value.wrapping_add(s1);
        }
        if i >= 21 {
            value = value.wrapping_add(words[i - 7]);
        }
        if i >= 29 {
            let s0 = if i == 29 {
                sigma0(words[i - 15]) ^ SHA256_SIGMA0_ADJUSTMENT
            } else {
                sigma0(words[i - 15])
            };
            value = value.wrapping_add(s0);
        }
        words[i] = value;
    }

    words[30] = sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(SHA256_ADJUSTMENT)
        .wrapping_sub(SHA256_ROUND_CONSTANTS[14]);

    expand_sha256_schedule(&mut words, 31);
    let working = sha256_rounds(SHA256_STATE, &words, 14);
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = SHA256_INITIAL[i].wrapping_add(working[i]);
    }
    out
}

fn edge_sha256_digest(data: &[u8]) -> [u8; 32] {
    debug_assert!(data.len() >= 7);
    let total_len = 57 + data.len();
    let pad_zeros = (55isize - total_len as isize).rem_euclid(64) as usize;

    let mut padded = Vec::with_capacity(data.len() - 7 + 1 + pad_zeros + 8);
    padded.extend_from_slice(&data[7..]);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&((total_len as u64) * 8).to_be_bytes());

    let mut state = sha256_init(&data[..7]);
    for chunk in padded.as_chunks::<64>().0 {
        let mut words = [0u32; 64];
        for (i, w) in chunk.as_chunks::<4>().0.iter().enumerate() {
            words[i] = u32::from_be_bytes(*w);
        }
        expand_sha256_schedule(&mut words, 16);
        let working = sha256_rounds(state, &words, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }

    let mut digest = [0u8; 32];
    for (i, w) in state.iter().enumerate() {
        digest[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
    }
    digest
}

fn words_le4_even(data: &[u8]) -> Vec<u32> {
    let pad = (4 - (data.len() % 4)) % 4;
    let total_bytes = data.len() + pad;
    if total_bytes == 0 {
        return Vec::new();
    }
    let mut padded = Vec::with_capacity(total_bytes);
    padded.extend_from_slice(data);
    padded.resize(total_bytes, 0);

    let mut words: Vec<u32> = padded
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    if !words.len().is_multiple_of(2) {
        words.push(0);
    }
    words
}

fn cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factors = [
        key_a.wrapping_mul(CS64_FACTOR),
        key_b.wrapping_mul(CS64_FACTOR),
    ];

    let mut prefixed = Vec::with_capacity(1 + data.len());
    prefixed.push(0);
    prefixed.extend_from_slice(data);
    let data_words = words_le4_even(&prefixed);

    let mut terms = Vec::with_capacity(CS64_COEFFICIENTS.len() + data_words.len());
    let mut offsets = Vec::with_capacity(CS64_COEFFICIENTS.len() + data_words.len());
    for (idx, &(coeff, offset)) in CS64_COEFFICIENTS.iter().enumerate() {
        terms.push(coeff.wrapping_mul(factors[idx % 2]));
        offsets.push(offset);
    }

    for (idx, word) in data_words.into_iter().enumerate() {
        let mut term = word.wrapping_mul(if idx % 2 == 0 { key_a } else { key_b });
        let mut offset = rol16(word).wrapping_mul(if idx % 2 == 0 {
            0xEF05_69FB
        } else {
            0xC317_13DB
        });
        if idx == 0 {
            term = term.wrapping_add(CS64_ADJUSTMENT0.wrapping_mul(factors[0]));
            offset = offset.wrapping_add(CS64_ADJUSTMENT1);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let mut swap_acc: u32 = 0;
    let mut swap_last: u32 = 0;
    let mut state: u32 = 0;
    let mut acc: u32 = 0;

    for idx in (0..terms.len()).step_by(2) {
        let x = terms[idx];
        let y = terms[idx + 1];

        let t0 = rol16(offsets[idx].wrapping_add(x));
        let q0 = t0.wrapping_mul(0x76F5_0F34);
        swap_acc = swap_acc.wrapping_add(rol16(q0).wrapping_mul(0xC3EF_EA97).wrapping_add(q0));

        let t1 = rol16(offsets[idx + 1].wrapping_add(y));
        let q1 = t1.wrapping_mul(0x1881_CE3C);
        swap_last = rol16(q1).wrapping_mul(0x35BD_1EC9).wrapping_add(q1);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = rol16(state).wrapping_mul(0xCF98_B111);
        state = rol16(state).wrapping_mul(0x8708_5B9F);
        state = rol16(state).wrapping_mul(0x12CE_B96D);
        state = rol16(state).wrapping_mul(0x257E_1D83);
        acc = acc.wrapping_add(state);

        let mut t = state.wrapping_mul(key_b).wrapping_add(y);
        t = rol16(t).wrapping_mul(0xA274_16F5);
        t = rol16(t).wrapping_mul(0xD383_96FF);
        t = rol16(t).wrapping_mul(0x7C93_2B89);
        state = rol16(t).wrapping_mul(0xBFA4_9F69);
        acc = acc.wrapping_add(state);
    }

    (swap_last ^ state, swap_acc ^ acc)
}

fn encode_hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Generate Microsoft Edge v2 `Sec-MS-GEC` authentication token (`<16-HEX>-<64-HEX>`)
/// for a given Unix timestamp in seconds.
pub fn generate_sec_ms_gec_v2(unix_timestamp_secs: f64) -> String {
    let mut ticks = unix_timestamp_secs + WIN_EPOCH_SECS;
    ticks -= ticks.rem_euclid(300.0);
    ticks *= 10_000_000.0;
    let payload = format!("{ticks:.0}{TRUSTED_CLIENT_TOKEN}");
    let bytes = payload.as_bytes();
    let digest = edge_sha256_digest(bytes);
    let (w0, w1) = cs64_digest(bytes, &digest);
    let mut cs_bytes = [0u8; 8];
    cs_bytes[0..4].copy_from_slice(&w0.to_le_bytes());
    cs_bytes[4..8].copy_from_slice(&w1.to_le_bytes());
    format!("{}-{}", encode_hex_upper(&cs_bytes), encode_hex_upper(&digest))
}

fn current_adjusted_unix_secs() -> f64 {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    base + CLOCK_SKEW_SECS.load(Ordering::Relaxed) as f64
}

/// Parse an RFC 2616 / IMF-fixdate HTTP `Date` header (e.g. `Wed, 16 Dec 2026 07:40:20 GMT`)
/// into Unix epoch seconds.
pub fn parse_http_date_unix_secs(header: &str) -> Option<i64> {
    // Expected: `Day, DD Mon YYYY HH:MM:SS GMT`
    let rest = header.split_once(',').map_or(header.trim(), |(_, r)| r.trim());
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (UTC days since 1970-01-01)
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn random_hex32() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let tid = std::process::id() as u128;
    let mut a = (nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (seq as u64);
    let mut b = ((nanos >> 64) as u64)
        .wrapping_add(tid as u64)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ a.rotate_left(29);
    // SplitMix64 mixing
    a ^= a >> 30;
    a = a.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    a ^= a >> 27;
    a = a.wrapping_mul(0x94D0_49BB_1331_11EB);
    a ^= a >> 31;
    b ^= b >> 30;
    b = b.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    b ^= b >> 27;
    b = b.wrapping_mul(0x94D0_49BB_1331_11EB);
    b ^= b >> 31;
    format!("{a:016X}{b:016X}")
}

fn edge_timestamp_string() -> String {
    let secs = current_adjusted_unix_secs().max(0.0) as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    // Civil date from Unix days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);

    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let wday = DAYS[days.rem_euclid(7) as usize];
    let mon = MONTHS[(m - 1).clamp(0, 11) as usize];
    format!("{wday} {mon} {d:02} {year:04} {hour:02}:{min:02}:{sec:02} GMT+0000 (Coordinated Universal Time)")
}

// ---------------------------------------------------------------------------
// WinHTTP WebSocket synthesis with thread-safe instant cancellation
// ---------------------------------------------------------------------------

struct RawPtr(*mut c_void);
unsafe impl Send for RawPtr {}

struct ClosableHandle {
    raw: Mutex<RawPtr>,
}

impl ClosableHandle {
    fn new(h: *mut c_void) -> Arc<Self> {
        Arc::new(Self {
            raw: Mutex::new(RawPtr(h)),
        })
    }

    fn get(&self) -> *mut c_void {
        self.raw.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    fn close_once(&self) {
        let h = {
            let mut g = self.raw.lock().unwrap_or_else(|e| e.into_inner());
            let prev = g.0;
            g.0 = std::ptr::null_mut();
            prev
        };
        if !h.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(h);
            }
        }
    }
}

impl Drop for ClosableHandle {
    fn drop(&mut self) {
        self.close_once();
    }
}

struct OwnedWinHttp(*mut c_void);
unsafe impl Send for OwnedWinHttp {}
unsafe impl Sync for OwnedWinHttp {}

impl Drop for OwnedWinHttp {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

static EDGE_SESSION_AUTO: OnceLock<Option<OwnedWinHttp>> = OnceLock::new();
static EDGE_SESSION_DIRECT: OnceLock<Option<OwnedWinHttp>> = OnceLock::new();

struct PooledEdgeConn {
    // Field order matters: `ws` drops BEFORE `_conn` so the upgraded WebSocket handle
    // always closes before its parent WinHTTP connection handle.
    ws: Arc<ClosableHandle>,
    _conn: OwnedWinHttp,
    proxy_mode: ProxyMode,
    last_used: Instant,
}

static EDGE_WS_POOL: Mutex<Option<PooledEdgeConn>> = Mutex::new(None);

fn take_pooled_edge_conn(proxy_mode: ProxyMode) -> Option<PooledEdgeConn> {
    let mut guard = EDGE_WS_POOL.lock().unwrap_or_else(|e| e.into_inner());
    let conn = guard.take()?;
    if conn.proxy_mode == proxy_mode && conn.last_used.elapsed() < EDGE_POOL_IDLE_TTL {
        Some(conn)
    } else {
        // Drop stale or mismatched-proxy connection outside or cleanly here
        drop(conn);
        None
    }
}

fn return_pooled_edge_conn(mut conn: PooledEdgeConn) {
    conn.last_used = Instant::now();
    let mut guard = EDGE_WS_POOL.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(conn);
}

fn bind_handle_cancel_hook(handle: &Arc<ClosableHandle>, cancel: &CancelToken) -> HookGuard {
    let h = Arc::clone(handle);
    cancel.register_abort_hook(Arc::new(move || {
        h.close_once();
    }))
}

fn shared_edge_session(proxy_mode: ProxyMode) -> Result<*mut c_void, String> {
    let slot = match proxy_mode {
        ProxyMode::Auto => &EDGE_SESSION_AUTO,
        ProxyMode::Direct => &EDGE_SESSION_DIRECT,
    };
    let opt = slot.get_or_init(|| {
        let ua = HSTRING::from(EDGE_CLIENT_PROFILES[0].user_agent);
        let try_open = |access: WINHTTP_ACCESS_TYPE| -> Option<OwnedWinHttp> {
            let h = unsafe { WinHttpOpen(&ua, access, PCWSTR::null(), PCWSTR::null(), 0) };
            if h.is_null() {
                None
            } else {
                Some(OwnedWinHttp(h))
            }
        };
        match proxy_mode {
            ProxyMode::Auto => try_open(WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY)
                .or_else(|| try_open(WINHTTP_ACCESS_TYPE_DEFAULT_PROXY))
                .or_else(|| try_open(WINHTTP_ACCESS_TYPE_NO_PROXY)),
            ProxyMode::Direct => try_open(WINHTTP_ACCESS_TYPE_NO_PROXY),
        }
    });
    opt.as_ref()
        .map(|h| h.0)
        .ok_or_else(|| "无法初始化 Windows WinHTTP 网络会话".to_string())
}

unsafe fn query_header_u32(hreq: *mut c_void, query_flag: u32) -> u32 {
    let mut val: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    let _ = WinHttpQueryHeaders(
        hreq,
        query_flag | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some(&mut val as *mut u32 as *mut c_void),
        &mut len,
        std::ptr::null_mut(),
    );
    val
}

unsafe fn query_date_header(hreq: *mut c_void) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut bytes = (buf.len() * 2) as u32;
    if WinHttpQueryHeaders(
        hreq,
        WINHTTP_QUERY_DATE,
        PCWSTR::null(),
        Some(buf.as_mut_ptr() as *mut c_void),
        &mut bytes,
        std::ptr::null_mut(),
    )
    .is_ok()
        && bytes > 0
    {
        let s = String::from_utf16_lossy(&buf[..(bytes as usize / 2)])
            .trim()
            .to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn ascii_contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EdgeAttemptError {
    Cancelled,
    ClockSkewRetry,
    /// HTTP 401/403 handshake rejection (e.g. Edge UA / Sec-MS-GEC-Version rotation):
    /// eligible to rotate across `EDGE_CLIENT_PROFILES`.
    AuthRejected(u32),
    /// DNS/TCP/TLS/timeout/socket transport error: rotating UA/GEC profiles on the same
    /// `ProxyMode` is futile; only fall back once from `Auto` -> `Direct`.
    TransportFailed(String),
    /// Non-retryable local/protocol error (e.g. WinHTTP session init or unsupported WebSocket).
    Fatal(String),
}

fn classify_handshake_http_status(status: u32) -> EdgeAttemptError {
    match status {
        401 | 403 => EdgeAttemptError::AuthRejected(status),
        0 | 407 | 500..=599 => {
            EdgeAttemptError::TransportFailed(format!("Edge 语音服务暂不可用 (HTTP {status})"))
        }
        _ => EdgeAttemptError::Fatal(format!("Edge 语音服务拒绝连接 (HTTP {status})")),
    }
}

fn connect_and_configure_edge_ws(
    requested_proxy: ProxyMode,
    effective_proxy: ProxyMode,
    profile: EdgeClientProfile,
    cancel: &CancelToken,
) -> Result<PooledEdgeConn, EdgeAttemptError> {
    if cancel.is_cancelled() {
        return Err(EdgeAttemptError::Cancelled);
    }

    let session = shared_edge_session(effective_proxy).map_err(EdgeAttemptError::Fatal)?;
    let host_w = HSTRING::from(EDGE_HOST);
    let conn_raw = unsafe { WinHttpConnect(session, &host_w, 443, 0) };
    if conn_raw.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(EdgeAttemptError::TransportFailed(format!(
            "连接 Edge 语音服务失败 (WinHTTP {code})"
        )));
    }
    let conn = OwnedWinHttp(conn_raw);

    let conn_id = random_hex32();
    let gec = generate_sec_ms_gec_v2(current_adjusted_unix_secs());
    let path = format!(
        "{EDGE_WS_PATH}?TrustedClientToken={TRUSTED_CLIENT_TOKEN}&Sec-MS-GEC={gec}&Sec-MS-GEC-Version={}&ConnectionId={conn_id}",
        profile.gec_version
    );
    let verb_w = HSTRING::from("GET");
    let path_w = HSTRING::from(path.as_str());

    let req_raw = unsafe {
        WinHttpOpenRequest(
            conn.0,
            &verb_w,
            &path_w,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if req_raw.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(EdgeAttemptError::Fatal(format!(
            "创建 Edge 语音请求失败 (WinHTTP {code})"
        )));
    }
    let req_handle = ClosableHandle::new(req_raw);

    unsafe {
        let _ = WinHttpSetTimeouts(
            req_handle.get(),
            EDGE_RESOLVE_TIMEOUT_MS,
            EDGE_CONNECT_TIMEOUT_MS,
            EDGE_HANDSHAKE_SEND_TIMEOUT_MS,
            EDGE_HANDSHAKE_RECV_TIMEOUT_MS,
        );
        if WinHttpSetOption(
            Some(req_handle.get()),
            WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET,
            None,
        )
        .is_err()
        {
            return Err(EdgeAttemptError::Fatal(
                "当前系统不支持 WinHTTP WebSocket 升级".into(),
            ));
        }

        let muid = random_hex32();
        let headers = [
            format!("Origin: {EDGE_ORIGIN}\r\n"),
            "Pragma: no-cache\r\n".to_string(),
            "Cache-Control: no-cache\r\n".to_string(),
            "Accept-Language: en-US,en;q=0.9\r\n".to_string(),
            format!("User-Agent: {}\r\n", profile.user_agent),
            format!("Cookie: muid={muid};\r\n"),
        ];
        for hline in &headers {
            let wide: Vec<u16> = hline.encode_utf16().collect();
            let _ = WinHttpAddRequestHeaders(
                req_handle.get(),
                &wide,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }
    }

    // Perform handshake with zero-thread synchronous CancelToken abort hook (<0.05ms)
    {
        let _hook = bind_handle_cancel_hook(&req_handle, cancel);
        let h = req_handle.get();
        if h.is_null() || cancel.is_cancelled() {
            return Err(EdgeAttemptError::Cancelled);
        }
        if unsafe { WinHttpSendRequest(h, None, None, 0, 0, 0) }.is_err() {
            if cancel.is_cancelled() {
                return Err(EdgeAttemptError::Cancelled);
            }
            let code = unsafe { GetLastError().0 };
            return Err(EdgeAttemptError::TransportFailed(format!(
                "Edge 语音握手发送失败 (WinHTTP {code})"
            )));
        }
        if unsafe { WinHttpReceiveResponse(h, std::ptr::null_mut()) }.is_err() {
            if cancel.is_cancelled() {
                return Err(EdgeAttemptError::Cancelled);
            }
            let code = unsafe { GetLastError().0 };
            return Err(EdgeAttemptError::TransportFailed(format!(
                "Edge 语音服务无响应 (WinHTTP {code})"
            )));
        }
    }

    if cancel.is_cancelled() {
        return Err(EdgeAttemptError::Cancelled);
    }

    let status = unsafe { query_header_u32(req_handle.get(), WINHTTP_QUERY_STATUS_CODE) };
    if status != 101 {
        if status == 403 {
            if let Some(date_str) = unsafe { query_date_header(req_handle.get()) } {
                if let Some(server_unix) = parse_http_date_unix_secs(&date_str) {
                    let local_unix = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    let new_skew = server_unix - local_unix;
                    if new_skew != CLOCK_SKEW_SECS.swap(new_skew, Ordering::Relaxed) {
                        return Err(EdgeAttemptError::ClockSkewRetry);
                    }
                }
            }
        }
        return Err(classify_handshake_http_status(status));
    }

    let ws_raw = unsafe { WinHttpWebSocketCompleteUpgrade(req_handle.get(), 0) };
    // Request handle can be closed immediately after WebSocket upgrade completes
    req_handle.close_once();
    if ws_raw.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(EdgeAttemptError::TransportFailed(format!(
            "Edge WebSocket 升级失败 (WinHTTP {code})"
        )));
    }
    let ws_handle = ClosableHandle::new(ws_raw);
    unsafe {
        // Restore generous receive timeout for multi-second streaming audio turns after 101 upgrade.
        let _ = WinHttpSetTimeouts(
            ws_handle.get(),
            EDGE_RESOLVE_TIMEOUT_MS,
            EDGE_CONNECT_TIMEOUT_MS,
            EDGE_STREAM_SEND_TIMEOUT_MS,
            EDGE_STREAM_RECV_TIMEOUT_MS,
        );
    }

    let ts = edge_timestamp_string();
    let config_msg = format!(
        "X-Timestamp:{ts}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n\
         {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n"
    );
    let send_err = unsafe {
        WinHttpWebSocketSend(
            ws_handle.get(),
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
            Some(config_msg.as_bytes()),
        )
    };
    if send_err != NO_ERROR.0 {
        if cancel.is_cancelled() {
            return Err(EdgeAttemptError::Cancelled);
        }
        return Err(EdgeAttemptError::TransportFailed(format!(
            "发送 Edge 语音配置失败 (错误码 {send_err})"
        )));
    }

    Ok(PooledEdgeConn {
        ws: ws_handle,
        _conn: conn,
        proxy_mode: requested_proxy,
        last_used: Instant::now(),
    })
}

/// Execute Edge WebSocket handshake attempts with error-classified pruning:
/// - `AuthRejected` (HTTP 401/403) rotates through all `EDGE_CLIENT_PROFILES`.
/// - `TransportFailed` (DNS/TCP/TLS/timeout) skips remaining UA/GEC profiles on the same
///   `ProxyMode` and at most falls back once from `Auto` -> `Direct`.
/// - Complete transport failure across all tried proxy modes triggers `on_transport_exhausted`
///   (opening the 60s offline circuit breaker).
fn run_edge_connect_attempts<T, F>(
    requested_proxy: ProxyMode,
    preferred_profile_idx: usize,
    cancel: &AtomicBool,
    mut attempt_fn: F,
) -> Result<(T, usize), EdgeAttemptError>
where
    F: FnMut(usize, ProxyMode) -> Result<T, EdgeAttemptError>,
{
    let plan = build_edge_attempt_plan(requested_proxy, preferred_profile_idx);
    let mut auto_transport_failed = false;
    let mut direct_transport_failed = false;
    let mut saw_transport_failure = false;
    let mut saw_non_transport_failure = false;
    let mut last_err: Option<EdgeAttemptError> = None;

    for (profile_idx, effective_proxy) in plan {
        if cancel.load(Ordering::Relaxed) {
            return Err(EdgeAttemptError::Cancelled);
        }
        match effective_proxy {
            ProxyMode::Auto if auto_transport_failed => continue,
            ProxyMode::Direct if direct_transport_failed => continue,
            _ => {}
        }

        let attempt = match attempt_fn(profile_idx, effective_proxy) {
            Err(EdgeAttemptError::ClockSkewRetry) => {
                if cancel.load(Ordering::Relaxed) {
                    Err(EdgeAttemptError::Cancelled)
                } else {
                    attempt_fn(profile_idx, effective_proxy)
                }
            }
            other => other,
        };

        match attempt {
            Ok(conn) => return Ok((conn, profile_idx)),
            Err(EdgeAttemptError::Cancelled) => return Err(EdgeAttemptError::Cancelled),
            Err(EdgeAttemptError::ClockSkewRetry) => {
                saw_non_transport_failure = true;
                last_err = Some(EdgeAttemptError::AuthRejected(403));
            }
            Err(err @ EdgeAttemptError::AuthRejected(_)) => {
                saw_non_transport_failure = true;
                last_err = Some(err);
            }
            Err(err @ EdgeAttemptError::TransportFailed(_)) => {
                saw_transport_failure = true;
                match effective_proxy {
                    ProxyMode::Auto => auto_transport_failed = true,
                    ProxyMode::Direct => direct_transport_failed = true,
                }
                last_err = Some(err);
            }
            Err(err @ EdgeAttemptError::Fatal(_)) => {
                return Err(err);
            }
        }
    }

    if saw_transport_failure && !saw_non_transport_failure {
        let msg = match last_err {
            Some(EdgeAttemptError::TransportFailed(m)) => m,
            _ => "连接 Edge 语音服务失败".into(),
        };
        return Err(EdgeAttemptError::TransportFailed(msg));
    }

    Err(last_err.unwrap_or_else(|| EdgeAttemptError::Fatal("连接 Edge 语音服务失败".into())))
}

/// Establish a configured Edge WebSocket using resilient fallback across compatible
/// `Sec-MS-GEC-Version` profiles (on HTTP 401/403), clock-skew recalibration,
/// single-shot `Auto -> Direct` fallback (on transport failures), and the 60s offline breaker.
fn connect_edge_ws_with_resilience(
    requested_proxy: ProxyMode,
    cancel: &CancelToken,
) -> Result<PooledEdgeConn, EdgeAttemptError> {
    let preferred = PREFERRED_PROFILE_IDX.load(Ordering::Relaxed);
    let cancel_flag = AtomicBool::new(cancel.is_cancelled());
    match run_edge_connect_attempts(
        requested_proxy,
        preferred,
        &cancel_flag,
        |profile_idx, effective_proxy| {
            if cancel.is_cancelled() {
                cancel_flag.store(true, Ordering::Release);
                return Err(EdgeAttemptError::Cancelled);
            }
            let profile = EDGE_CLIENT_PROFILES[profile_idx];
            connect_and_configure_edge_ws(requested_proxy, effective_proxy, profile, cancel)
        },
    ) {
        Ok((conn, profile_idx)) => {
            PREFERRED_PROFILE_IDX.store(profile_idx, Ordering::Relaxed);
            reset_edge_offline_breaker();
            Ok(conn)
        }
        Err(err @ EdgeAttemptError::TransportFailed(_)) => {
            trip_edge_offline_breaker();
            Err(err)
        }
        Err(err) => Err(err),
    }
}

/// Run one SSML synthesis turn over an already-upgraded & configured WebSocket,
/// streaming every `Path:audio` MP3 chunk immediately to `on_mp3_chunk` without waiting
/// for `Path:turn.end`. Returns `socket_still_reusable`.
fn synthesize_turn_on_ws_streaming<F>(
    conn: &PooledEdgeConn,
    text: &str,
    voice_name: &str,
    rate_code: &str,
    cancel: &CancelToken,
    mut on_mp3_chunk: F,
) -> Result<bool, EdgeAttemptError>
where
    F: FnMut(&[u8]) -> Result<(), String>,
{
    if cancel.is_cancelled() {
        return Err(EdgeAttemptError::Cancelled);
    }
    let _ws_hook = bind_handle_cancel_hook(&conn.ws, cancel);

    let ts = edge_timestamp_string();
    let req_id = random_hex32();
    let ssml = build_edge_ssml(text, voice_name, rate_code);
    let ssml_msg = format!(
        "X-RequestId:{req_id}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{ts}Z\r\nPath:ssml\r\n\r\n{ssml}"
    );
    let send_err = unsafe {
        WinHttpWebSocketSend(
            conn.ws.get(),
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
            Some(ssml_msg.as_bytes()),
        )
    };
    if send_err != NO_ERROR.0 {
        if cancel.is_cancelled() {
            return Err(EdgeAttemptError::Cancelled);
        }
        return Err(EdgeAttemptError::Fatal(format!(
            "发送 Edge SSML 失败 (错误码 {send_err})"
        )));
    }

    let mut total_audio_bytes: usize = 0;
    let mut recv_chunk = vec![0u8; 32 * 1024];
    let mut bin_msg: Vec<u8> = Vec::new();
    let mut txt_msg: Vec<u8> = Vec::new();
    let mut reusable = false;

    loop {
        if cancel.is_cancelled() {
            return Err(EdgeAttemptError::Cancelled);
        }
        let h = conn.ws.get();
        if h.is_null() {
            return Err(EdgeAttemptError::Cancelled);
        }
        let mut bytes_read: u32 = 0;
        let mut buf_type = WINHTTP_WEB_SOCKET_BUFFER_TYPE(0);
        let rc = unsafe {
            WinHttpWebSocketReceive(
                h,
                recv_chunk.as_mut_ptr() as *mut c_void,
                recv_chunk.len() as u32,
                &mut bytes_read,
                &mut buf_type,
            )
        };
        if rc != NO_ERROR.0 {
            if cancel.is_cancelled() {
                return Err(EdgeAttemptError::Cancelled);
            }
            if total_audio_bytes > 0 {
                break;
            }
            return Err(EdgeAttemptError::Fatal(format!(
                "接收 Edge 语音流中断 (错误码 {rc})"
            )));
        }

        let n = bytes_read as usize;
        if buf_type == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE {
            break;
        } else if buf_type == WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE
            || buf_type == WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE
        {
            if bin_msg.len() + n > MAX_WS_FRAME_BYTES {
                return Err(EdgeAttemptError::Fatal("Edge 语音帧体积异常超限".into()));
            }
            bin_msg.extend_from_slice(&recv_chunk[..n]);
            if buf_type == WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE {
                if bin_msg.len() >= 2 {
                    let hdr_len = u16::from_be_bytes([bin_msg[0], bin_msg[1]]) as usize;
                    if 2 + hdr_len <= bin_msg.len() {
                        let header = &bin_msg[2..2 + hdr_len];
                        let payload = &bin_msg[2 + hdr_len..];
                        if ascii_contains_ignore_case(header, b"Path:audio") && !payload.is_empty()
                        {
                            if total_audio_bytes + payload.len() > MAX_EDGE_AUDIO_BYTES {
                                return Err(EdgeAttemptError::Fatal(
                                    "Edge 合成音频体积超限".into(),
                                ));
                            }
                            total_audio_bytes += payload.len();
                            if let Err(cb_err) = on_mp3_chunk(payload) {
                                if cancel.is_cancelled() || cb_err == "cancelled" {
                                    return Err(EdgeAttemptError::Cancelled);
                                }
                                return Err(EdgeAttemptError::Fatal(cb_err));
                            }
                        }
                    }
                }
                bin_msg.clear();
            }
        } else if buf_type == WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE
            || buf_type == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE
        {
            if txt_msg.len() + n <= 256 * 1024 {
                txt_msg.extend_from_slice(&recv_chunk[..n]);
            }
            if buf_type == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE {
                let done = ascii_contains_ignore_case(&txt_msg, b"Path:turn.end");
                txt_msg.clear();
                if done {
                    reusable = true;
                    break;
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(EdgeAttemptError::Cancelled);
    }
    if total_audio_bytes == 0 {
        return Err(EdgeAttemptError::Fatal(
            "Edge 语音服务未返回有效音频数据".into(),
        ));
    }
    Ok(reusable)
}

/// Proactively establish & configure a warm Edge WebSocket connection in the background
/// (debounced and non-blocking) so the next click on「朗读」skips TCP/TLS/101 handshake.
pub fn prewarm_edge_connection(proxy_mode: ProxyMode) {
    if is_edge_offline_circuit_open() {
        return;
    }
    {
        let guard = EDGE_WS_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref conn) = *guard {
            if conn.proxy_mode == proxy_mode && conn.last_used.elapsed() < EDGE_PREWARM_FRESH_TTL {
                return;
            }
        }
    }
    if EDGE_PREWARMING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("edge-tts-prewarm".into())
        .spawn(move || {
            let cancel = CancelToken::new();
            let res = connect_edge_ws_with_resilience(proxy_mode, &cancel);
            if let Ok(conn) = res {
                let mut guard = EDGE_WS_POOL.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none()
                    || guard
                        .as_ref()
                        .is_some_and(|old| old.proxy_mode != proxy_mode || old.last_used.elapsed() >= EDGE_PREWARM_FRESH_TTL)
                {
                    *guard = Some(conn);
                }
            }
            EDGE_PREWARMING.store(false, Ordering::Release);
        });
}

fn close_ws_gracefully(conn: PooledEdgeConn) {
    let h = conn.ws.get();
    if !h.is_null() {
        unsafe {
            let _ = WinHttpWebSocketClose(h, 1000, None, 0);
        }
    }
    drop(conn);
}

/// Stream-synthesize `text` using Microsoft Edge Neural TTS (`24kHz 48kbps mono MP3`),
/// invoking `on_mp3_chunk` as each `Path:audio` WebSocket frame arrives without waiting
/// for `Path:turn.end`. Uses `CancelToken` abort hooks (`<0.05ms` cancel, zero polling threads).
pub fn synthesize_edge_mp3_streaming<F>(
    text: &str,
    voice_name: &str,
    rate_code: &str,
    proxy_mode: ProxyMode,
    cancel: &CancelToken,
    mut on_mp3_chunk: F,
) -> Result<(), String>
where
    F: FnMut(&[u8]) -> Result<(), String>,
{
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    if is_edge_offline_circuit_open() {
        return Err("Edge 在线语音暂处于离线熔断期，快速回退本地语音".into());
    }

    // Fast path: reuse an already-upgraded WebSocket from the pool (`0ms` handshake!)
    if let Some(warm_conn) = take_pooled_edge_conn(proxy_mode) {
        let mut emitted_any = false;
        let res = synthesize_turn_on_ws_streaming(
            &warm_conn,
            text,
            voice_name,
            rate_code,
            cancel,
            |chunk| {
                emitted_any = true;
                on_mp3_chunk(chunk)
            },
        );
        match res {
            Ok(reusable) => {
                if reusable {
                    return_pooled_edge_conn(warm_conn);
                } else {
                    close_ws_gracefully(warm_conn);
                }
                return Ok(());
            }
            Err(EdgeAttemptError::Cancelled) => {
                drop(warm_conn);
                return Err("cancelled".into());
            }
            Err(_) if !emitted_any => {
                // Pooled socket went stale before emitting any audio; reconnect cleanly below.
                drop(warm_conn);
            }
            Err(EdgeAttemptError::ClockSkewRetry) => {
                drop(warm_conn);
                return Err("Edge 语音服务拒绝连接 (HTTP 403)".into());
            }
            Err(EdgeAttemptError::AuthRejected(status)) => {
                drop(warm_conn);
                return Err(format!("Edge 语音服务拒绝连接 (HTTP {status})"));
            }
            Err(EdgeAttemptError::TransportFailed(m)) | Err(EdgeAttemptError::Fatal(m)) => {
                drop(warm_conn);
                return Err(m);
            }
        }
    }

    // Fresh connection with automatic clock-skew, version-profile, and Auto->Direct resilience
    let fresh_conn = match connect_edge_ws_with_resilience(proxy_mode, cancel) {
        Ok(c) => c,
        Err(EdgeAttemptError::Cancelled) => return Err("cancelled".into()),
        Err(EdgeAttemptError::ClockSkewRetry) => {
            return Err("Edge 语音时钟校准后仍被拒绝 (HTTP 403)".into());
        }
        Err(EdgeAttemptError::AuthRejected(status)) => {
            return Err(format!("Edge 语音服务拒绝连接 (HTTP {status})"));
        }
        Err(EdgeAttemptError::TransportFailed(message)) | Err(EdgeAttemptError::Fatal(message)) => {
            return Err(message);
        }
    };

    match synthesize_turn_on_ws_streaming(
        &fresh_conn,
        text,
        voice_name,
        rate_code,
        cancel,
        on_mp3_chunk,
    ) {
        Ok(reusable) => {
            if reusable {
                return_pooled_edge_conn(fresh_conn);
            } else {
                close_ws_gracefully(fresh_conn);
            }
            Ok(())
        }
        Err(EdgeAttemptError::Cancelled) => {
            drop(fresh_conn);
            Err("cancelled".into())
        }
        Err(EdgeAttemptError::ClockSkewRetry) => {
            drop(fresh_conn);
            Err("Edge 语音服务拒绝连接 (HTTP 403)".into())
        }
        Err(EdgeAttemptError::AuthRejected(status)) => {
            drop(fresh_conn);
            Err(format!("Edge 语音服务拒绝连接 (HTTP {status})"))
        }
        Err(EdgeAttemptError::TransportFailed(message)) | Err(EdgeAttemptError::Fatal(message)) => {
            drop(fresh_conn);
            Err(message)
        }
    }
}

/// Synthesize `text` using Microsoft Edge Neural TTS into MP3 bytes (`24kHz 48kbps mono`).
/// Reuses a warm pre-connected WebSocket when available (`0ms` handshake).
pub fn synthesize_edge_mp3(
    text: &str,
    voice_name: &str,
    rate_code: &str,
    proxy_mode: ProxyMode,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<u8>, String> {
    let token = CancelToken::new();
    if cancel.load(Ordering::Relaxed) {
        token.cancel();
        return Err("cancelled".into());
    }
    let mut mp3_audio = Vec::with_capacity(32 * 1024);
    synthesize_edge_mp3_streaming(text, voice_name, rate_code, proxy_mode, &token, |chunk| {
        if cancel.load(Ordering::Relaxed) {
            token.cancel();
            return Err("cancelled".into());
        }
        mp3_audio.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(mp3_audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_sec_ms_gec_v2_matches_upstream_golden_vector() {
        let token = generate_sec_ms_gec_v2(1_700_000_000.0);
        assert_eq!(
            token,
            "2CD23A2CA0B2595A-F3C846C370E05F9CC83ACC5F995C5F5D87A4D0F14CE8936A0F902E64099E38A2"
        );
    }

    #[test]
    fn parse_http_date_unix_secs_parses_rfc2616_correctly() {
        assert_eq!(
            parse_http_date_unix_secs("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(0)
        );
        assert_eq!(
            parse_http_date_unix_secs("Tue, 14 Nov 2023 22:13:20 GMT"),
            Some(1_700_000_000)
        );
        assert_eq!(parse_http_date_unix_secs("not-a-date"), None);
    }

    #[test]
    fn edge_attempt_plan_rotates_profiles_and_falls_back_from_auto_to_direct() {
        let auto_plan = build_edge_attempt_plan(ProxyMode::Auto, 1);
        assert_eq!(auto_plan.len(), EDGE_CLIENT_PROFILES.len() * 2);
        // Starts with preferred profile on Auto, rotates through all profiles, then repeats on Direct
        assert_eq!(auto_plan[0], (1, ProxyMode::Auto));
        assert_eq!(auto_plan[1], (2, ProxyMode::Auto));
        assert_eq!(auto_plan[2], (0, ProxyMode::Auto));
        assert_eq!(auto_plan[3], (1, ProxyMode::Direct));
        assert_eq!(auto_plan[4], (2, ProxyMode::Direct));
        assert_eq!(auto_plan[5], (0, ProxyMode::Direct));

        // Explicit Direct mode only tries Direct (no redundant Auto attempts)
        let direct_plan = build_edge_attempt_plan(ProxyMode::Direct, 0);
        assert_eq!(direct_plan.len(), EDGE_CLIENT_PROFILES.len());
        assert!(direct_plan.iter().all(|&(_, m)| m == ProxyMode::Direct));
        assert!(EDGE_CLIENT_PROFILES
            .iter()
            .all(|p| p.gec_version.starts_with("2-") && p.user_agent.contains("Edg/")));
    }

    #[test]
    fn handshake_http_status_classification_separates_auth_and_transport() {
        assert_eq!(
            classify_handshake_http_status(401),
            EdgeAttemptError::AuthRejected(401)
        );
        assert_eq!(
            classify_handshake_http_status(403),
            EdgeAttemptError::AuthRejected(403)
        );
        assert!(matches!(
            classify_handshake_http_status(0),
            EdgeAttemptError::TransportFailed(_)
        ));
        assert!(matches!(
            classify_handshake_http_status(407),
            EdgeAttemptError::TransportFailed(_)
        ));
        assert!(matches!(
            classify_handshake_http_status(503),
            EdgeAttemptError::TransportFailed(_)
        ));
        assert!(matches!(
            classify_handshake_http_status(429),
            EdgeAttemptError::Fatal(_)
        ));
    }

    #[test]
    fn transport_failure_skips_profile_rotation_and_falls_back_auto_to_direct_once() {
        let cancel = AtomicBool::new(false);

        // Auto mode offline: tries preferred profile on Auto ONCE, then Direct ONCE (2 total, not 6!).
        let mut tried_auto = Vec::new();
        let res = run_edge_connect_attempts::<(), _>(
            ProxyMode::Auto,
            1,
            &cancel,
            |idx, proxy| {
                tried_auto.push((idx, proxy));
                Err(EdgeAttemptError::TransportFailed("DNS timeout".into()))
            },
        );
        assert!(matches!(res, Err(EdgeAttemptError::TransportFailed(_))));
        assert_eq!(
            tried_auto,
            vec![(1, ProxyMode::Auto), (1, ProxyMode::Direct)],
            "TransportFailed must skip remaining UA/GEC profiles on each proxy mode"
        );

        // Direct mode offline: tries preferred profile on Direct ONCE (1 total, not 3!).
        let mut tried_direct = Vec::new();
        let res_direct = run_edge_connect_attempts::<(), _>(
            ProxyMode::Direct,
            2,
            &cancel,
            |idx, proxy| {
                tried_direct.push((idx, proxy));
                Err(EdgeAttemptError::TransportFailed("connect refused".into()))
            },
        );
        assert!(matches!(res_direct, Err(EdgeAttemptError::TransportFailed(_))));
        assert_eq!(tried_direct, vec![(2, ProxyMode::Direct)]);
    }

    #[test]
    fn auth_rejected_rotates_all_profiles_and_combines_with_proxy_fallback() {
        let cancel = AtomicBool::new(false);

        // HTTP 403 on profile 0 and 1 rotates to profile 2 and succeeds on Auto.
        let mut tried = Vec::new();
        let ok = run_edge_connect_attempts(ProxyMode::Auto, 0, &cancel, |idx, proxy| {
            tried.push((idx, proxy));
            if idx == 2 {
                Ok("connected")
            } else {
                Err(EdgeAttemptError::AuthRejected(403))
            }
        });
        assert_eq!(ok, Ok(("connected", 2)));
        assert_eq!(
            tried,
            vec![
                (0, ProxyMode::Auto),
                (1, ProxyMode::Auto),
                (2, ProxyMode::Auto)
            ]
        );

        // Broken Auto proxy (TransportFailed) skips remaining Auto profiles, then Direct
        // encounters HTTP 401 on preferred profile and rotates to the next profile to succeed.
        let mut mixed = Vec::new();
        let ok_mixed = run_edge_connect_attempts(ProxyMode::Auto, 1, &cancel, |idx, proxy| {
            mixed.push((idx, proxy));
            match (idx, proxy) {
                (_, ProxyMode::Auto) => Err(EdgeAttemptError::TransportFailed("proxy dead".into())),
                (1, ProxyMode::Direct) => Err(EdgeAttemptError::AuthRejected(401)),
                (2, ProxyMode::Direct) => Ok("direct-ok"),
                _ => unreachable!("should succeed on (2, Direct)"),
            }
        });
        assert_eq!(ok_mixed, Ok(("direct-ok", 2)));
        assert_eq!(
            mixed,
            vec![
                (1, ProxyMode::Auto),
                (1, ProxyMode::Direct),
                (2, ProxyMode::Direct)
            ]
        );
    }

    #[test]
    fn offline_circuit_breaker_short_circuits_in_under_5ms_and_resets_cleanly() {
        let _guard = BREAKER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_edge_offline_breaker();
        assert!(!is_edge_offline_circuit_open());
        assert!(edge_offline_remaining().is_none());

        // Default 60s breaker opens and causes synthesize_edge_mp3 to short-circuit instantly.
        trip_edge_offline_breaker();
        assert!(is_edge_offline_circuit_open());
        let rem = edge_offline_remaining().expect("remaining duration must be present");
        assert!(
            rem > Duration::from_secs(50) && rem <= Duration::from_secs(EDGE_OFFLINE_BREAKER_SECS),
            "unexpected breaker remaining: {rem:?}"
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let err = synthesize_edge_mp3(
            "hello",
            "en-US-AvaMultilingualNeural",
            "1.0x",
            ProxyMode::Auto,
            &cancel,
        )
        .expect_err("open offline breaker must fail fast without network");
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(5),
            "offline breaker short-circuit should take <5ms, got {elapsed:?}"
        );
        assert!(err.contains("离线熔断"), "unexpected error message: {err}");

        // Prewarm must also be a zero-thread no-op while open.
        prewarm_edge_connection(ProxyMode::Auto);
        assert!(!EDGE_PREWARMING.load(Ordering::Acquire));

        // Short-duration breaker expires automatically.
        trip_edge_offline_breaker_for(Duration::from_millis(20));
        assert!(is_edge_offline_circuit_open());
        std::thread::sleep(Duration::from_millis(35));
        assert!(!is_edge_offline_circuit_open());

        // Manual reset immediately clears a tripped 60s breaker.
        trip_edge_offline_breaker();
        assert!(is_edge_offline_circuit_open());
        reset_edge_offline_breaker();
        assert!(!is_edge_offline_circuit_open());
    }

    #[test]
    fn cancel_token_hook_aborts_edge_handle_synchronously_without_polling_thread() {
        let ua = HSTRING::from("Bluefeather-CancelTest/1.0");
        let raw = unsafe {
            WinHttpOpen(
                &ua,
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        assert!(!raw.is_null(), "WinHttpOpen failed in test");
        let closable = ClosableHandle::new(raw);
        assert!(!closable.get().is_null());

        let token = CancelToken::new();
        let _guard = bind_handle_cancel_hook(&closable, &token);

        let t0 = Instant::now();
        token.cancel();
        let elapsed = t0.elapsed();

        assert!(
            closable.get().is_null(),
            "CancelToken::cancel must synchronously close the Edge WinHTTP handle"
        );
        assert!(
            elapsed < Duration::from_millis(5),
            "synchronous abort took too long: {elapsed:?}"
        );

        // Pre-cancelled token immediately short-circuits streaming synthesis with zero network I/O
        let err = synthesize_edge_mp3_streaming(
            "test",
            "zh-CN-XiaoxiaoNeural",
            "1.0x",
            ProxyMode::Direct,
            &token,
            |_| Ok(()),
        )
        .expect_err("pre-cancelled token must abort immediately");
        assert_eq!(err, "cancelled");
    }
}
