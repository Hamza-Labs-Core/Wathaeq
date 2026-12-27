// SPDX-License-Identifier: MPL-2.0
//! Locking a saved file with passwords: AES-256 as in ISO 32000-2 (revision 6), which every
//! current PDF reader opens.
//!
//! A [`Protection`] holds what goes into the file, never the passwords. Objects are written one by
//! one with a plain cross-reference table, because packed objects in an encrypted file cannot be
//! checked before they are decrypted, and [`crate::Document`] refuses them.

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::writer::{write_indirect_object, PdfBuilder, PdfVal, RealFormat};
use aes::cipher::{
    block_padding::{NoPadding, Pkcs7},
    Block, BlockDecrypt, BlockDecryptMut, BlockEncrypt, BlockEncryptMut, KeyInit, KeyIvInit,
};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::fmt;
use unicode_bidi::{bidi_class, BidiClass};
use unicode_normalization::UnicodeNormalization;

/// Longer passwords are cut off by readers, so they are refused here.
const MAX_PASSWORD_BYTES: usize = 127;

/// What a reader may let people do who have only the password for opening. Other apps decide for
/// themselves whether they follow this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowed {
    /// Printing.
    pub print: bool,
    /// Copying text and pictures.
    pub copy: bool,
    /// Changing the content and the pages.
    pub change: bool,
    /// Adding comments and filling in forms.
    pub comment: bool,
}

impl Default for Allowed {
    fn default() -> Self {
        Self {
            print: true,
            copy: true,
            change: true,
            comment: true,
        }
    }
}

impl Allowed {
    fn everything(self) -> bool {
        self == Self::default()
    }

    /// `/P`. Reading aloud for people who cannot see the page is always allowed.
    pub(crate) fn bits(self) -> i32 {
        let mut p = !3;
        for (allowed, bits) in [
            (self.print, 4 | 2048),
            (self.change, 8 | 1024),
            (self.copy, 16),
            (self.comment, 32 | 256),
        ] {
            if !allowed {
                p &= !bits;
            }
        }
        p
    }
}

/// True when `/P` keeps nothing back.
pub(crate) fn allows_everything(permissions: Option<i32>) -> bool {
    const ALL: i32 = 4 | 8 | 16 | 32;
    permissions.is_none_or(|p| p & ALL == ALL)
}

/// Why passwords cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordProblem {
    /// Neither password was given.
    Missing,
    /// Something is not allowed, but there is no password to protect that choice.
    LimitsNeedOwner,
    /// Both passwords are the same, so everyone who opens the file could lift the limits.
    Same,
    /// More than 127 bytes.
    TooLong,
    /// A character that cannot be part of a password.
    BadCharacter,
    /// The system gives no random numbers.
    NoRandom,
}

/// The keys of a protected file. Neither password can be read back from it.
#[derive(Clone, PartialEq, Eq)]
pub struct Protection {
    key: [u8; 32],
    user: Vec<u8>,
    user_key: Vec<u8>,
    owner: Vec<u8>,
    owner_key: Vec<u8>,
    perms: Vec<u8>,
    allowed: Allowed,
    asks_to_open: bool,
}

impl fmt::Debug for Protection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Protection")
            .field("allowed", &self.allowed)
            .field("asks_to_open", &self.asks_to_open)
            .finish_non_exhaustive()
    }
}

impl Protection {
    /// `open` is asked for when the file is opened, and `owner` lifts the limits in `allowed`.
    /// Either may be empty, but not both.
    pub fn new(
        open: &str,
        owner: &str,
        allowed: Allowed,
    ) -> std::result::Result<Self, PasswordProblem> {
        let open = prepare(open)?;
        let mut owner = prepare(owner)?;
        if !allowed.everything() {
            if owner.is_empty() {
                return Err(PasswordProblem::LimitsNeedOwner);
            }
            if owner == open {
                return Err(PasswordProblem::Same);
            }
        }
        if open.is_empty() && owner.is_empty() {
            return Err(PasswordProblem::Missing);
        }
        if owner.is_empty() {
            owner.clone_from(&open);
        }
        let no_random = |_| PasswordProblem::NoRandom;
        Self::using_key(random::<32>().map_err(no_random)?, &open, &owner, allowed)
    }

