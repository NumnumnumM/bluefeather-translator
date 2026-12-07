//! Windows DPAPI credential encryption/decryption (100% compatible with v1.5.2).

use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

fn zero_slice(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

pub fn protect_dpapi(plaintext: &[u8], entropy: &[u8]) -> Result<Vec<u8>, u32> {
    let mut src = plaintext.to_vec();
    let mut salt = entropy.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: src.len() as u32,
        pbData: src.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: salt.len() as u32,
        pbData: salt.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let res = unsafe {
        CryptProtectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    zero_slice(&mut src);
    zero_slice(&mut salt);
    if res.is_err() {
        return Err(unsafe { windows::Win32::Foundation::GetLastError().0 });
    }
    let out = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        let mut_slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
        zero_slice(mut_slice);
        let _ = LocalFree(HLOCAL(out_blob.pbData as _));
        vec
    };
    Ok(out)
}

pub fn unprotect_dpapi(ciphertext: &[u8], entropy: &[u8]) -> Result<Vec<u8>, u32> {
    let mut src = ciphertext.to_vec();
    let mut salt = entropy.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: src.len() as u32,
        pbData: src.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: salt.len() as u32,
        pbData: salt.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let res = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    zero_slice(&mut src);
    zero_slice(&mut salt);
    if res.is_err() {
        return Err(unsafe { windows::Win32::Foundation::GetLastError().0 });
    }
    let out = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        let mut_slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
        zero_slice(mut_slice);
        let _ = LocalFree(HLOCAL(out_blob.pbData as _));
        vec
    };
    Ok(out)
}
