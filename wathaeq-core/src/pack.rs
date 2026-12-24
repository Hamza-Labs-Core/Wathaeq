// SPDX-License-Identifier: MPL-2.0
//! Turns the state of a document into bytes and back, exactly. For copies of unsaved changes that
//! this version of the app and every later one read again, not for files that people keep.

use std::collections::BTreeMap;
use std::sync::Arc;

/// Bytes that are read from the front, and the version of the format they were written in.
pub(crate) struct Reader<'a>(&'a [u8], u32);

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8], version: u32) -> Self {
        Self(bytes, version)
    }

    pub(crate) fn version(&self) -> u32 {
        self.1
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(taken)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) trait Pack: Sized {
    fn pack(&self, out: &mut Vec<u8>);

    /// `None` when the bytes are not what [`Pack::pack`] writes.
    fn unpack(from: &mut Reader<'_>) -> Option<Self>;

    fn pack_all(items: &[Self], out: &mut Vec<u8>) {
        for item in items {
            item.pack(out);
        }
    }

    fn unpack_all(count: usize, from: &mut Reader<'_>) -> Option<Vec<Self>> {
        // Not all the room at once: the count may be wrong.
        let mut items = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            items.push(Self::unpack(from)?);
        }
        Some(items)
    }
}

macro_rules! unpacked {
    ($from:ident) => {
        $crate::pack::Pack::unpack($from)?
    };
    ($from:ident, $since:literal) => {
        if $from.version() < $since {
            Default::default()
        } else {
            $crate::pack::Pack::unpack($from)?
        }
    };
}

/// [`Pack`] for a struct with all its fields, or for an enum with a number for each variant.
/// The fields of a tuple variant are written `0: name`. Leaving something out does not compile.
/// A field that came later is written `name since 2`: older copies lack it, and it is empty then.
macro_rules! packed {
    (struct $name:ty { $($field:ident $(since $since:literal)?),* $(,)? }) => {
        impl $crate::pack::Pack for $name {
            fn pack(&self, out: &mut Vec<u8>) {
                let Self { $($field),* } = self;
                $($crate::pack::Pack::pack($field, out);)*
            }

            fn unpack(from: &mut $crate::pack::Reader<'_>) -> Option<Self> {
                Some(Self { $($field: unpacked!(from $(, $since)?)),* })
            }
        }
    };
    (enum $name:ty { $($number:literal: $variant:ident { $($field:tt: $bound:ident),* }),* $(,)? }) => {
        #[allow(clippy::init_numbered_fields)]
        impl $crate::pack::Pack for $name {
            fn pack(&self, out: &mut Vec<u8>) {
                match self {
                    $(Self::$variant { $($field: $bound),* } => {
                        out.push($number);
                        $($crate::pack::Pack::pack($bound, out);)*
                    })*
                }
            }

            fn unpack(from: &mut $crate::pack::Reader<'_>) -> Option<Self> {
                Some(match <u8 as $crate::pack::Pack>::unpack(from)? {
                    $($number => Self::$variant { $($field: $crate::pack::Pack::unpack(from)?),* },)*
                    _ => return None,
                })
            }
        }
    };
}

macro_rules! numbers {
    ($($number:ty),*) => {$(
        impl Pack for $number {
            fn pack(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }

            fn unpack(from: &mut Reader<'_>) -> Option<Self> {
                let bytes = from.take(size_of::<Self>())?;
                Some(Self::from_le_bytes(bytes.try_into().ok()?))
            }
        }
    )*};
}

numbers!(u16, u32, u64, i32, f32, f64);

impl Pack for u8 {
    fn pack(&self, out: &mut Vec<u8>) {
        out.push(*self);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        from.take(1).map(|byte| byte[0])
    }

    fn pack_all(items: &[Self], out: &mut Vec<u8>) {
        out.extend_from_slice(items);
    }

    fn unpack_all(count: usize, from: &mut Reader<'_>) -> Option<Vec<Self>> {
        from.take(count).map(<[u8]>::to_vec)
    }
}