    pub(crate) fn using_key(
        key: [u8; 32],
        open: &[u8],
        owner: &[u8],
        allowed: Allowed,
    ) -> std::result::Result<Self, PasswordProblem> {
        let no_random = |_| PasswordProblem::NoRandom;
        let salts = random::<32>().map_err(no_random)?;
        let tail = random::<4>().map_err(no_random)?;

        let (user, user_key) = entry(open, &salts[..16], &[], &key);
        let (owner, owner_key) = entry(owner, &salts[16..], &user, &key);
        let mut perms = Vec::with_capacity(16);
        perms.extend(allowed.bits().to_le_bytes());
        perms.extend([0xFF; 4]);
        // The metadata is encrypted too.
        perms.extend(b"Tadb");
        perms.extend(tail);
        Ok(Self {
            perms: encrypt_blocks(&key, &perms),
            key,
            user,
            user_key,
            owner,
            owner_key,
            allowed,
            asks_to_open: !open.is_empty(),
        })
    }

    /// Opens with `open`, which may be empty, and nobody has the other password.
    pub(crate) fn with_unknown_owner(open: &str, allowed: Allowed) -> Option<Self> {
        let owner: String = random::<32>()
            .ok()?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self::new(open, &owner, allowed).ok()
    }

    /// What people with only the password for opening may do.
    pub fn allowed(&self) -> Allowed {
        self.allowed
    }

    /// Whether the file asks for a password when it is opened.
    pub fn asks_to_open(&self) -> bool {
        self.asks_to_open
    }

    /// The `/Encrypt` dictionary.
    pub(crate) fn dictionary(&self) -> PdfVal {
        let filter = PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"CryptFilter")),
            (b"CFM".to_vec(), PdfVal::name(b"AESV3")),
            (b"AuthEvent".to_vec(), PdfVal::name(b"DocOpen")),
            (b"Length".to_vec(), PdfVal::Int(32)),
        ]);
        PdfVal::Dict(vec![
            (b"Filter".to_vec(), PdfVal::name(b"Standard")),
            (b"V".to_vec(), PdfVal::Int(5)),
            (b"R".to_vec(), PdfVal::Int(6)),
            (b"Length".to_vec(), PdfVal::Int(256)),
            (
                b"CF".to_vec(),
                PdfVal::Dict(vec![(b"StdCF".to_vec(), filter)]),
            ),
            (b"StmF".to_vec(), PdfVal::name(b"StdCF")),
            (b"StrF".to_vec(), PdfVal::name(b"StdCF")),
            (b"U".to_vec(), PdfVal::Str(self.user.clone())),
            (b"UE".to_vec(), PdfVal::Str(self.user_key.clone())),
            (b"O".to_vec(), PdfVal::Str(self.owner.clone())),
            (b"OE".to_vec(), PdfVal::Str(self.owner_key.clone())),
            (b"P".to_vec(), PdfVal::Int(i64::from(self.allowed.bits()))),
            (b"Perms".to_vec(), PdfVal::Str(self.perms.clone())),
            (b"EncryptMetadata".to_vec(), PdfVal::Bool(true)),
        ])
    }
}

// AESV3 object encryption is identical for the password and public-key handlers.
struct FileCipher<'a>(&'a [u8; 32]);

