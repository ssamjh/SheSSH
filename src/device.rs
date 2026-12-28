//! What ties a vault to this PC: its TPM security chip, and optionally Windows Hello.

use windows::Security::Credentials::{
    KeyCredentialCreationOption, KeyCredentialManager, KeyCredentialRetrievalResult, KeyCredentialStatus,
};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::Security::Cryptography::*;
use windows::core::{Array, HSTRING, Owned};
use zeroize::{Zeroize, Zeroizing};

use crate::vault::{Error, Result};

/// Anything that can lock a secret so that only it can open it again. Tests use a stand-in.
pub trait Device {
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>>;
    fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>>;
    /// Asks for Windows Hello, then signs the challenge. `create` makes the Hello key if there isn't one.
    fn sign(&self, challenge: &[u8], create: bool) -> Result<Zeroizing<Vec<u8>>>;
}

/// Uses Windows keys with this name. Neither can be copied off the PC.
pub struct ThisPc(pub &'static str);

const RSA_BITS: u32 = 2048;
const SEALED: usize = RSA_BITS as usize / 8;
const FLAGS: NCRYPT_FLAGS = NCRYPT_FLAGS(NCRYPT_PAD_OAEP_FLAG.0 | NCRYPT_SILENT_FLAG.0);

type Chip = (Owned<NCRYPT_KEY_HANDLE>, Owned<NCRYPT_PROV_HANDLE>);

impl ThisPc {
    fn chip_key(&self, create: bool) -> windows::core::Result<Chip> {
        let name = HSTRING::from(self.0);
        unsafe {
            let mut provider = Owned::new(NCRYPT_PROV_HANDLE::default());
            NCryptOpenStorageProvider(&mut *provider, MS_PLATFORM_CRYPTO_PROVIDER, 0)?;
            let mut key = Owned::new(NCRYPT_KEY_HANDLE::default());
            let opened = NCryptOpenKey(*provider, &mut *key, &name, CERT_KEY_SPEC(0), NCRYPT_SILENT_FLAG);
            if opened.is_err() {
                if !create {
                    opened?;
                }
                // Fails rather than replacing a key that exists but couldn't be opened.
                let algorithm = NCRYPT_RSA_ALGORITHM;
                NCryptCreatePersistedKey(*provider, &mut *key, algorithm, &name, CERT_KEY_SPEC(0), NCRYPT_FLAGS(0))?;
                let bits = RSA_BITS.to_le_bytes();
                NCryptSetProperty((*key).into(), NCRYPT_LENGTH_PROPERTY, &bits, NCRYPT_FLAGS(0))?;
                NCryptFinalizeKey(*key, NCRYPT_SILENT_FLAG)?;
            }
            Ok((key, provider))
        }
    }
}

fn padding() -> BCRYPT_OAEP_PADDING_INFO {
    BCRYPT_OAEP_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM, pbLabel: std::ptr::null_mut(), cbLabel: 0 }
}

impl Device for ThisPc {
    fn seal(&self, secret: &[u8]) -> Result<Vec<u8>> {
        let seal = || -> windows::core::Result<_> {
            let (key, _provider) = self.chip_key(true)?;
            let (mut sealed, mut length) = (vec![0; SEALED], 0);
            let padding = padding();
            let padding = Some(&raw const padding as _);
            unsafe { NCryptEncrypt(*key, Some(secret), padding, Some(&mut sealed), &mut length, FLAGS)? };
            sealed.truncate(length as usize);
            Ok(sealed)
        };
        seal().map_err(|e| Error::NeedsCode(format!("its security chip (TPM) isn't usable. {}", e.message())))
    }

    fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let open = || -> windows::core::Result<_> {
            let (key, _provider) = self.chip_key(false)?;
            let (mut secret, mut length) = (Zeroizing::new(vec![0; SEALED]), 0);
            let padding = padding();
            let padding = Some(&raw const padding as _);
            unsafe { NCryptDecrypt(*key, Some(sealed), padding, Some(&mut secret), &mut length, FLAGS)? };
            secret.truncate(length as usize);
            Ok(secret)
        };
        open().map_err(|e| Error::NeedsCode(format!("its security chip (TPM) doesn't have the key. {}", e.message())))
    }

    fn sign(&self, challenge: &[u8], create: bool) -> Result<Zeroizing<Vec<u8>>> {
        hello(&HSTRING::from(self.0), challenge, create).map_err(|e| Error::NeedsCode(e.message()))?
    }
}

