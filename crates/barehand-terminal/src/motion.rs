//! The two motion values the terminal dock needs.

/// A duration in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct Dur(f32);

impl Dur {
    /// From seconds.
    #[must_use]
    pub const fn secs(seconds: f32) -> Self {
        Self(seconds)
    }

    /// From milliseconds.
    #[must_use]
    pub const fn ms(milliseconds: f32) -> Self {
        Self(milliseconds / 1000.0)
    }

    /// As seconds.
    #[must_use]
    pub const fn as_secs(self) -> f32 {
        self.0
    }

    /// Zero.
    pub const ZERO: Dur = Dur::secs(0.0);
    /// The dock's entry fade.
    pub const RISE_IN: Dur = Dur::secs(0.18);
    /// How long the copy feedback stays visible.
    pub const COPIED_HOLD: Dur = Dur::ms(1600.0);
}

/// Whether animation is allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reduced {
    /// Animate normally.
    #[default]
    No,
    /// No interpolation.
    Yes,
}

impl Reduced {
    /// Whether anything should be interpolated.
    #[must_use]
    pub fn animates(self) -> bool {
        matches!(self, Reduced::No)
    }

    /// The real duration, or zero under reduced motion.
    #[must_use]
    pub fn duration(self, full: Dur) -> Dur {
        match self {
            Reduced::No => full,
            Reduced::Yes => Dur::ZERO,
        }
    }

    /// Whether a scroll may be smooth.
    #[must_use]
    pub fn scroll_smooth(self) -> bool {
        self.animates()
    }
}
