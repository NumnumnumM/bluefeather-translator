//! Compact, zero-dependency SHA-256 (Windows CNG `bcrypt.dll` hardware SHA-NI streaming fast
//! path with seamless pure-Rust fallback) and strict Base64 codecs.

use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::{w, PCSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const SHA256_DIGEST_LEN: usize = 32;
const CNG_MAX_CHUNK_BYTES: usize = 64 * 1024 * 1024;
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

fn digest_to_hex(digest: &[u8; SHA256_DIGEST_LEN]) -> String {
    let mut out = String::with_capacity(SHA256_DIGEST_LEN * 2);
    for &byte in digest {
        out.push(HEX_LOWER[(byte >> 4) as usize] as char);
        out.push(HEX_LOWER[(byte & 0x0F) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Pure-Rust Scalar SHA-256 Fallback Implementation
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct SoftwareSha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl SoftwareSha256 {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = data.len().min(need);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.h, &block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            Self::compress(&mut self.h, chunk);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_bytes(mut self) -> [u8; SHA256_DIGEST_LEN] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        let mut out = [0u8; SHA256_DIGEST_LEN];
        for (i, word) in self.h.into_iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Windows CNG `bcrypt.dll` Hardware SHA-NI Streaming Provider
// ---------------------------------------------------------------------------

#[allow(non_camel_case_types)]
type BCRYPT_ALG_HANDLE = *mut c_void;
#[allow(non_camel_case_types)]
type BCRYPT_HASH_HANDLE = *mut c_void;
type NtStatus = i32;

struct BcryptSha256Provider {
    _module: HMODULE,
    alg_handle: BCRYPT_ALG_HANDLE,
    object_len: usize,
    create_hash: unsafe extern "system" fn(
        BCRYPT_ALG_HANDLE,
        *mut BCRYPT_HASH_HANDLE,
        *mut u8,
        u32,
        *mut u8,
        u32,
        u32,
    ) -> NtStatus,
    hash_data: unsafe extern "system" fn(BCRYPT_HASH_HANDLE, *const u8, u32, u32) -> NtStatus,
    finish_hash: unsafe extern "system" fn(BCRYPT_HASH_HANDLE, *mut u8, u32, u32) -> NtStatus,
    destroy_hash: unsafe extern "system" fn(BCRYPT_HASH_HANDLE) -> NtStatus,
}

// SAFETY: `BCRYPT_ALG_HANDLE` opened via `BCryptOpenAlgorithmProvider` is documented by Microsoft
// as thread-safe for concurrent `BCryptCreateHash` calls across threads for the lifetime of the process.
unsafe impl Send for BcryptSha256Provider {}
unsafe impl Sync for BcryptSha256Provider {}

static CNG_SHA256_PROVIDER: OnceLock<Option<BcryptSha256Provider>> = OnceLock::new();

fn cng_provider() -> Option<&'static BcryptSha256Provider> {
    CNG_SHA256_PROVIDER
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("bcrypt.dll")).ok()?;
            macro_rules! load {
                ($name:literal) => {{
                    let ptr = GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr()))?;
                    #[allow(clippy::missing_transmute_annotations)]
                    std::mem::transmute(ptr)
                }};
            }

            let open_alg: unsafe extern "system" fn(
                *mut BCRYPT_ALG_HANDLE,
                *const u16,
                *const u16,
                u32,
            ) -> NtStatus = load!("BCryptOpenAlgorithmProvider");
            let close_alg: unsafe extern "system" fn(BCRYPT_ALG_HANDLE, u32) -> NtStatus =
                load!("BCryptCloseAlgorithmProvider");
            let get_prop: unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                *mut u8,
                u32,
                *mut u32,
                u32,
            ) -> NtStatus = load!("BCryptGetProperty");
            let create_hash = load!("BCryptCreateHash");
            let hash_data = load!("BCryptHashData");
            let finish_hash = load!("BCryptFinishHash");
            let destroy_hash = load!("BCryptDestroyHash");

            // BCRYPT_SHA256_ALGORITHM = L"SHA256"
            let mut alg_handle: BCRYPT_ALG_HANDLE = std::ptr::null_mut();
            let rc = open_alg(&mut alg_handle, w!("SHA256").as_ptr(), std::ptr::null(), 0);
            if rc < 0 || alg_handle.is_null() {
                return None;
            }

            // BCRYPT_OBJECT_LENGTH = L"ObjectLength"
            let mut obj_len_u32 = 0u32;
            let mut cb_res = 0u32;
            let rc_obj = get_prop(
                alg_handle,
                w!("ObjectLength").as_ptr(),
                (&mut obj_len_u32 as *mut u32).cast::<u8>(),
                std::mem::size_of::<u32>() as u32,
                &mut cb_res,
                0,
            );
            // BCRYPT_HASH_LENGTH = L"HashDigestLength"
            let mut digest_len_u32 = 0u32;
            let mut cb_digest = 0u32;
            let rc_dig = get_prop(
                alg_handle,
                w!("HashDigestLength").as_ptr(),
                (&mut digest_len_u32 as *mut u32).cast::<u8>(),
                std::mem::size_of::<u32>() as u32,
                &mut cb_digest,
                0,
            );

            if rc_obj < 0
                || cb_res != 4
                || !(32..=65_536).contains(&obj_len_u32)
                || rc_dig < 0
                || cb_digest != 4
                || digest_len_u32 as usize != SHA256_DIGEST_LEN
            {
                let _ = close_alg(alg_handle, 0);
                return None;
            }

            Some(BcryptSha256Provider {
                _module: module,
                alg_handle,
                object_len: obj_len_u32 as usize,
                create_hash,
                hash_data,
                finish_hash,
                destroy_hash,
            })
        })
        .as_ref()
}

