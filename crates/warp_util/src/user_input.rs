use std::fmt::{self, Debug};
use std::ops::{Deref, DerefMut};

/// Wrapper type for values which may contain user input.
///
/// Use this to prevent logging user input in production builds. Non-sensitive input can be shown
/// in local development builds.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct UserInput<T> {
    value: T,
    sensitive: bool,
}

impl<T> UserInput<T> {
    pub fn new<U: Into<T>>(value: U) -> Self {
        Self::new_with_sensitivity(value, false)
    }

    pub fn new_with_sensitivity<U: Into<T>>(value: U, sensitive: bool) -> Self {
        Self {
            value: value.into(),
            sensitive,
        }
    }

    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Deref for UserInput<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for UserInput<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T: Debug> Debug for UserInput<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if cfg!(debug_assertions) && !self.sensitive {
            f.debug_tuple("UserInput").field(&self.value).finish()
        } else {
            f.debug_struct("UserInput").finish_non_exhaustive()
        }
    }
}

#[cfg(test)]
#[path = "user_input_tests.rs"]
mod tests;
