//! Windows Authenticode: checks that an executable carries a valid signature that chains to a trusted root
//! (WinVerifyTrust, the same check Windows itself makes) and reports who signed it.

use std::path::Path;

/// Who signed a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Publisher {
    /// The certificate subject; this is what is compared.
    pub subject: String,
    /// Its common name; this is what is shown.
    pub name: String,
}

/// The publisher of a validly signed file; `None` when the file is unsigned, tampered with or untrusted, or not on
/// Windows.
#[cfg(not(windows))]
pub fn signer_of(_path: &Path) -> Option<Publisher> {
    None
}

#[cfg(windows)]
pub fn signer_of(path: &Path) -> Option<Publisher> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Security::WinTrust::*;

    let path: Vec<u16> = std::path::absolute(path).ok()?.as_os_str().encode_wide().chain([0]).collect();
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path.as_ptr(),
        hFile: null_mut(),
        pgKnownSubject: null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE, // works offline; the signature is timestamped
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL, // no network
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and what it points to (`file`, `path`) outlive both calls. The second one frees the state the
    // first one made, so the certificate is read in between.
    unsafe {
        let trusted = WinVerifyTrust(INVALID_HANDLE_VALUE, &mut action, (&raw mut data).cast()) == 0;
        let publisher = if trusted { signer(data.hWVTStateData) } else { None };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(INVALID_HANDLE_VALUE, &mut action, (&raw mut data).cast());
        publisher
    }
}

/// The certificate that made the (primary) signature.
///
/// # Safety
/// `state` must be the state of a successful WinVerifyTrust call that isn't closed yet.
#[cfg(windows)]
unsafe fn signer(state: windows_sys::Win32::Foundation::HANDLE) -> Option<Publisher> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Security::Cryptography::*;
    use windows_sys::Win32::Security::WinTrust::*;

    // SAFETY: each pointer comes from the call before it and is checked; they live as long as the state. The text
    // functions get the size of the buffer they write to.
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, 0, 0).as_ref()?;
        let chain = signer.pasCertChain.as_ref().filter(|_| signer.csCertChain > 0)?;
        let cert = chain.pCert.as_ref()?;
        let subject = &(*cert.pCertInfo).Subject;
        let text = |read: &dyn Fn(*mut u16, u32) -> u32| {
            let mut buffer = vec![0u16; read(null_mut(), 0) as usize];
            let len = read(buffer.as_mut_ptr(), buffer.len() as u32) as usize; // with the null at the end
            Some(String::from_utf16_lossy(buffer.get(..len.checked_sub(1)?)?)).filter(|t| !t.is_empty())
        };
        let format = CERT_X500_NAME_STR | CERT_NAME_STR_REVERSE_FLAG;
        Some(Publisher {
            subject: text(&|out, len| CertNameToStrW(cert.dwCertEncodingType, subject, format, out, len))?,
            name: text(&|out, len| CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, null(), out, len)).unwrap_or_default(),
        })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn reports_the_publisher_of_signed_files_only() {
        let dir = std::env::temp_dir().join(format!("zawsql-test-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A file that carries its signature itself, as the app does (many system files are signed by a catalog).
        let system = std::env::var("SystemRoot").unwrap();
        let signed = Path::new(&system).join(r"System32\ntdll.dll");
        let publisher = signer_of(&signed).expect("ntdll.dll is signed");
        assert!(publisher.subject.contains("O=Microsoft Corporation"), "{publisher:?}");
        assert!(publisher.name.starts_with("Microsoft"), "{publisher:?}");

        // A copy with one byte changed in the signed content no longer verifies.
        let tampered = dir.join("tampered.dll");
        let mut bytes = std::fs::read(&signed).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        std::fs::write(&tampered, bytes).unwrap();
        assert_eq!(signer_of(&tampered), None);

        let unsigned = dir.join("unsigned.exe");
        std::fs::write(&unsigned, "MZ not really a program").unwrap();
        assert_eq!(signer_of(&unsigned), None);
        assert_eq!(signer_of(&dir.join("missing.exe")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
