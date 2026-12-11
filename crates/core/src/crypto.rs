use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

#[derive(Debug)]
pub enum CryptoError {
    Empty,
    Decode,
    Windows(u32),
}

fn blob_from(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    }
}

unsafe fn blob_to_vec(blob: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    // SAFETY: blob 由 CryptProtectData / CryptUnprotectData 分配，在用 LocalFree 释放前
    // 按 cbData 读取是有效的；缓冲区只在这里释放一次。
    unsafe {
        let slice = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize);
        let out = slice.to_vec();
        let _ = LocalFree(Some(HLOCAL(blob.pbData as *mut _)));
        out
    }
}

pub fn protect(plain: &str) -> Result<String, CryptoError> {
    if plain.is_empty() {
        return Err(CryptoError::Empty);
    }
    let input = plain.as_bytes();
    let in_blob = blob_from(input);
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let result = unsafe {
        CryptProtectData(
            &in_blob,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if let Err(err) = result {
        return Err(CryptoError::Windows(err.code().0 as u32));
    }
    let cipher = unsafe { blob_to_vec(&out_blob) };
    Ok(BASE64.encode(cipher))
}

pub fn unprotect(cipher: &str) -> Result<String, CryptoError> {
    if cipher.is_empty() {
        return Err(CryptoError::Empty);
    }
    let raw = BASE64.decode(cipher).map_err(|_| CryptoError::Decode)?;
    let in_blob = blob_from(&raw);
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let result = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if let Err(err) = result {
        return Err(CryptoError::Windows(err.code().0 as u32));
    }
    let plain = unsafe { blob_to_vec(&out_blob) };
    String::from_utf8(plain).map_err(|_| CryptoError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protect_then_unprotect_round_trips() {
        let cipher = protect("P@ss,中文!").expect("protect");
        assert_ne!(cipher, "P@ss,中文!");
        assert_eq!(unprotect(&cipher).expect("unprotect"), "P@ss,中文!");
    }

    #[test]
    fn empty_input_is_rejected() {
        assert!(matches!(protect(""), Err(CryptoError::Empty)));
        assert!(matches!(unprotect(""), Err(CryptoError::Empty)));
    }

    #[test]
    fn garbage_cipher_fails_without_panic() {
        assert!(unprotect("not-base64!!").is_err());
    }
}