impl Pack for usize {
    fn pack(&self, out: &mut Vec<u8>) {
        (*self as u64).pack(out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        u64::unpack(from)?.try_into().ok()
    }
}

impl Pack for bool {
    fn pack(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        match u8::unpack(from)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

/// As a `Vec` of the same items is written.
pub(crate) fn pack_slice<T: Pack>(items: &[T], out: &mut Vec<u8>) {
    items.len().pack(out);
    T::pack_all(items, out);
}

impl<T: Pack> Pack for Vec<T> {
    fn pack(&self, out: &mut Vec<u8>) {
        pack_slice(self, out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        let count = usize::unpack(from)?;
        T::unpack_all(count, from)
    }
}

impl Pack for String {
    fn pack(&self, out: &mut Vec<u8>) {
        pack_slice(self.as_bytes(), out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Self::from_utf8(Vec::unpack(from)?).ok()
    }
}

impl<T: Pack> Pack for Option<T> {
    fn pack(&self, out: &mut Vec<u8>) {
        self.is_some().pack(out);
        if let Some(item) = self {
            item.pack(out);
        }
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Some(match bool::unpack(from)? {
            true => Some(T::unpack(from)?),
            false => None,
        })
    }
}

impl<T: Pack, const N: usize> Pack for [T; N] {
    fn pack(&self, out: &mut Vec<u8>) {
        T::pack_all(self, out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        T::unpack_all(N, from)?.try_into().ok()
    }
}

impl<T: Pack> Pack for Arc<T> {
    fn pack(&self, out: &mut Vec<u8>) {
        T::pack(self, out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        T::unpack(from).map(Self::new)
    }
}

impl Pack for Arc<[u8]> {
    fn pack(&self, out: &mut Vec<u8>) {
        pack_slice(self, out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Vec::unpack(from).map(Self::from)
    }
}

impl<A: Pack, B: Pack> Pack for (A, B) {
    fn pack(&self, out: &mut Vec<u8>) {
        self.0.pack(out);
        self.1.pack(out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Some((A::unpack(from)?, B::unpack(from)?))
    }
}

impl<A: Pack, B: Pack, C: Pack> Pack for (A, B, C) {
    fn pack(&self, out: &mut Vec<u8>) {
        self.0.pack(out);
        self.1.pack(out);
        self.2.pack(out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Some((A::unpack(from)?, B::unpack(from)?, C::unpack(from)?))
    }
}

impl<K: Pack + Ord, V: Pack> Pack for BTreeMap<K, V> {
    fn pack(&self, out: &mut Vec<u8>) {
        self.len().pack(out);
        for (key, value) in self {
            key.pack(out);
            value.pack(out);
        }
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        let count = usize::unpack(from)?;
        (0..count)
            .map(|_| Some((K::unpack(from)?, V::unpack(from)?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Shape {
        Nothing,
        Line(f32, Vec<(u8, String)>),
        Named { by: Option<Arc<[u8]>>, at: [f64; 2] },
    }
    packed!(enum Shape {
        0: Nothing {},
        1: Line { 0: width, 1: points },
        2: Named { by: by, at: at },
    });

    #[test]
    fn everything_comes_back_and_a_cut_is_noticed() {
        let all = vec![
            Shape::Nothing,
            Shape::Line(-0.1, vec![(7, "سطر".into()), (0, String::new())]),
            Shape::Named {
                by: Some([1, 2, 3].into()),
                at: [f64::MIN_POSITIVE, 1.0 / 3.0],
            },
        ];
        let mut out = Vec::new();
        all.pack(&mut out);
        let mut from = Reader::new(&out, 1);
        assert_eq!(Vec::<Shape>::unpack(&mut from), Some(all));
        assert!(from.is_empty());
        for end in 0..out.len() {
            assert_eq!(Vec::<Shape>::unpack(&mut Reader::new(&out[..end], 1)), None);
        }
    }

    #[derive(Debug, PartialEq)]
    struct Grown {
        first: u8,
        later: Option<u32>,
        last: u8,
    }
    packed!(struct Grown { first, later since 2, last });

    #[test]
    fn a_field_that_came_later_is_empty_in_older_bytes() {
        let read = |bytes: &[u8], version| Grown::unpack(&mut Reader::new(bytes, version));
        let new = |later| Grown {
            first: 1,
            later,
            last: 9,
        };
        assert_eq!(read(&[1, 9], 1), Some(new(None)));
        assert_eq!(read(&[1, 1, 5, 0, 0, 0, 9], 2), Some(new(Some(5))));
    }
}