/// The outer error is Windows failing, the inner one is Windows Hello saying no.
fn hello(name: &HSTRING, challenge: &[u8], create: bool) -> windows::core::Result<Result<Zeroizing<Vec<u8>>>> {
    if !KeyCredentialManager::IsSupportedAsync()?.join()? {
        return Ok(Err(Error::NeedsCode("Windows Hello isn't set up.".into())));
    }
    let existing =
        || -> windows::core::Result<KeyCredentialRetrievalResult> { KeyCredentialManager::OpenAsync(name)?.join() };
    let mut key = existing()?;
    if create && key.Status()? == KeyCredentialStatus::NotFound {
        key = KeyCredentialManager::RequestCreateAsync(name, KeyCredentialCreationOption::FailIfExists)?.join()?;
    }
    if let Err(e) = check(key.Status()?) {
        return Ok(Err(e));
    }
    let challenge = CryptographicBuffer::CreateFromByteArray(challenge)?;
    let signed = key.Credential()?.RequestSignAsync(&challenge)?.join()?;
    if let Err(e) = check(signed.Status()?) {
        return Ok(Err(e));
    }
    let mut bytes = Array::new();
    CryptographicBuffer::CopyToByteArray(&signed.Result()?, &mut bytes)?;
    let signature = Zeroizing::new(bytes.to_vec());
    bytes.zeroize();
    Ok(Ok(signature))
}

fn check(status: KeyCredentialStatus) -> Result<()> {
    match status {
        KeyCredentialStatus::Success => Ok(()),
        KeyCredentialStatus::UserCanceled | KeyCredentialStatus::UserPrefersPassword => Err(Error::Cancelled),
        KeyCredentialStatus::NotFound => Err(Error::NeedsCode("Windows Hello was reset.".into())),
        KeyCredentialStatus::SecurityDeviceLocked => {
            Err(Error::NeedsCode("Windows Hello is locked after too many tries.".into()))
        }
        other => Err(Error::NeedsCode(format!("Windows Hello failed (status {}).", other.0))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::Vault;

    impl ThisPc {
        fn forget_chip_key(&self) {
            let Ok((key, _provider)) = self.chip_key(false) else { return };
            unsafe { NCryptDeleteKey(*key, 0).unwrap() };
            // Deleting also freed the handle.
            std::mem::forget(key);
        }
    }

    /// Needs a TPM, so it would fail on a PC without one.
    #[test]
    fn chip_locks_and_unlocks() {
        let pc = ThisPc("shessh-test-chip");
        pc.forget_chip_key();
        assert!(matches!(pc.open(&[0; SEALED]), Err(Error::NeedsCode(_))));
        let secret = [7; 72];
        let sealed = pc.seal(&secret).unwrap();
        assert_ne!(sealed, pc.seal(&secret).unwrap());
        assert_eq!(*pc.open(&sealed).unwrap(), secret);
        let mut bad = sealed.clone();
        bad[100] ^= 1;
        assert!(matches!(pc.open(&bad), Err(Error::NeedsCode(_))));
        // A new key, as another PC would have, can't open what the old one locked.
        pc.forget_chip_key();
        pc.seal(&secret).unwrap();
        assert!(matches!(pc.open(&sealed), Err(Error::NeedsCode(_))));
        pc.forget_chip_key();
        assert!(pc.chip_key(false).is_err());
    }

    /// Shows real Windows Hello prompts, so it only runs when asked for:
    /// `cargo test hello_on_this_pc -- --ignored`
    #[test]
    #[ignore = "needs a person to answer Windows Hello"]
    fn hello_on_this_pc() {
        let pc = ThisPc("shessh-test-hello");
        let folder = std::env::temp_dir().join("shessh-test-hello");
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("test.vault");
        let test = || -> Result<()> {
            let (mut vault, _) = Vault::create(&path)?;
            vault.lock_to_this_pc(&pc, true)?;
            drop(vault);
            assert!(Vault::open(&path, &pc)?.needs_hello());
            Ok(())
        };
        let result = test();
        std::fs::remove_dir_all(&folder).unwrap();
        pc.forget_chip_key();
        if let Ok(deleting) = KeyCredentialManager::DeleteAsync(&HSTRING::from(pc.0)) {
            let _ = deleting.join();
        }
        result.unwrap();
    }
}
