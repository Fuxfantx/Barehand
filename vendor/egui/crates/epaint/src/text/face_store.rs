use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use nohash_hasher::IntMap;

use crate::text::{Blob, FontData, FontTweak, TextOptions, font_face::FontFace};

/// Unique ID for looking up a single font face/file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FontFaceKey(u64);

impl FontFaceKey {
    pub const INVALID: Self = Self(0);

    fn new() -> Self {
        static KEY_COUNTER: AtomicUsize = AtomicUsize::new(1);
        Self(crate::util::hash(
            KEY_COUNTER.fetch_add(1, Ordering::Relaxed),
        ))
    }
}

// Safe, because we hash the value in the constructor.
impl nohash_hasher::IsEnabled for FontFaceKey {}

// ----------------------------------------------------------------------------

/// A configured font face that has been registered but not parsed yet.
///
/// Families list every fallback face up front, but most of those faces are never asked for: the
/// primary face covers the interface text, and the CJK/emoji faces are large files whose table
/// data should only be read when a character actually falls through to them. Installing the
/// entry is cheap (it only clones the shared file blob); parsing happens on first use.
struct PendingFace {
    name: String,
    font: Blob,
    index: u32,
    tweak: FontTweak,
}

/// Error from parsing a pending face, formatted like the old eager-install failure.
#[derive(Debug)]
pub(crate) struct ParseFaceError(String);

impl core::fmt::Display for ParseFaceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for ParseFaceError {}

// ----------------------------------------------------------------------------

/// Every parsed [`FontFace`], by key and by name.
///
/// This is the one place fonts get parsed, whether they are configured up front
/// or discovered later by a font provider. Configured faces are parsed lazily: see
/// [`PendingFace`]. A face installed by a provider is parsed immediately, because the provider
/// needs to know whether it really has the requested glyph.
pub(crate) struct FaceStore {
    options: TextOptions,
    by_key: IntMap<FontFaceKey, FontFace>,
    by_name: ahash::HashMap<String, FontFaceKey>,
    pending: IntMap<FontFaceKey, PendingFace>,
}

impl FaceStore {
    pub fn new(options: TextOptions) -> Self {
        Self {
            options,
            by_key: Default::default(),
            by_name: Default::default(),
            pending: Default::default(),
        }
    }

    /// Apply new [`TextOptions`] (hinting, sub-pixel binning) to every face,
    /// and to faces installed later (including pending ones).
    pub fn set_options(&mut self, options: TextOptions) {
        self.options = options;
        #[expect(clippy::iter_over_hash_type, reason = "Order does not matter here")]
        for face in self.by_key.values_mut() {
            face.set_options(options);
        }
    }

    /// Parse a pending face now.
    ///
    /// Returns `Ok(())` when the key is already parsed or not installed at all.
    fn parse_pending(&mut self, key: FontFaceKey) -> Result<(), ParseFaceError> {
        let Some(pending) = self.pending.remove(&key) else {
            return Ok(());
        };
        match FontFace::new(
            self.options,
            pending.name.clone(),
            pending.font,
            pending.index,
            pending.tweak,
        ) {
            Ok(face) => {
                self.by_key.insert(key, face);
                Ok(())
            }
            Err(err) => {
                // The name must be free again, so a later font with the same name can be tried.
                self.by_name.remove(&pending.name);
                Err(ParseFaceError(alloc::format!(
                    "Error parsing {:?} TTF/OTF font file: {err}",
                    pending.name
                )))
            }
        }
    }

    /// Register a configured font without parsing it.
    ///
    /// The face is parsed on first use, so a fallback family that is never reached costs only
    /// one entry here (and a clone of the shared blob).
    pub fn install(
        &mut self,
        name: &str,
        font_data: &FontData,
    ) -> Result<FontFaceKey, Box<dyn core::error::Error>> {
        if let Some(key) = self.by_name.get(name) {
            return Ok(*key);
        }
        let key = FontFaceKey::new();
        self.pending.insert(
            key,
            PendingFace {
                name: name.to_owned(),
                font: Arc::clone(&font_data.font),
                index: font_data.index,
                tweak: font_data.tweak.clone(),
            },
        );
        self.by_name.insert(name.to_owned(), key);
        Ok(key)
    }

    /// Parse a font and add it immediately, unless a font with the same name is already installed.
    ///
    /// Font providers need this: they report success only if the face actually parses and has the
    /// requested glyph.
    pub fn install_now(
        &mut self,
        name: &str,
        font_data: &FontData,
    ) -> Result<FontFaceKey, Box<dyn core::error::Error>> {
        let key = self.install(name, font_data)?;
        self.prepare(key)
            .map_err(|err| -> Box<dyn core::error::Error> { Box::new(err) })?;
        Ok(key)
    }

    /// Parse a pending face now, returning the parse failure (if any) to the caller.
    pub fn prepare(&mut self, key: FontFaceKey) -> Result<(), ParseFaceError> {
        self.parse_pending(key)
    }

    /// The display name of a face, including one that has not been parsed yet.
    #[inline]
    pub fn name(&self, key: FontFaceKey) -> Option<&str> {
        self.by_key
            .get(&key)
            .map(FontFace::name)
            .or_else(|| self.pending.get(&key).map(|pending| pending.name.as_str()))
    }

    #[inline]
    pub fn get(&self, key: FontFaceKey) -> Option<&FontFace> {
        self.by_key.get(&key)
    }

    /// Get a parsed face, parsing it first if it is still pending.
    #[inline]
    pub fn get_mut(&mut self, key: FontFaceKey) -> Option<&mut FontFace> {
        if self.pending.contains_key(&key)
            && let Err(err) = self.parse_pending(key)
        {
            log::warn!("{err}");
        }
        self.by_key.get_mut(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::FontData;

    fn invalid_face() -> FontData {
        // Empty bytes are not a font, so parsing is guaranteed to fail.
        FontData::from_owned(Vec::new())
    }

    #[test]
    fn configured_faces_are_parsed_only_when_prepared() {
        let mut store = FaceStore::new(TextOptions::default());
        let key = store.install("fallback", &invalid_face()).unwrap();

        // Installing a configured face must not touch its bytes.
        assert!(store.get(key).is_none(), "install parsed the face eagerly");
        assert_eq!(store.name(key), Some("fallback"));
        assert!(store.pending.contains_key(&key));

        let error = store.prepare(key).unwrap_err().to_string();
        assert!(error.contains("Error parsing"), "{error}");
        assert!(store.get(key).is_none());
        // A failed face frees its name, so a later install can retry.
        assert!(!store.by_name.contains_key("fallback"));
    }

    #[test]
    fn provider_installs_still_parse_eagerly() {
        let mut store = FaceStore::new(TextOptions::default());
        assert!(store.install_now("provider", &invalid_face()).is_err());
        assert!(store.by_name.is_empty());
        assert!(store.pending.is_empty());
    }
}
