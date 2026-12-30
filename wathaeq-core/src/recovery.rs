// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes, for the next start after a crash.
//!
//! A copy is not a PDF. It holds the files the document is made of as they were opened, and the
//! changes beside them, so there is one also when saving would refuse the document.
//!
//! An update must never cost anyone their unsaved changes. So every version reads the copies of
//! all versions before it, and leaves a copy of a newer one as it is.

use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::image_io::{DecodedImage, ImageColor};
use crate::limits::Limits;
use crate::overlay::{
    BatesConfig, BatesPosition, HeaderFooterConfig, OverlayPlacement, WatermarkConfig,
    WatermarkContent,
};
use crate::pack::{pack_slice, Pack, Reader};
use crate::pages::{
    DocumentPatch, EditSession, OverlayLayer, PageLabelRange, PageLabelStyle, PageLabelsPatch,
    PageOrigin, PageSlot, PdfBox,
};
use crate::properties::Fields;
use crate::protect::{Allowed, Protection};
use crate::redact::{PendingMarks, RedactArea};
use crate::sign_picture::SignPicture;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::Arc;

const HEAD: &[u8] = b"wathaeq-unsaved ";
/// To be raised with every change to what is packed. What is new says since when it is there, in
/// [`packed!`], and a copy made by the version before is added to `tests/data`.
const VERSION: u32 = 9;
/// Since this version the check sum is about the number of the version, too.
const SUMS_VERSION: u32 = 8;

packed!(struct PdfBox { x0, y0, x1, y1 });
packed!(enum PageOrigin {
    0: SourcePage { source_idx: source, page_idx: page },
    1: Blank { width: width, height: height },
    2: Image { image_idx: image, page_width: width, page_height: height, margin: margin },
    3: Replaced { visual_source_idx: source, visual_page_idx: page, annot_source: annots },
});
packed!(struct PageSlot { slot_id, origin, rotation_delta, crop_override, base_page_index });
packed!(enum PageLabelStyle {
    0: Decimal {}, 1: UpperRoman {}, 2: LowerRoman {}, 3: UpperAlpha {}, 4: LowerAlpha {},
    5: ArabicIndic {}, 6: None {},
});
packed!(struct PageLabelRange { start_page, style, prefix, start_num });
packed!(enum PageLabelsPatch {
    0: Unchanged { 0: ranges },
    1: Replace { 0: ranges },
    2: Remove {},
});
packed!(struct HeaderFooterConfig {
    header_left, header_center, header_right, footer_left, footer_center, footer_right, rtl,
    font_size, color, margin_x, margin_y, pages, start_page_num, filename, date_ymd,
    shrink_to_avoid_overlap, font_bytes,
});
packed!(enum OverlayPlacement { 0: Above {}, 1: Behind {} });
packed!(enum WatermarkContent {
    0: Text { text: text, font_size: size, color: color },
    1: Image { bytes: bytes },
    2: PdfPage { bytes: bytes, page_index: page },
    3: Svg { bytes: bytes },
    4: Background { color: color },
});
packed!(struct WatermarkConfig {
    content, angle_deg, opacity, scale, tile, placement, pages, show_on_screen, show_on_print,
    font_bytes, offset_x since 4, offset_y since 4,
});
packed!(enum BatesPosition {
    0: TopLeft {}, 1: TopCenter {}, 2: TopRight {}, 3: BottomLeft {}, 4: BottomCenter {},
    5: BottomRight {},
});
packed!(struct BatesConfig {
    prefix, suffix, start_number, digits, position, font_size, color, margin, pages, font_bytes,
});
packed!(enum OverlayLayer {
    0: HeaderFooter { 0: config },
    1: Watermark { 0: config },
    2: Bates { 0: config },
});
packed!(struct Fields { title, author, subject, keywords });
packed!(struct DocumentPatch {
    pages, page_labels, overlays, overlay_slot_targets, added_bookmarks,
    bookmarks since 2, structural_edit, marks, links since 4, properties since 5,
});
packed!(enum ImageColor { 0: Gray {}, 1: Rgb {}, 2: Cmyk {} });
packed!(struct DecodedImage { width, height, color, pixels, alpha, raw_jpeg });
packed!(enum SignPicture {
    0: Drawn { strokes: strokes, width: width, ink: ink },
    1: Typed { text: text, font: font, ink: ink },
    2: Image { file: file, image: image, turn: turn },
});

