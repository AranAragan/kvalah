//! OS-owned protection for an explicitly selected Workspace credential.
use std::io;
use zeroize::Zeroizing;

const MAX_SECRET: usize = 4096;
const MAX_ENVELOPE: usize = 8192;

/// Wrap a key under the current Windows user or store it in the default
/// macOS Keychain. An empty successful envelope denotes a Keychain reference.
pub fn protect(scope: &[u8; 32], secret: &[u8]) -> io::Result<Vec<u8>> {
    if secret.is_empty() || secret.len() > MAX_SECRET {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    platform::protect(scope, secret)
}

pub fn open(scope: &[u8; 32], envelope: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    if envelope.len() > MAX_ENVELOPE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    platform::open(scope, envelope)
}

/// Retire only the named credential of a proved, unpublished transaction.
/// The caller supplies the original frame and owns the durable journal.
pub fn discard_pending(scope: &[u8; 32], secret: &[u8]) -> io::Result<()> {
    if secret.is_empty() || secret.len() > MAX_SECRET {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(target_os = "macos")]
    {
        platform::discard_pending(scope, secret)
    }
    #[cfg(not(target_os = "macos"))]
    {
        // DPAPI returns an envelope and keeps no per-transaction item.
        let _ = scope;
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{ptr, slice};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    use zeroize::Zeroize;

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr().cast_mut(),
        }
    }

    fn copy_output(mut output: CRYPT_INTEGER_BLOB, limit: usize) -> io::Result<Zeroizing<Vec<u8>>> {
        if output.pbData.is_null() {
            return Err(io::Error::other("DPAPI returned no data"));
        }
        let length = output.cbData as usize;
        // SAFETY: Successful DPAPI calls return a writable, LocalFree-owned
        // buffer of cbData bytes. The allocation is used only in this function.
        let bytes = unsafe { slice::from_raw_parts_mut(output.pbData, length) };
        let result = if bytes.is_empty() || bytes.len() > limit {
            Err(io::ErrorKind::InvalidData.into())
        } else {
            Ok(Zeroizing::new(bytes.to_vec()))
        };
        bytes.zeroize();
        // SAFETY: The buffer is no longer borrowed and is released once.
        unsafe { LocalFree(ptr::replace(&mut output.pbData, ptr::null_mut()).cast()) };
        result
    }

    pub(super) fn protect(scope: &[u8; 32], secret: &[u8]) -> io::Result<Vec<u8>> {
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: input and entropy are valid for the duration of this
        // synchronous API. The flags select current-user DPAPI without prompts.
        let result = unsafe {
            CryptProtectData(
                &blob(secret),
                ptr::null(),
                &blob(scope),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(copy_output(output, MAX_ENVELOPE)?.to_vec())
    }

    pub(super) fn open(scope: &[u8; 32], envelope: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        if envelope.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: input buffers and output are valid for this synchronous call.
        let result = unsafe {
            CryptUnprotectData(
                &blob(envelope),
                ptr::null_mut(),
                &blob(scope),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        copy_output(output, MAX_SECRET)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{ffi::c_void, ptr, slice};
    use zeroize::Zeroize;

    const SERVICE: &[u8] = b"org.kvalah.workspace.worker";
    const DUPLICATE_ITEM: i32 = -25299;
    const ITEM_NOT_FOUND: i32 = -25300;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainCopyDefault(keychain: *mut *mut c_void) -> i32;
        fn SecKeychainAddGenericPassword(
            keychain: *mut c_void,
            service_len: u32,
            service: *const u8,
            account_len: u32,
            account: *const u8,
            password_len: u32,
            password: *const c_void,
            item: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainFindGenericPassword(
            keychain: *mut c_void,
            service_len: u32,
            service: *const u8,
            account_len: u32,
            account: *const u8,
            password_len: *mut u32,
            password: *mut *mut c_void,
            item: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainItemFreeContent(attributes: *mut c_void, data: *mut c_void) -> i32;
        fn SecKeychainItemDelete(item: *mut c_void) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
    }

    struct Keychain(*mut c_void);
    impl Keychain {
        fn default_for_user() -> io::Result<Self> {
            let mut handle = ptr::null_mut();
            // SAFETY: CopyDefault owns its output after a successful call.
            let status = unsafe { SecKeychainCopyDefault(&mut handle) };
            if status != 0 || handle.is_null() {
                return Err(io::Error::other("default Keychain unavailable"));
            }
            Ok(Self(handle))
        }
    }

    impl Drop for Keychain {
        fn drop(&mut self) {
            // SAFETY: releases the retained reference exactly once.
            unsafe { CFRelease(self.0) };
        }
    }

    fn account(scope: &[u8; 32]) -> String {
        use std::fmt::Write as _;
        let mut value = String::with_capacity(64);
        for byte in scope {
            write!(&mut value, "{byte:02x}").expect("write to string");
        }
        value
    }

    pub(super) fn protect(scope: &[u8; 32], secret: &[u8]) -> io::Result<Vec<u8>> {
        let keychain = Keychain::default_for_user()?;
        let account = account(scope);
        // SAFETY: the live keychain and all input buffers remain valid for
        // this call. No item reference is requested.
        let status = unsafe {
            SecKeychainAddGenericPassword(
                keychain.0,
                SERVICE.len() as u32,
                SERVICE.as_ptr(),
                account.len() as u32,
                account.as_ptr(),
                secret.len() as u32,
                secret.as_ptr().cast(),
                ptr::null_mut(),
            )
        };
        match status {
            0 => Ok(Vec::new()),
            DUPLICATE_ITEM if open(scope, &[])?.as_slice() == secret => Ok(Vec::new()),
            _ => Err(io::Error::other(
                "could not save the Workspace key in Keychain",
            )),
        }
    }

    struct Item(*mut c_void);
    impl Drop for Item {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: releases a retained Keychain item reference once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn find(scope: &[u8; 32]) -> io::Result<Option<(Item, Zeroizing<Vec<u8>>)>> {
        let keychain = Keychain::default_for_user()?;
        let account = account(scope);
        let mut length = 0;
        let mut password = ptr::null_mut();
        let mut item = Item(ptr::null_mut());
        // SAFETY: only the specific service, account and default keychain
        // are searched. Security.framework returns owned item and password outputs.
        let status = unsafe {
            SecKeychainFindGenericPassword(
                keychain.0,
                SERVICE.len() as u32,
                SERVICE.as_ptr(),
                account.len() as u32,
                account.as_ptr(),
                &mut length,
                &mut password,
                &mut item.0,
            )
        };
        if status == ITEM_NOT_FOUND {
            return Ok(None);
        }
        if status != 0 || password.is_null() {
            return Err(io::Error::other("Workspace key unavailable in Keychain"));
        }
        // SAFETY: successful lookup returned a mutable allocation of length bytes.
        let bytes = unsafe { slice::from_raw_parts_mut(password.cast::<u8>(), length as usize) };
        let result = if item.0.is_null() || bytes.is_empty() || bytes.len() > MAX_SECRET {
            Err(io::ErrorKind::InvalidData.into())
        } else {
            Ok(Some((item, Zeroizing::new(bytes.to_vec()))))
        };
        bytes.zeroize();
        // SAFETY: releases the returned allocation after its last use.
        unsafe { SecKeychainItemFreeContent(ptr::null_mut(), password) };
        result
    }

    pub(super) fn open(scope: &[u8; 32], envelope: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        if !envelope.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        find(scope)?
            .map(|(_, secret)| secret)
            .ok_or_else(|| io::Error::other("Workspace key unavailable in Keychain"))
    }

    pub(super) fn discard_pending(scope: &[u8; 32], secret: &[u8]) -> io::Result<()> {
        let Some((item, stored)) = find(scope)? else {
            return Ok(());
        };
        if stored.as_slice() != secret {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // SAFETY: the retained reference is to the exact item whose contents
        // were checked. The OS enforces the item's existing access controls.
        let status = unsafe { SecKeychainItemDelete(item.0) };
        if status != 0 && status != ITEM_NOT_FOUND {
            return Err(io::Error::other(
                "could not retire the pending Workspace key",
            ));
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;
    pub(super) fn protect(_: &[u8; 32], _: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn open(_: &[u8; 32], _: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