impl FileCipher<'_> {
    /// Encrypt every string and stream in `val`.
    fn lock(&self, val: &mut PdfVal) -> Result<()> {
        match val {
            PdfVal::Str(bytes) => *bytes = self.encrypt(bytes)?,
            PdfVal::Array(items) => {
                for item in items {
                    self.lock(item)?;
                }
            }
            PdfVal::Dict(entries) => self.lock_entries(entries)?,
            PdfVal::Stream { dict, data } => {
                // The data is not encrypted yet, whatever the file it comes from said.
                drop_crypt_filter(dict);
                self.lock_entries(dict)?;
                *data = self.encrypt(data)?;
            }
            PdfVal::Null
            | PdfVal::Bool(_)
            | PdfVal::Int(_)
            | PdfVal::Real(_)
            | PdfVal::Name(_)
            | PdfVal::Ref(..) => {}
        }
        Ok(())
    }

    fn lock_entries(&self, entries: &mut [(Vec<u8>, PdfVal)]) -> Result<()> {
        // The signature itself always stays readable.
        let signature = entries.iter().any(|(key, _)| key == b"ByteRange");
        for (key, val) in entries {
            if !(signature && key == b"Contents") {
                self.lock(val)?;
            }
        }
        Ok(())
    }

    fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        let iv = random::<16>()?;
        let mut out = Vec::with_capacity(data.len() + 32);
        out.extend(iv);
        out.extend(
            cbc::Encryptor::<aes::Aes256>::new(self.0.into(), &iv.into())
                .encrypt_padded_vec_mut::<Pkcs7>(data),
        );
        Ok(out)
    }
}

packed!(struct Allowed { print, copy, change, comment });
packed!(struct Protection {
    key, user, user_key, owner, owner_key, perms, allowed, asks_to_open,
});

/// Bytes in `/U`, and in `/UE`.
const USER: usize = 48;
const USER_KEY: usize = 32;

impl Protection {
    /// `data` encrypted as in a file. It opens with the password for opening.
    pub(crate) fn seal(&self, data: &[u8]) -> Result<Vec<u8>> {
        Ok([
            self.user.as_slice(),
            &self.user_key,
            &FileCipher(&self.key).encrypt(data)?,
        ]
        .concat())
    }

    /// What [`Protection::seal`] got, or `None` if `password` is another one.
    pub(crate) fn unseal(sealed: &[u8], password: &str) -> Option<Vec<u8>> {
        let password = prepare(password).ok()?;
        let (user, rest) = sealed.split_at_checked(USER)?;
        let (user_key, data) = rest.split_at_checked(USER_KEY)?;
        let (check, salts) = user.split_at(32);
        if hash(&password, &salts[..8], &[]) != check {
            return None;
        }
        let wrap = hash(&password, &salts[8..], &[]);
        let key: [u8; 32] = decrypt_blocks(&wrap, user_key).try_into().ok()?;
        let (iv, data) = data.split_at_checked(16)?;
        cbc::Decryptor::<aes::Aes256>::new_from_slices(&key, iv)
            .ok()?
            .decrypt_padded_vec_mut::<Pkcs7>(data)
            .ok()
    }
}

/// What [`encrypt_blocks`] was given.
fn decrypt_blocks(key: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let cipher = aes::Aes256::new(key.into());
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    for (i, block) in data.as_chunks::<16>().0.iter().enumerate() {
        let mut block = Block::<aes::Aes256>::clone_from_slice(block);
        cipher.decrypt_block(&mut block);
        // Each block but the first was mixed with the encrypted one before it.
        if let Some(before) = i.checked_sub(1) {
            for (b, p) in block.iter_mut().zip(&data[before * 16..]) {
                *b ^= p;
            }
        }
        out.extend_from_slice(&block);
    }
    out
}

