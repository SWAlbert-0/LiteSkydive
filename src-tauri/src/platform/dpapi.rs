use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

const DPAPI_PREFIX: &str = "dpapi:";

/// Encrypts a sensitive string bound to the current Windows user account via DPAPI.
/// Empty strings remain empty without creating unnecessary blobs.
#[cfg(windows)]
pub fn encrypt_secret(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    if plaintext.starts_with(DPAPI_PREFIX) {
        return Ok(plaintext.to_string());
    }

    use std::ptr::null_mut;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let bytes = plaintext.as_bytes();
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();

    let ok = unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            Some(null_mut()),
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if let Err(e) = ok {
        return Err(format!("DPAPI 加密失败: {e}"));
    }

    let encrypted_slice =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let encoded = format!("{DPAPI_PREFIX}{}", BASE64.encode(encrypted_slice));

    unsafe {
        let _ = LocalFree(HLOCAL(output.pbData as *mut _));
    }

    Ok(encoded)
}

/// Decrypts a DPAPI-protected string. Plaintext values without `dpapi:` prefix are returned as-is
/// for seamless migration, and will be encrypted on the next save.
#[cfg(windows)]
pub fn decrypt_secret(stored: &str) -> Result<String, String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    let Some(b64) = stored.strip_prefix(DPAPI_PREFIX) else {
        return Ok(stored.to_string());
    };

    use std::ptr::null_mut;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let raw = BASE64
        .decode(b64)
        .map_err(|e| format!("DPAPI 密文 Base64 解码失败: {e}"))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();

    let ok = unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            Some(null_mut()),
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if let Err(e) = ok {
        return Err(format!("DPAPI 解密失败: {e}"));
    }

    let plain_slice =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let result = String::from_utf8(plain_slice.to_vec())
        .map_err(|e| format!("DPAPI 明文 UTF-8 解码失败: {e}"));

    unsafe {
        let _ = LocalFree(HLOCAL(output.pbData as *mut _));
    }

    result
}

#[cfg(not(windows))]
pub fn encrypt_secret(plaintext: &str) -> Result<String, String> {
    Ok(plaintext.to_string())
}

#[cfg(not(windows))]
pub fn decrypt_secret(stored: &str) -> Result<String, String> {
    Ok(stored.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_ascii_unicode_and_empty() {
        assert_eq!(encrypt_secret("").unwrap(), "");
        assert_eq!(decrypt_secret("").unwrap(), "");

        let secret = "sk-test-1234567890-密钥测试";
        let enc = encrypt_secret(secret).expect("encrypt");
        assert!(enc.starts_with(DPAPI_PREFIX));
        assert_ne!(enc, secret);

        let dec = decrypt_secret(&enc).expect("decrypt");
        assert_eq!(dec, secret);
    }
}
