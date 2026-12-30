// SPDX-License-Identifier: MPL-2.0
//! RFC 3161 tokens. A token proves a time only after its imprint, its signature and the
//! authority behind it have all been checked.
use super::cms::{
    general_name, generalized_time, shortest, Hash, ParseError, Reader, SignedData, STAMP,
};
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

/// What a token says.
struct Info<'a> {
    hash: Hash,
    imprint: &'a [u8],
    time: NaiveDateTime,
}

/// Accuracy: seconds, then thousandths and millionths from 1 to 999, each only if it is needed.
fn accuracy(mut value: Reader<'_>) -> Option<()> {
    if value.peek() == Some(2) && value.integer()?[0] > 127 {
        return None;
    }
    for tag in [128, 129] {
        if let Some(Reader(part)) = value.maybe(tag)? {
            let number = match *part {
                [low] if low < 128 => u16::from(low),
                [high, low] if high < 128 && shortest(part) => u16::from_be_bytes([high, low]),
                _ => return None,
            };
            if !(1..=999).contains(&number) {
                return None;
            }
        }
    }
    value.done()
}

impl<'a> Token<'a> {
    /// What is damaged is `Invalid`. `Unsupported` is what is in order and not known here.
    pub fn parse(raw: &'a [u8]) -> Result<Self, VerificationStatus> {
        let damaged = || Invalid("Unreadable timestamp".into());
        let unknown = || Unsupported("Timestamp algorithm".into());
        match SignedData::parse(raw, STAMP) {
            Ok(cms) => {
                let info = Self::read(cms.content).ok_or_else(damaged)?;
                let Info {
                    hash,
                    imprint,
                    time,
                } = info.ok_or_else(unknown)?;
                Ok(Self {
                    cms,
                    hash,
                    imprint,
                    time,
                })
            }
            Err(ParseError::Malformed) => Err(damaged()),
            Err(ParseError::Unsupported(content)) => {
                // Damage inside is damage, whatever the envelope is.
                Self::read(content).ok_or_else(damaged)?;
                Err(unknown())
            }
        }
    }

    /// `None` if it is malformed, and `Some(None)` if it is only not supported.
    fn read(content: Option<&'a [u8]>) -> Option<Option<Info<'a>>> {
        let mut info = Reader(content?).only(48)?;
        let mut known = info.integer()? == [1];
        info.take(6)?;
        let mut imprint = info.take(48)?;
        let hash = Hash::of(imprint.algorithm()?).filter(|h| *h != Hash::Sha1);
        let bytes = imprint.only(4)?.0;
        if hash.is_some_and(|h| bytes.len() != h.parts(&[]).as_ref().len()) {
            return None;
        }
        info.integer()?;
        let time = generalized_time(&mut info)?;
        // Accuracy, ordering, nonce, name and extensions decide nothing here, but they come in
        // this order and nothing else does.
        if let Some(value) = info.maybe(48)? {
            accuracy(value)?;
        }
        info.default_false_bool(1)?;
        if info.peek() == Some(2) {
            info.integer()?;
        }
        if let Some(mut name) = info.maybe(160)? {
            general_name(&mut name)?;
            name.done()?;
        }
        if let Some(list) = info.maybe(161)? {
            trust::extensions(list, |_, critical, _| {
                known &= !critical;
                Some(())
            })?;
        }
        info.done()?;
        Some(hash.filter(|_| known).map(|hash| Info {
            hash,
            imprint: bytes,
            time,
        }))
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