packed!(struct Rect { x, y, w, h });
packed!(struct RedactArea { page, rect });
packed!(struct PendingMarks { areas, steps, lost, looked, divided, unchecked });

/// Files from this size on are not copied before they are written.
const LARGE: usize = 64 * 1024;

/// A copy of unsaved changes, ready to be written. It borrows the files of its document, which
/// can be large.
pub struct RecoveryCopy<'a>(Vec<Cow<'a, [u8]>>);

impl RecoveryCopy<'_> {
    /// Write all of it.
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        self.0.iter().try_for_each(|part| out.write_all(part))
    }
}

/// What is packed, with large files apart.
#[derive(Default)]
struct Plain<'a> {
    parts: Vec<Cow<'a, [u8]>>,
    last: Vec<u8>,
}

impl<'a> Plain<'a> {
    fn file(&mut self, bytes: &'a [u8]) {
        if bytes.len() < LARGE {
            pack_slice(bytes, &mut self.last);
            return;
        }
        bytes.len().pack(&mut self.last);
        self.parts.push(Cow::Owned(std::mem::take(&mut self.last)));
        self.parts.push(Cow::Borrowed(bytes));
    }

    fn done(mut self) -> Vec<Cow<'a, [u8]>> {
        self.parts.push(Cow::Owned(self.last));
        self.parts
    }
}

/// The beginning of what the check sum of a copy of this version is about.
fn sum_of(version: u32) -> Sha256 {
    let mut sum = Sha256::new();
    if version >= SUMS_VERSION {
        sum.update(version.to_le_bytes());
    }
    sum
}

/// The number goes up by one at a time. One that is far off is damaged, and no update would help.
fn is_newer(version: u32) -> bool {
    (VERSION + 1..=VERSION + 100).contains(&version)
}

impl EditSession {
    /// The document as it is now, without the steps to undo. Cheap enough to make while someone
    /// works, and then packed on another thread.
    pub fn snapshot(&self) -> Self {
        let mut copy = self.with_marks(Arc::clone(&self.current.marks));
        copy.protection.clone_from(&self.protection);
        copy
    }

    /// Marks that a copy of unsaved changes made of this session is to hold. They are not part of
    /// the document: nothing is blacked out, and saving leaves them out.
    pub fn set_pending_marks(&mut self, marks: PendingMarks) {
        self.to_black_out = marks.fitting(self.page_count());
    }

    /// The marks that came with a copy. They are not kept here any longer.
    pub fn take_pending_marks(&mut self) -> PendingMarks {
        std::mem::take(&mut self.to_black_out)
    }

    /// [`EditSession::recovery_copy`] in one piece.
    pub fn recovery_bytes(&self, lock: Option<&Protection>) -> Result<Vec<u8>> {
        Ok(self.recovery_copy(lock)?.0.concat())
    }

    /// A copy kept in case the app stops. Whatever the document is, it is in there;
    /// saving is not tried. It is locked whenever the document is: with `lock`, which comes from
    /// [`EditSession::lock_of`], or with the passwords chosen for the saved file. An error means
    /// that a password is missing, and that no copy may be kept without it.
    pub fn recovery_copy(&self, lock: Option<&Protection>) -> Result<RecoveryCopy<'_>> {
        let refused = |why: &str| Error::EncryptionUnsupported(why.into());
        let lock = if is_locked(&self.sources[0]) {
            Some(lock.ok_or_else(|| refused("no copy without the password of the file"))?)
        } else {
            self.protection()
        };

