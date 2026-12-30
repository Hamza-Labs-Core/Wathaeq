// SPDX-License-Identifier: MPL-2.0
//! RFC 3161 tokens. A token proves a time only after its imprint, its signature and the
//! authority behind it have all been checked.
use super::cms::{date, Hash, Reader, SignedData, STAMP};
use super::trust::{self, Cert, Purpose, Refusal};
use super::VerificationStatus::{self, Indeterminate, Invalid, Unsupported, Valid};
use chrono::NaiveDateTime;
use rustls_pki_types::CertificateDer;

pub(super) struct Token<'a> {
    pub cms: SignedData<'a>,
    pub hash: Hash,
    pub imprint: &'a [u8],
    pub time: NaiveDateTime,
}

impl<'a> Token<'a> {
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        let cms = SignedData::parse(raw, STAMP)?;
        let mut info = Reader(cms.content?).only(48)?;
        if info.take(2)?.0 != [1] {
            return None;
        }
        info.take(6)?;
        let mut imprint = info.take(48)?;
        let hash = Hash::of(imprint.algorithm()?).filter(|h| *h != Hash::Sha1)?;
        let bytes = imprint.only(4)?.0;
        info.take(2)?;
        let time = date(&mut info)?;
        // Accuracy, ordering, nonce, name and extensions decide nothing here.
        while !info.0.is_empty() {
            info.any()?;
        }
        Some(Self {
            cms,
            hash,
            imprint: bytes,
            time,
        })
    }

    /// Whether the token is about `signed` and was signed by the certificate that it names.
    pub fn integrity(&self, signed: &[&[u8]]) -> VerificationStatus {
        let content = self.cms.content.unwrap_or_default();
        if self.hash.parts(signed).as_ref() != self.imprint {
            return Invalid("Timestamp imprint mismatch".into());
        }
        if self.cms.hash.parts(&[content]).as_ref() != self.cms.digest {
            return Invalid("Timestamp signature failed".into());
        }
        match self.cms.verify() {
            Some(true) if self.cms.bound == super::cms::Bound::Matches => Valid,
            Some(true) => Invalid("Unauthorized timestamp authority".into()),
            Some(false) => Invalid("Timestamp signature failed".into()),
            None => Unsupported("Timestamp algorithm".into()),
        }
    }

    /// The path of the authority at `at`.
    pub fn path(
        &self,
        pool: &[&'a [u8]],
        roots: &'a [CertificateDer<'static>],
        at: NaiveDateTime,
    ) -> Result<Vec<&'a [u8]>, Refusal> {
        trust::path(self.cms.signer(), pool, roots, at, Purpose::Stamp)
    }

    pub fn authority(&self) -> Option<String> {
        trust::holder(Cert::parse(self.cms.signer())?.subject)
    }
}

/// What a missing path says about the time.
pub(super) fn refused(why: Refusal) -> VerificationStatus {
    match why {
        // It was never allowed to give times, whoever issued it.
        Refusal::Usage => Invalid("Unauthorized timestamp authority".into()),
        Refusal::Dates | Refusal::Untrusted => {
            Indeterminate("Untrusted timestamp authority".into())
        }
    }
}
