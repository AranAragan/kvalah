//! Explicit egress authorization is separate from a workspace read capability.
//! Only the host in charge of user consent may implement this interface.
use crate::{Control, Error, Workspace, operations::hex_digest, scope::Budget};
use sha2::{Digest, Sha256};
pub struct TransferRequest<'a> {
    pub workspace: &'a str,
    pub path: &'a str,
    pub worker: &'a str,
    pub digest: &'a str,
    pub bytes: u64,
}
pub trait TransferConsent {
    fn authorize(&self, request: &TransferRequest<'_>) -> bool;
}
/// No public constructor or Deserialize. No source path is sent to a peer.
pub struct Export {
    bytes: Vec<u8>,
    worker: String,
    scope: String,
}
impl Export {
    pub fn worker(&self) -> &str {
        &self.worker
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}
impl Workspace {
    pub fn export_text(
        &self,
        p: &str,
        worker: &str,
        consent: &impl TransferConsent,
        c: &Control,
    ) -> crate::Result<Export> {
        c.check()?;
        if worker.len() != 64
            || !worker.bytes().all(|x| x.is_ascii_hexdigit())
            || p.len() > 256
            || p.split('/').any(|x| x.starts_with('.'))
            || self.scope.normalize(p, &self.filter)? != p
        {
            return Err(Error::DeniedPath);
        }
        let t = self
            .scope
            .read_text(p, 65536, &self.filter, c, &mut Budget::default())?;
        let scope = self.delegation_scope();
        let digest = hex_digest(&Sha256::digest(t.text.as_bytes()));
        if !consent.authorize(&TransferRequest {
            workspace: &scope,
            path: p,
            worker,
            digest: &digest,
            bytes: t.bytes,
        }) {
            return Err(Error::DeniedPath);
        }
        c.check()?;
        Ok(Export {
            bytes: t.text.into_bytes(),
            worker: worker.into(),
            scope,
        })
    }
    pub fn check_import(&self, bytes: &[u8], c: &Control) -> crate::Result<()> {
        c.check()?;
        if bytes.is_empty() || bytes.len() > 65536 {
            return Err(Error::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| Error::Binary)?;
        if text.contains('\0') || self.filter.contains_secret(text) {
            return Err(Error::Sensitive);
        }
        c.check()
    }
}