struct CngSha256 {
    provider: &'static BcryptSha256Provider,
    handle: BCRYPT_HASH_HANDLE,
    // Heap-pinned backing memory for `handle`; never reallocated and dropped strictly AFTER `BCryptDestroyHash`.
    _obj_buf: Box<[u8]>,
}

// SAFETY: Each `CngSha256` owns its private `BCRYPT_HASH_HANDLE` and heap `_obj_buf` exclusively.
unsafe impl Send for CngSha256 {}

impl CngSha256 {
    fn try_new(provider: &'static BcryptSha256Provider) -> Option<Self> {
        let mut obj_buf = vec![0u8; provider.object_len].into_boxed_slice();
        let mut handle: BCRYPT_HASH_HANDLE = std::ptr::null_mut();
        let rc = unsafe {
            (provider.create_hash)(
                provider.alg_handle,
                &mut handle,
                obj_buf.as_mut_ptr(),
                obj_buf.len() as u32,
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        if rc < 0 || handle.is_null() {
            return None;
        }
        Some(Self {
            provider,
            handle,
            _obj_buf: obj_buf,
        })
    }

    fn update(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        for chunk in data.chunks(CNG_MAX_CHUNK_BYTES) {
            let rc = unsafe {
                (self.provider.hash_data)(self.handle, chunk.as_ptr(), chunk.len() as u32, 0)
            };
            debug_assert!(rc >= 0, "BCryptHashData failed with NTSTATUS {rc:#x}");
        }
    }

    fn finalize_bytes(self) -> [u8; SHA256_DIGEST_LEN] {
        let mut digest = [0u8; SHA256_DIGEST_LEN];
        let rc = unsafe {
            (self.provider.finish_hash)(
                self.handle,
                digest.as_mut_ptr(),
                SHA256_DIGEST_LEN as u32,
                0,
            )
        };
        debug_assert!(rc >= 0, "BCryptFinishHash failed with NTSTATUS {rc:#x}");
        digest
    }
}

impl Drop for CngSha256 {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = (self.provider.destroy_hash)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Public Unified Streaming SHA-256 Hasher
// ---------------------------------------------------------------------------

enum Sha256Backend {
    Cng(CngSha256),
    Software(SoftwareSha256),
}

pub struct Sha256Hasher {
    backend: Sha256Backend,
}

impl Sha256Hasher {
    /// Create a streaming SHA-256 hasher backed by Windows CNG (`bcrypt.dll` hardware SHA-NI),
    /// automatically falling back to pure-Rust scalar SHA-256 if CNG initialization fails.
    pub fn new() -> Self {
        Self::new_with_cng_provider(cng_provider())
    }

    /// Explicitly construct the pure-Rust scalar SHA-256 implementation.
    pub fn new_software() -> Self {
        Self {
            backend: Sha256Backend::Software(SoftwareSha256::new()),
        }
    }

    fn new_with_cng_provider(provider: Option<&'static BcryptSha256Provider>) -> Self {
        if let Some(prov) = provider {
            if let Some(cng) = CngSha256::try_new(prov) {
                return Self {
                    backend: Sha256Backend::Cng(cng),
                };
            }
        }
        Self::new_software()
    }

    /// Returns `true` when this hasher instance is accelerated by Windows CNG `bcrypt.dll`.
    pub fn is_hardware_cng(&self) -> bool {
        matches!(self.backend, Sha256Backend::Cng(_))
    }

    pub fn update(&mut self, data: &[u8]) {
        match &mut self.backend {
            Sha256Backend::Cng(cng) => cng.update(data),
            Sha256Backend::Software(sw) => sw.update(data),
        }
    }

    pub fn finalize_bytes(self) -> [u8; SHA256_DIGEST_LEN] {
        match self.backend {
            Sha256Backend::Cng(cng) => cng.finalize_bytes(),
            Sha256Backend::Software(sw) => sw.finalize_bytes(),
        }
    }

    pub fn finalize_hex(self) -> String {
        digest_to_hex(&self.finalize_bytes())
    }
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns `true` when Windows CNG `bcrypt.dll` SHA-256 provider initialized successfully.
pub fn cng_sha256_available() -> bool {
    cng_provider().is_some()
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256Hasher::new();
    h.update(data);
    h.finalize_hex()
}

// ---------------------------------------------------------------------------
// Strict Base64 Codec
// ---------------------------------------------------------------------------

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((n >> 18) & 63) as usize] as char);
        out.push(B64_ENC[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_ENC[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ENC[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[allow(clippy::result_unit_err)]
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let v0 = b64_val(chunk[0]).ok_or(())?;
        let v1 = b64_val(chunk[1]).ok_or(())?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return Err(());
        }
        if pad2 && !pad3 {
            return Err(());
        }
        let v2 = if pad2 { 0 } else { b64_val(chunk[2]).ok_or(())? };
        let v3 = if pad3 { 0 } else { b64_val(chunk[3]).ok_or(())? };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xFF) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if !pad3 {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prng_bytes(len: usize, mut state: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let (chunks, rem) = out.as_chunks_mut::<8>();
        for chunk in chunks {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *chunk = state.to_le_bytes();
        }
        if !rem.is_empty() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let tail = state.to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
        out
    }

    #[test]
    fn cng_hardware_sha256_matches_nist_vectors_and_pure_rust_across_all_boundaries() {
        assert!(
            cng_sha256_available(),
            "Windows bcrypt.dll CNG SHA-256 provider must load on Windows"
        );
        let cng_probe = Sha256Hasher::new();
        assert!(cng_probe.is_hardware_cng());
        assert_eq!(
            cng_probe.finalize_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Seamless fallback when CNG provider is unavailable
        let mut fallback = Sha256Hasher::new_with_cng_provider(None);
        assert!(!fallback.is_hardware_cng());
        fallback.update(b"abc");
        assert_eq!(
            fallback.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Multi-length SHA-256 block & padding boundaries (0, 1, 55, 56, 63, 64, 65, 119, 120, 128, 4097, 65537)
        let boundary_lengths = [
            0usize, 1, 2, 31, 32, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 1023, 4096,
            4097, 65_535, 65_537,
        ];
        let max_len = *boundary_lengths.last().unwrap();
        let corpus = prng_bytes(max_len, 0x9E37_79B9_7F4A_7C15);

        for len in boundary_lengths {
            let slice = &corpus[..len];
            let mut hw = Sha256Hasher::new();
            assert!(hw.is_hardware_cng());
            hw.update(slice);

            let mut sw = Sha256Hasher::new_software();
            assert!(!sw.is_hardware_cng());
            sw.update(slice);

            let hw_hex = hw.finalize_hex();
            let sw_hex = sw.finalize_hex();
            assert_eq!(hw_hex, sw_hex, "CNG vs Software SHA-256 mismatch at len={len}");

            // Also verify irregular multi-chunk streaming splits (including 0-byte empty updates)
            let mut hw_stream = Sha256Hasher::new();
            let mut pos = 0usize;
            let mut step = 1usize;
            hw_stream.update(&[]);
            while pos < len {
                let end = (pos + step).min(len);
                hw_stream.update(&slice[pos..end]);
                hw_stream.update(&[]);
                pos = end;
                step = (step * 7 + 13) % 257 + 1;
            }
            assert_eq!(
                hw_stream.finalize_hex(),
                sw_hex,
                "streaming chunked CNG SHA-256 mismatch at len={len}"
            );
        }
    }

    #[test]
    fn cng_hardware_sha256_matches_pure_rust_byte_for_byte_on_16mb_buffer() {
        const SIZE_16MB: usize = 16 * 1024 * 1024;
        let buf = prng_bytes(SIZE_16MB, 0xD1B5_4A32_D192_ED03);

        // Stream in 256 KB blocks into CNG hardware SHA-256 (matching model_manager streaming IO)
        let mut hw = Sha256Hasher::new();
        assert!(hw.is_hardware_cng());
        for chunk in buf.chunks(256 * 1024) {
            hw.update(chunk);
        }
        let hw_digest = hw.finalize_bytes();
        let hw_hex = digest_to_hex(&hw_digest);

        // Stream in prime-sized blocks into pure-Rust SoftwareSha256
        let mut sw = Sha256Hasher::new_software();
        for chunk in buf.chunks(131_071) {
            sw.update(chunk);
        }
        let sw_digest = sw.finalize_bytes();
        let sw_hex = digest_to_hex(&sw_digest);

        assert_eq!(hw_digest, sw_digest, "16 MiB raw 32-byte digest mismatch");
        assert_eq!(hw_hex, sw_hex, "16 MiB hex digest mismatch");
    }
}
