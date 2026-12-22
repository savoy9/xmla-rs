//! Windows sign-in and message encryption for the current user.
//!
//! All of the crate's unsafe code is here. Each call passes Windows pointers to local buffers that
//! outlive the call, with their true lengths.
#![allow(unsafe_code)]

use super::tcp::Security;
use crate::{Error, Result};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Security::{
    Authentication::Identity::{
        AcquireCredentialsHandleW, DecryptMessage, DeleteSecurityContext, EncryptMessage,
        FreeCredentialsHandle, ISC_REQ_CONFIDENTIALITY, ISC_REQ_CONNECTION, ISC_REQ_INTEGRITY,
        ISC_REQ_REPLAY_DETECT, ISC_REQ_SEQUENCE_DETECT, InitializeSecurityContextW,
        QueryContextAttributesW, SECBUFFER_DATA, SECBUFFER_TOKEN, SECBUFFER_VERSION,
        SECPKG_ATTR_SIZES, SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP, SecBuffer, SecBufferDesc,
        SecPkgContext_Sizes,
    },
    Credentials::SecHandle,
};

const SEC_E_OK: i32 = 0;
const SEC_I_CONTINUE_NEEDED: i32 = 0x0009_0312;
/// Larger than any sign-in token Windows produces.
const MAX_TOKEN: usize = 1 << 16;

/// A security context for the current Windows user.
pub(super) struct Sspi {
    credentials: SecHandle,
    context: Option<SecHandle>,
    granted: u32,
    /// How many bytes encryption adds to a block. Zero until sign-in finishes.
    trailer: usize,
}

impl Sspi {
    pub(super) fn new() -> Result<Self> {
        let package: Vec<u16> = "Negotiate\0".encode_utf16().collect();
        let (mut credentials, mut expiry) = (SecHandle::default(), 0);
        // SAFETY: `package` ends in a null, the null pointers are optional arguments, and the
        // outputs are valid for writes.
        let status = unsafe {
            AcquireCredentialsHandleW(
                null(),
                package.as_ptr(),
                SECPKG_CRED_OUTBOUND,
                null(),
                null(),
                None,
                null(),
                &mut credentials,
                &mut expiry,
            )
        };
        check("AcquireCredentialsHandle", status)?;
        Ok(Self {
            credentials,
            context: None,
            granted: 0,
            trailer: 0,
        })
    }

    fn context(&self) -> Result<&SecHandle> {
        self.context
            .as_ref()
            .ok_or_else(|| Error::SignIn("no security context".into()))
    }
}

impl Security for Sspi {
    fn step(&mut self, server: &[u8]) -> Result<(Vec<u8>, bool)> {
        let mut server = server.to_vec();
        let mut input = [buffer(SECBUFFER_TOKEN, &mut server)];
        let input = describe(&mut input);
        let mut token = vec![0; MAX_TOKEN];
        let mut output = [buffer(SECBUFFER_TOKEN, &mut token)];
        let mut output_desc = describe(&mut output);
        let (mut context, mut expiry) = (self.context.unwrap_or_default(), 0);
        let flags = ISC_REQ_CONFIDENTIALITY
            | ISC_REQ_INTEGRITY
            | ISC_REQ_REPLAY_DETECT
            | ISC_REQ_SEQUENCE_DETECT
            | ISC_REQ_CONNECTION;
        // SAFETY: the credentials are live, the first call passes null for the context and input as
        // Windows requires, and the buffers outlive the call.
        let status = unsafe {
            InitializeSecurityContextW(
                &self.credentials,
                self.context.as_ref().map_or(null(), |c| c),
                null(),
                flags,
                0,
                SECURITY_NATIVE_DREP,
                if self.context.is_some() {
                    &input
                } else {
                    null()
                },
                0,
                &mut context,
                &mut output_desc,
                &mut self.granted,
                &mut expiry,
            )
        };
        let is_finished = status != SEC_I_CONTINUE_NEEDED;
        if is_finished {
            check("InitializeSecurityContext", status)?;
        }
        self.context = Some(context);
        token.truncate(output[0].cbBuffer as usize);
        if is_finished {
            let mut sizes = SecPkgContext_Sizes::default();
            // SAFETY: the context is live, and this attribute writes a `SecPkgContext_Sizes`.
            let status = unsafe {
                QueryContextAttributesW(&context, SECPKG_ATTR_SIZES, (&raw mut sizes).cast())
            };
            check("QueryContextAttributes", status)?;
            self.trailer = sizes.cbSecurityTrailer as usize;
        }
        Ok((token, is_finished))
    }

    fn is_encrypted(&self) -> bool {
        // The granted flags have the same values as the requested ones.
        self.granted & ISC_REQ_CONFIDENTIALITY != 0
    }

    fn seal(&mut self, data: &mut Vec<u8>) -> Result<Vec<u8>> {
        let mut token = vec![0; self.trailer];
        let mut buffers = [
            buffer(SECBUFFER_TOKEN, &mut token),
            buffer(SECBUFFER_DATA, data),
        ];
        // SAFETY: the context is live and the buffers outlive the call.
        let status = unsafe { EncryptMessage(self.context()?, 0, &describe(&mut buffers), 0) };
        check("EncryptMessage", status)?;
        let [token_len, data_len] = buffers.map(|b| b.cbBuffer as usize);
        token.truncate(token_len);
        data.truncate(data_len);
        Ok(token)
    }

    fn open(&mut self, data: &mut Vec<u8>, token: &mut [u8]) -> Result<()> {
        let mut buffers = [buffer(SECBUFFER_TOKEN, token), buffer(SECBUFFER_DATA, data)];
        // SAFETY: the context is live and the buffers outlive the call.
        let status =
            unsafe { DecryptMessage(self.context()?, &describe(&mut buffers), 0, null_mut()) };
        check("DecryptMessage", status)?;
        let len = buffers[1].cbBuffer as usize;
        data.truncate(len);
        Ok(())
    }
}

impl Drop for Sspi {
    fn drop(&mut self) {
        // SAFETY: both handles came from Windows and are released once.
        unsafe {
            if let Some(context) = &self.context {
                DeleteSecurityContext(context);
            }
            FreeCredentialsHandle(&self.credentials);
        }
    }
}

fn check(call: &str, status: i32) -> Result<()> {
    if status == SEC_E_OK {
        return Ok(());
    }
    let why = std::io::Error::from_raw_os_error(status);
    Err(Error::SignIn(format!("{call}: {why}")))
}

fn buffer(kind: u32, bytes: &mut [u8]) -> SecBuffer {
    SecBuffer {
        cbBuffer: bytes.len() as u32,
        BufferType: kind,
        pvBuffer: bytes.as_mut_ptr().cast(),
    }
}

fn describe(buffers: &mut [SecBuffer]) -> SecBufferDesc {
    SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: buffers.len() as u32,
        pBuffers: buffers.as_mut_ptr(),
    }
}
