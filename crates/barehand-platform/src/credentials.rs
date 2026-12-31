//! API keys in Windows Credential Manager, never in `config.json`.

use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

/// The credential target for a connection.
pub fn target_for(connection: &str) -> String {
    format!("barehand:connection:{connection}")
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

struct CredentialGuard(*mut CREDENTIALW);

impl Drop for CredentialGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was returned by CredReadW and is freed exactly once here.
            unsafe { CredFree(self.0.cast()) };
        }
    }
}

/// Read a generic secret. Missing or unreadable entries return None.
pub fn get_secret(target: &str) -> Option<String> {
    let target_wide = wide(target);
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: target_wide is NUL terminated, credential is a valid out-parameter.
    let result = unsafe { CredReadW(PCWSTR(target_wide.as_ptr()), CRED_TYPE_GENERIC, None, &mut credential) };
    if result.is_err() || credential.is_null() {
        return None;
    }
    let _guard = CredentialGuard(credential);
    // SAFETY: CredReadW filled the structure and guard keeps it alive; blob fields are consistent.
    let (blob, size) = unsafe { ((*credential).CredentialBlob, (*credential).CredentialBlobSize) };
    if blob.is_null() || size == 0 {
        return None;
    }
    // SAFETY: CredentialBlob points to CredentialBlobSize bytes owned by the credential.
    let bytes = unsafe { std::slice::from_raw_parts(blob, size as usize) };
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Store a generic secret for this user and machine. A successful store replaces the old value.
pub fn store_secret(target: &str, secret: &str) -> Result<(), String> {
    let secret = secret.trim();
    if secret.is_empty() {
        return delete_secret(target);
    }
    if secret.len() > 5 * 512 {
        return Err("the credential is larger than Windows Credential Manager accepts".into());
    }
    let mut target_wide = wide(target);
    let mut blob = secret.as_bytes().to_vec();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target_wide.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..CREDENTIALW::default()
    };
    // SAFETY: the structure references live buffers for the duration of the call.
    unsafe { CredWriteW(&credential, 0) }.map_err(|error| error.message())
}

/// Delete a stored secret. A missing entry counts as success.
pub fn delete_secret(target: &str) -> Result<(), String> {
    let target_wide = wide(target);
    // SAFETY: target_wide is NUL terminated.
    match unsafe { CredDeleteW(PCWSTR(target_wide.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
        Err(error) => Err(error.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_round_trips_through_credential_manager() {
        let target = format!("barehand:test:{}", std::process::id());
        store_secret(&target, "s3cret-value").unwrap();
        assert_eq!(get_secret(&target).as_deref(), Some("s3cret-value"));
        store_secret(&target, "replacement").unwrap();
        assert_eq!(get_secret(&target).as_deref(), Some("replacement"));
        delete_secret(&target).unwrap();
        assert_eq!(get_secret(&target), None);
        delete_secret(&target).unwrap();
    }

    #[test]
    fn target_names_are_namespaced() {
        assert_eq!(target_for("openai"), "barehand:connection:openai");
    }
}
