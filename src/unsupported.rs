//! Platforms without global hotkeys here. Nothing is ever registered, and no thread is started.

use std::marker::PhantomData;

use key_chord::KeyChord;

use crate::Error;

pub struct Hotkeys<T>(PhantomData<fn(T)>);

#[allow(clippy::unused_self, clippy::missing_const_for_fn, reason = "the same interface as where there are hotkeys")]
impl<T> Hotkeys<T> {
	pub fn new(_on_press: impl FnMut(&T)) -> Self {
		Self(PhantomData)
	}

	pub fn register(&self, _chord: &KeyChord, _value: T, _repeat: bool) -> Result<(), Error> {
		Err(Error::Unsupported)
	}

	pub fn unregister(&self, _chord: &KeyChord) -> bool {
		false
	}

	pub fn clear(&self) {}
}

#[cfg(test)]
mod tests {
	use crate::{Error, Hotkeys, KeyChord};

	#[test]
	fn every_registration_says_it_is_unsupported() {
		let hotkeys = Hotkeys::new(|()| {});
		let chord = KeyChord::new(true, true, false, "H");
		assert!(matches!(hotkeys.register(&chord, ()), Err(Error::Unsupported)));
		assert!(matches!(hotkeys.register_without_repeat(&chord, ()), Err(Error::Unsupported)));
		assert!(!hotkeys.unregister(&chord));
	}
}