        let mut plain = Plain::default();
        // A file whose pages were taken out again is not needed, but the others are counted.
        let mut needed = self.active_source_indices();
        needed.extend(self.current.marks.sources());
        self.sources.len().pack(&mut plain.last);
        for (i, doc) in self.sources.iter().enumerate() {
            let needed = needed.contains(&i);
            needed.pack(&mut plain.last);
            if i == 0 {
                plain.file(&self.base_bytes);
            } else if needed {
                let bytes: &[u8] = doc.raw_pdf().data().as_ref();
                if is_locked(doc)
                    && Document::open(bytes.to_vec(), raised(self.limits, bytes)).is_err()
                {
                    // Its password is not known here, and could not be kept.
                    return Err(refused("pages of another locked file are in this one"));
                }
                plain.file(bytes);
            }
        }
        let shown = |i: usize| {
            let mut pages = self.current.pages.iter();
            pages.any(|p| matches!(p.origin, PageOrigin::Image { image_idx, .. } if image_idx == i))
        };
        let last = &mut plain.last;
        self.images.len().pack(last);
        for (i, image) in self.images.iter().enumerate() {
            shown(i).then(|| Arc::clone(image)).pack(last);
        }
        self.current.pack(last);
        self.next_slot_id.pack(last);
        self.next_mark_id.pack(last);
        self.repaired.pack(last);
        self.protection.pack(last);
        self.to_black_out.pack(last);
        // Only places were marked. The document is as the file is, and comes back so.
        let untouched = self.revision == 0 && !self.is_dirty();
        untouched.pack(last);
        tracing::debug!(
            marks = self.to_black_out.areas.len(),
            untouched,
            "packed unsaved changes"
        );

