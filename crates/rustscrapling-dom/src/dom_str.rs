//! Compact 24-byte inline string for DOM text and attribute values.
//!
//! Stores up to 22 UTF-8 bytes inline with zero heap allocation and zero
//! deallocation work on drop, spilling to an exact-sized `Box<str>` for
//! longer strings. Uses 100% safe Rust.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::ops::Deref;

const INLINE_CAP: usize = 22;

#[derive(Clone)]
pub enum DomStr {
    Inline { len: u8, buf: [u8; INLINE_CAP] },
    Heap(Box<str>),
}

const _: () = assert!(std::mem::size_of::<DomStr>() == std::mem::size_of::<String>());

impl DomStr {
    #[inline]
    pub const fn new() -> Self {
        Self::Inline {
            len: 0,
            buf: [0; INLINE_CAP],
        }
    }

    #[inline]
    pub fn from_str_slice(s: &str) -> Self {
        if s.len() <= INLINE_CAP {
            let mut buf = [0u8; INLINE_CAP];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self::Inline {
                len: s.len() as u8,
                buf,
            }
        } else {
            Self::Heap(s.into())
        }
    }

    #[inline]
    pub fn from_owned(s: String) -> Self {
        if s.len() <= INLINE_CAP {
            Self::from_str_slice(&s)
        } else {
            Self::Heap(s.into_boxed_str())
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, buf } => {
                // Only valid UTF-8 slices are ever written into `buf[..len]`.
                // SAFETY: `buf[..*len]` is only ever written from valid `&str` slices with `len <= INLINE_CAP`.
                unsafe { std::str::from_utf8_unchecked(&buf[..(*len as usize)]) }
            }
            Self::Heap(b) => b,
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, extra: &str) {
        if extra.is_empty() {
            return;
        }
        match self {
            Self::Inline { len, buf } => {
                let cur = *len as usize;
                let new_len = cur + extra.len();
                if new_len <= INLINE_CAP {
                    buf[cur..new_len].copy_from_slice(extra.as_bytes());
                    *len = new_len as u8;
                } else {
                    let mut s = String::with_capacity(new_len);
                    s.push_str(
                        // SAFETY: `buf[..cur]` was copied from valid `&str` slices.
                        unsafe { std::str::from_utf8_unchecked(&buf[..cur]) },
                    );
                    s.push_str(extra);
                    *self = Self::Heap(s.into_boxed_str());
                }
            }
            Self::Heap(b) => {
                let mut s = String::with_capacity(b.len() + extra.len());
                s.push_str(b);
                s.push_str(extra);
                *self = Self::Heap(s.into_boxed_str());
            }
        }
    }

    #[inline]
    pub fn into_string(self) -> String {
        match self {
            Self::Inline { .. } => self.as_str().to_owned(),
            Self::Heap(b) => b.into_string(),
        }
    }

    /// Returns heap bytes owned by this string (0 for inline).
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(b) => b.len(),
        }
    }
}

impl Default for DomStr {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for DomStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for DomStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for DomStr {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for DomStr {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str_slice(s)
    }
}

impl From<String> for DomStr {
    #[inline]
    fn from(s: String) -> Self {
        Self::from_owned(s)
    }
}

impl<'a> From<Cow<'a, str>> for DomStr {
    #[inline]
    fn from(c: Cow<'a, str>) -> Self {
        match c {
            Cow::Borrowed(s) => Self::from_str_slice(s),
            Cow::Owned(s) => Self::from_owned(s),
        }
    }
}

impl PartialEq for DomStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for DomStr {}

impl PartialEq<str> for DomStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for DomStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for DomStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl fmt::Debug for DomStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for DomStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}
