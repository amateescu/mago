use crate::error::AnalysisError;

/// Stops an analysis early. The function is called on any thread, once per statement and during longer loops,
/// so it must be cheap.
#[derive(Clone, Copy)]
pub struct Interrupt<'caller>(Option<&'caller (dyn Fn() -> bool + Sync)>);

impl<'caller> Interrupt<'caller> {
    pub const NEVER: Interrupt<'static> = Interrupt(None);

    #[must_use]
    pub fn when(is_requested: &'caller (dyn Fn() -> bool + Sync)) -> Self {
        Self(Some(is_requested))
    }

    #[inline]
    #[must_use]
    pub fn is_requested(self) -> bool {
        self.0.is_some_and(|is_requested| is_requested())
    }

    /// # Errors
    ///
    /// Returns [`AnalysisError::Interrupted`] if the analysis must stop.
    #[inline]
    pub fn check(self) -> Result<(), AnalysisError> {
        if self.is_requested() { Err(AnalysisError::Interrupted) } else { Ok(()) }
    }
}

impl std::fmt::Debug for Interrupt<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Interrupt").field(&self.0.is_some()).finish()
    }
}