fn drop_crypt_filter(dict: &mut Vec<(Vec<u8>, PdfVal)>) {
    let is_crypt = |val: &PdfVal| matches!(val, PdfVal::Name(name) if name == b"Crypt");
    let filter = dict.iter().find(|(key, _)| key == b"Filter");
    match filter.map(|(_, val)| val) {
        Some(val) if is_crypt(val) => {
            dict.retain(|(key, _)| key != b"Filter" && key != b"DecodeParms");
        }
        Some(PdfVal::Array(names)) if names.first().is_some_and(is_crypt) => {
            for (key, val) in dict {
                if let (b"Filter" | b"DecodeParms", PdfVal::Array(items)) = (key.as_slice(), val) {
                    if !items.is_empty() {
                        items.remove(0);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The bytes a password stands for, as SASLprep makes them: the same word gives the same bytes on
/// every keyboard.
pub(crate) fn prepare(password: &str) -> std::result::Result<Vec<u8>, PasswordProblem> {
    let mut out = String::new();
    for c in password
        .chars()
        .filter(|c| {
            !matches!(c, '\u{AD}' | '\u{34F}' | '\u{1806}' | '\u{180B}'..='\u{180D}'
                | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}')
        })
        .map(|c| match c {
            '\u{A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}' => ' ',
            c => c,
        })
        .nfkc()
    {
        // Direction marks cannot be seen or typed again.
        if c.is_control()
            || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
                | '\u{2028}' | '\u{2029}' | '\u{2066}'..='\u{206F}')
        {
            return Err(PasswordProblem::BadCharacter);
        }
        out.push(c);
    }
    if out.len() > MAX_PASSWORD_BYTES {
        return Err(PasswordProblem::TooLong);
    }
    Ok(out.into_bytes())
}

/// Whether some other apps may not take this password: SASLprep lets a password with letters
/// written from right to left have no others, and start and end with one. Such a password still
/// works here and in most apps.
pub fn may_be_refused(password: &str) -> bool {
    let from_right = |c: char| matches!(bidi_class(c), BidiClass::R | BidiClass::AL);
    let Some(word) = prepare(password)
        .ok()
        .and_then(|w| String::from_utf8(w).ok())
    else {
        return false;
    };
    word.chars().any(from_right)
        && (word.chars().any(|c| bidi_class(c) == BidiClass::L)
            || !word.starts_with(from_right)
            || !word.ends_with(from_right))
}

/// `/U` and `/UE`, or `/O` and `/OE` with the `/U` they also depend on.
fn entry(password: &[u8], salts: &[u8], user: &[u8], key: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
    let (check, wrap) = salts.split_at(8);
    let mut out = hash(password, check, user).to_vec();
    out.extend(salts);
    let wrapped = encrypt_blocks(&hash(password, wrap, user), key);
    (out, wrapped)
}

/// Whole blocks chained without a starting value, as the format wants for keys.
fn encrypt_blocks(key: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let cipher = aes::Aes256::new(key.into());
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    for block in data.as_chunks::<16>().0 {
        let mut block = Block::<aes::Aes256>::clone_from_slice(block);
        if let Some(before) = out.last_chunk::<16>() {
            for (byte, b) in block.iter_mut().zip(before) {
                *byte ^= b;
            }
        }
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    out
}

/// Whether this is the password that lifts all limits of a file, by its `/O` and `/U`. Asked in the
/// same way as when a revision 5 or 6 file is opened.
pub(crate) fn is_owner_password(password: &str, revision: i32, owner: &[u8], user: &[u8]) -> bool {
    let (Some(owner), Some(user)) = (owner.get(..USER), user.get(..USER)) else {
        return false;
    };
    let (check, salts) = owner.split_at(32);
    let is = |password: &[u8]| {
        let password = &password[..password.len().min(MAX_PASSWORD_BYTES)];
        let found: [u8; 32] = match revision {
            5 => Sha256::new()
                .chain_update(password)
                .chain_update(&salts[..8])
                .chain_update(user)
                .finalize()
                .into(),
            6 => hash(password, &salts[..8], user),
            _ => return false,
        };
        found == *check
    };
    is(password.as_bytes()) || prepare(password).is_ok_and(|other| is(&other))
}

/// Algorithm 2.B of ISO 32000-2.
fn hash(password: &[u8], salt: &[u8], user: &[u8]) -> [u8; 32] {
    let mut k = Sha256::new()
        .chain_update(password)
        .chain_update(salt)
        .chain_update(user)
        .finalize()
        .to_vec();
    let mut round = 0u32;
    loop {
        let block = [password, &k, user].concat().repeat(64);
        // The length is a multiple of 64, so no padding is needed.
        let e = cbc::Encryptor::<aes::Aes128>::new((&k[..16]).into(), (&k[16..32]).into())
            .encrypt_padded_vec_mut::<NoPadding>(&block);
        // 256 is 1 more than a multiple of 3, so the sum of the bytes tells the rest.
        k = match e[..16].iter().map(|b| u32::from(*b)).sum::<u32>() % 3 {
            0 => Sha256::digest(&e).to_vec(),
            1 => Sha384::digest(&e).to_vec(),
            _ => Sha512::digest(&e).to_vec(),
        };
        round += 1;
        if round >= 64 && u32::from(e.last().copied().unwrap_or(0)) <= round - 32 {
            break;
        }
    }
    // The shortest of the three gives 32 bytes.
    std::array::from_fn(|i| k[i])
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut out = [0; N];
        if getrandom::fill(&mut out).is_ok() {
            return Ok(out);
        }
    }
    Err(Error::EncryptionUnsupported(
        "the system gives no random numbers".into(),
    ))
}

impl PdfBuilder {
    /// Everything reachable from the catalog, encrypted with `protection`.
    pub fn finish_protected(&self, protection: &Protection, limits: Limits) -> Result<Vec<u8>> {
        self.finish_encrypted(&protection.key, protection.dictionary(), limits)
    }

    pub(crate) fn finish_encrypted(
        &self,
        key: &[u8; 32],
        dictionary: PdfVal,
        limits: Limits,
    ) -> Result<Vec<u8>> {
        let (reachable, remap) = self.surviving(limits.clamped())?;
        let mut out = Vec::with_capacity(8192);
        let (major, minor) = self.version().max((1, 7));
        out.extend_from_slice(format!("%PDF-{major}.{minor}\n%").as_bytes());
        out.extend_from_slice(&[0xE2, 0xE3, 0xCF, 0xD3, b'\n']);

        let mut offsets = Vec::with_capacity(reachable.len() + 1);
        for (index, old) in reachable.iter().enumerate() {
            let mut val = self.objects()[old].clone();
            val.remap_refs(&remap);
            if *old == self.catalog_id() && (major, minor) < (2, 0) {
                say_revision_6(&mut val);
            }
            FileCipher(key).lock(&mut val)?;
            offsets.push(out.len());
            write_indirect_object(&mut out, index as u32 + 1, 0, &val, RealFormat::Compact);
        }
        let encrypt = reachable.len() as u32 + 1;
        offsets.push(out.len());
        write_indirect_object(&mut out, encrypt, 0, &dictionary, RealFormat::Compact);

        let table = out.len();
        // The most a compact save writes too.
        if u32::try_from(table).is_err() {
            return Err(Error::BudgetExceeded(
                "the locked file exceeds 4 GiB".into(),
            ));
        }
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f\r\n", offsets.len() + 1).as_bytes(),
        );
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n\r\n").as_bytes());
        }
        let id = PdfVal::Str(random::<16>()?.to_vec());
        let mut trailer = vec![
            (b"Size".to_vec(), PdfVal::Int(offsets.len() as i64 + 1)),
            (b"Root".to_vec(), PdfVal::obj_ref(remap[&self.catalog_id()])),
            (b"Encrypt".to_vec(), PdfVal::obj_ref(encrypt)),
            (b"ID".to_vec(), PdfVal::Array(vec![id.clone(), id])),
        ];
        if let Some(info) = self.info_id().and_then(|id| remap.get(&id)) {
            trailer.push((b"Info".to_vec(), PdfVal::obj_ref(*info)));
        }
        out.extend_from_slice(b"trailer\n");
        crate::writer::write_val(&mut out, &PdfVal::Dict(trailer), RealFormat::Compact);
        out.extend_from_slice(format!("\nstartxref\n{table}\n%%EOF\n").as_bytes());
        Ok(out)
    }
}

/// Older readers look here to learn that the file needs more than its version says.
fn say_revision_6(catalog: &mut PdfVal) {
    let adobe = PdfVal::Dict(vec![
        (b"BaseVersion".to_vec(), PdfVal::name(b"1.7")),
        (b"ExtensionLevel".to_vec(), PdfVal::Int(8)),
    ]);
    let mut all = match catalog.dict_get(b"Extensions") {
        Some(PdfVal::Dict(entries)) => entries.clone(),
        None => Vec::new(),
        // Kept somewhere else: leave it as it is.
        Some(_) => return,
    };
    all.retain(|(key, _)| key != b"ADBE");
    all.push((b"ADBE".to_vec(), adobe));
    catalog.dict_set(b"Extensions", PdfVal::Dict(all));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something to type.
    fn typed(codes: &[u32]) -> String {
        codes.iter().filter_map(|c| char::from_u32(*c)).collect()
    }

    #[test]
    fn a_password_is_the_same_on_every_keyboard() {
        // One letter, or the letter and its mark apart; a wide digit; a space that does not break.
        assert_eq!(
            prepare(&typed(&[0xE9, 0x31, 0x20, 0x61])).unwrap(),
            prepare(&typed(&[0x65, 0x301, 0xFF11, 0xA0, 0x61])).unwrap()
        );
        assert_eq!(
            prepare(&typed(&[0xFEFB])).unwrap(),
            prepare(&typed(&[0x644, 0x627])).unwrap()
        );
        for bad in [0x200F, 0x9] {
            let text = typed(&[0x61, bad, 0x62]);
            assert_eq!(prepare(&text), Err(PasswordProblem::BadCharacter));
        }
        let long = typed(&[0x633; 64]);
        assert_eq!(prepare(&long), Err(PasswordProblem::TooLong));
        assert_eq!(prepare(&typed(&[0x633; 63])).unwrap().len(), 126);
    }

    #[test]
    fn limits_are_written_as_the_format_says() {
        let all = Allowed::default();
        assert_eq!(all.bits(), -4);
        assert!(allows_everything(Some(-4)) && allows_everything(None));
        let read = Allowed {
            print: false,
            copy: false,
            change: false,
            comment: false,
        };
        // Reading aloud (bit 10) stays.
        assert_eq!(read.bits(), !3 & !(4 | 8 | 16 | 32 | 256 | 1024 | 2048));
        assert!(read.bits() & 512 != 0 && !allows_everything(Some(read.bits())));
    }

    #[test]
    fn the_limits_are_sealed_with_the_key() {
        let allowed = Allowed {
            copy: false,
            ..Allowed::default()
        };
        let (none, owner) = (String::new(), typed(&[0x628; 4]));
        let lock = Protection::new(&none, &owner, allowed).unwrap();
        assert!(!lock.asks_to_open() && !format!("{lock:?}").contains("key"));
        let mut block = Block::<aes::Aes256>::clone_from_slice(&lock.perms);
        aes::cipher::BlockDecrypt::decrypt_block(&aes::Aes256::new((&lock.key).into()), &mut block);
        assert_eq!(block[..4], allowed.bits().to_le_bytes());
        assert_eq!(block[4..12], *b"\xFF\xFF\xFF\xFFTadb");
        assert_eq!(
            Protection::new(&none, &none, Allowed::default()).unwrap_err(),
            PasswordProblem::Missing
        );
        assert_eq!(
            Protection::new(&owner, &none, allowed).unwrap_err(),
            PasswordProblem::LimitsNeedOwner
        );
        assert_eq!(
            Protection::new(&owner, &owner, allowed).unwrap_err(),
            PasswordProblem::Same
        );
    }

    #[test]
    fn a_crypt_filter_goes_and_the_others_stay() {
        let mut dict = vec![
            (
                b"Filter".to_vec(),
                PdfVal::Array(vec![PdfVal::name(b"Crypt"), PdfVal::name(b"FlateDecode")]),
            ),
            (
                b"DecodeParms".to_vec(),
                PdfVal::Array(vec![PdfVal::Dict(Vec::new()), PdfVal::Null]),
            ),
        ];
        drop_crypt_filter(&mut dict);
        assert_eq!(dict[0].1, PdfVal::Array(vec![PdfVal::name(b"FlateDecode")]));
        assert_eq!(dict[1].1, PdfVal::Array(vec![PdfVal::Null]));
        let mut dict = vec![(b"Filter".to_vec(), PdfVal::name(b"Crypt"))];
        drop_crypt_filter(&mut dict);
        assert!(dict.is_empty());
    }
}
