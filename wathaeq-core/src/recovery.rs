// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes, for the next start after a crash.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::overlay::WatermarkContent;
use crate::pages::{EditSession, OverlayLayer};
use crate::protect::{Allowed, Protection};
use crate::writer::{SaveMode, SaveOptions};
use std::sync::Arc;

impl EditSession {
    /// The document as it is now, without the steps to undo. Cheap enough to make while someone
    /// works, and then written on another thread.
    pub fn snapshot(&self) -> Self {
        let mut copy = self.with_marks(Arc::clone(&self.current.marks));
        copy.protection.clone_from(&self.protection);
        copy
    }

    /// What is open here was never saved by the person, as after a crash.
    pub fn mark_unsaved(&mut self) {
        self.saved_revision = u64::MAX;
    }

    /// The bytes of a copy kept in case the app stops. It is locked whenever the document is:
    /// with `lock`, which comes from [`EditSession::lock_of`], or with the passwords chosen for
    /// the saved file. An error means that no copy may be kept.
    pub fn recovery_bytes(&self, lock: Option<&Protection>) -> Result<Vec<u8>> {
        let base_locked = is_locked(&self.sources[0]);
        if !base_locked || self.protection().is_some() {
            let mode = if base_locked {
                SaveMode::Compact
            } else {
                SaveMode::Incremental
            };
            // Refuses to write anything that was locked without a password for opening.
            return self.save_bytes(mode);
        }
        let refused = |why: &str| Error::EncryptionUnsupported(why.into());
        let lock = lock.ok_or_else(|| refused("no copy without the password of the file"))?;
        if self.others_locked()? {
            // One password cannot stand for the other.
            return Err(refused("pages of another locked file are in this one"));
        }
        let options = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt: true,
        };
        self.save_locked(options, Some(lock))
    }

    /// Whether pages or watermarks here come from a locked file other than the first one.
    fn others_locked(&self) -> Result<bool> {
        let mut sources = self.active_source_indices().into_iter();
        if sources.any(|idx| idx != 0 && is_locked(&self.sources[idx])) {
            return Ok(true);
        }
        for layer in self.overlays() {
            if let OverlayLayer::Watermark(mark) = layer {
                if let WatermarkContent::PdfPage { bytes, .. } = &mark.content {
                    if is_locked(&Document::open(bytes.clone(), self.limits)?) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// A lock like the one of `doc`: it opens with `password`, which opened `doc`, and allows no
    /// more. Nobody has the password that lifts its limits. `None` if `doc` has no lock.
    pub fn lock_of(doc: &Document, password: &str) -> Option<Protection> {
        let encryption = &doc.security_report().encryption;
        if !encryption.encrypted {
            return None;
        }
        let has = |bits: i32| encryption.permissions.is_none_or(|p| p & bits == bits);
        let allowed = Allowed {
            print: has(4 | 2048),
            copy: has(16),
            change: has(8 | 1024),
            comment: has(32 | 256),
        };
        Protection::with_unknown_owner(password, allowed)
    }
}

fn is_locked(doc: &Document) -> bool {
    doc.security_report().encryption.encrypted
}