        let mut parts = vec![Cow::Owned(vec![u8::from(lock.is_some())])];
        match lock {
            Some(lock) => parts.push(Cow::Owned(lock.seal(&plain.done().concat())?)),
            None => parts.extend(plain.done()),
        }
        let mut sum = sum_of(VERSION);
        parts.iter().for_each(|part| sum.update(part));
        let mut head = HEAD.to_vec();
        VERSION.pack(&mut head);
        head.extend(sum.finalize());
        parts.insert(0, Cow::Owned(head));
        Ok(RecoveryCopy(parts))
    }

    /// Whether a newer version of the app made this copy, of which the beginning is enough. Such
    /// a copy is for that version, and has to stay as it is.
    pub fn is_newer_recovery(copy: &[u8]) -> bool {
        let version = copy.strip_prefix(HEAD).and_then(|rest| rest.first_chunk());
        version.is_some_and(|v| is_newer(u32::from_le_bytes(*v)))
    }

    /// The document of [`EditSession::recovery_bytes`], with changes that are not saved, or with
    /// nothing but marks for [`EditSession::take_pending_marks`]. Copies of older versions are
    /// read too. [`Error::PasswordRequired`] when it needs another
    /// `password`, and [`Error::NewerVersion`] when only a newer version can read it.
    pub fn from_recovery(copy: &[u8], password: Option<&str>, limits: Limits) -> Result<Self> {
        let broken = || Error::InvalidPdf("this copy of unsaved changes is damaged".into());
        let rest = copy.strip_prefix(HEAD).ok_or_else(broken)?;
        let (version, rest) = rest.split_at_checked(4).ok_or_else(broken)?;
        let version = version.try_into().map_or(0, u32::from_le_bytes);
        if is_newer(version) {
            return Err(Error::NewerVersion);
        }
        if !(1..=VERSION).contains(&version) {
            return Err(broken());
        }
        let (sum, body) = rest.split_at_checked(32).ok_or_else(broken)?;
        if sum_of(version).chain_update(body).finalize().as_slice() != sum {
            return Err(broken());
        }
        let plain = match body.split_first() {
            Some((0, plain)) => Cow::Borrowed(plain),
            Some((1, sealed)) => {
                let plain = Protection::unseal(sealed, password.unwrap_or_default());
                Cow::Owned(plain.ok_or(Error::PasswordRequired)?)
            }
            _ => return Err(broken()),
        };
        Self::unpack_session(&mut Reader::new(&plain, version), password, limits)?
            .ok_or_else(broken)
    }

    fn unpack_session(
        from: &mut Reader<'_>,
        password: Option<&str>,
        limits: Limits,
    ) -> Result<Option<Self>> {
        // Leave with `None` when something is missing.
        macro_rules! next {
            ($value:expr) => {
                match $value {
                    Some(value) => value,
                    None => return Ok(None),
                }
            };
        }
        let mut session: Option<Self> = None;
        let mut missing = Vec::new();
        for i in 0..next!(usize::unpack(from)) {
            let needed = next!(bool::unpack(from));
            match &mut session {
                None => {
                    let bytes: Vec<u8> = next!(Pack::unpack(from));
                    let limits = raised(limits, &bytes);
                    let doc = match Document::open(bytes.clone(), limits) {
                        Err(Error::PasswordRequired) => {
                            Document::open_with(bytes.clone(), password, limits)?
                        }
                        opened => opened?,
                    };
                    session = Some(Self::try_from_document(Arc::new(doc), bytes)?);
                }
                Some(session) if needed => {
                    let bytes: Vec<u8> = next!(Pack::unpack(from));
                    let limits = raised(limits, &bytes);
                    session
                        .sources
                        .push(Arc::new(Document::open(bytes, limits)?));
                }
                Some(session) => {
                    // Only its place counts.
                    missing.push(i);
                    let base = Arc::clone(&session.sources[0]);
                    session.sources.push(base);
                }
            }
        }
        let mut session = next!(session);
        let images: Vec<Option<Arc<DecodedImage>>> = next!(Pack::unpack(from));
        session.current = next!(Pack::unpack(from));
        session.next_slot_id = next!(Pack::unpack(from));
        session.next_mark_id = next!(Pack::unpack(from));
        session.repaired = next!(Pack::unpack(from));
        session.protection = next!(Pack::unpack(from));
        let mut untouched = false;
        if from.version() >= 8 {
            session.to_black_out = next!(Pack::unpack(from));
            untouched = next!(bool::unpack(from));
        }
        if !from.is_empty() {
            return Ok(None);
        }
        // Everything the changes speak of must be there.
        let has = |source: usize, page: usize| {
            !missing.contains(&source)
                && session
                    .sources
                    .get(source)
                    .is_some_and(|d| page < d.page_count())
        };
        let whole = session.current.pages.iter().all(|slot| match slot.origin {
            PageOrigin::SourcePage {
                source_idx,
                page_idx,
            } => has(source_idx, page_idx),
            PageOrigin::Blank { .. } => true,
            PageOrigin::Image { image_idx, .. } => {
                images.get(image_idx).is_some_and(Option::is_some)
            }
            PageOrigin::Replaced {
                visual_source_idx,
                visual_page_idx,
                annot_source,
            } => {
                has(visual_source_idx, visual_page_idx)
                    && annot_source.is_none_or(|(source, page)| has(source, page))
            }
        }) && session
            .current
            .marks
            .sources()
            .into_iter()
            .all(|source| has(source, 0));
        if !whole || !session.to_black_out.fits(session.current.pages.len()) {
            return Ok(None);
        }
        let none = Arc::new(DecodedImage {
            width: 1,
            height: 1,
            color: ImageColor::Gray,
            pixels: vec![255],
            alpha: None,
            raw_jpeg: None,
        });
        let images = images
            .into_iter()
            .map(|i| i.unwrap_or_else(|| Arc::clone(&none)));
        session.images = images.collect();
        if untouched {
            return Ok(Some(session));
        }
        session.revision = 1;
        session.next_revision = 2;
        // Never saved by the person, whatever they undo.
        session.saved_revision = u64::MAX;
        Ok(Some(session))
    }

    /// A lock like the one of `doc`: it opens with `password`, which opened `doc`, and allows no
    /// more. Nobody has the password that lifts its limits. `None` if `doc` has no lock.
    pub fn lock_of(doc: &Document, password: &str) -> Option<Protection> {
        let encryption = &doc.security_report().encryption;
        if !encryption.encrypted {
            return None;
        }
        let has = |bits: i32| encryption.binding().is_none_or(|p| p & bits == bits);
        let allowed = Allowed {
            print: has(4 | 2048),
            copy: has(16),
            change: has(8 | 1024),
            comment: has(32 | 256),
        };
        Protection::with_unknown_owner(password, allowed)
    }
}

/// A file that was made larger here, or came with other limits, opens again.
fn raised(limits: Limits, bytes: &[u8]) -> Limits {
    Limits {
        max_input_bytes: limits.max_input_bytes.max(bytes.len()),
        ..limits
    }
}

fn is_locked(doc: &Document) -> bool {
    doc.security_report().encryption.encrypted
}
