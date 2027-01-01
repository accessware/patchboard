//! Registers keyboard shortcuts system-wide, so they work whichever program has focus.
//!
//! Each hotkey is a [`KeyChord`] with a value of your choosing. When it's pressed, the callback
//! gets the value:
//!
//! ```no_run
//! use std::sync::mpsc;
//!
//! use patchboard::{Error, Hotkeys, KeyChord};
//!
//! #[derive(Clone, Copy, Debug)]
//! enum Action {
//!     ShowHide,
//!     NextItem,
//! }
//!
//! let (sender, pressed) = mpsc::channel();
//! let hotkeys = Hotkeys::new(move |&action| {
//!     let _ = sender.send(action);
//! });
//! let bindings = [("Ctrl+Alt+H", Action::ShowHide), ("Ctrl+Alt+Down", Action::NextItem)];
//! for (chord, action) in bindings {
//!     let chord = chord.parse::<KeyChord>().expect("the chord is valid");
//!     match hotkeys.register(chord, action) {
//!         // This platform has none, so there's nothing the user can do about it.
//!         Ok(()) | Err(Error::Unsupported) => {}
//!         Err(error) => eprintln!("{} won't work: {error}", chord.to_platform_string()),
//!     }
//! }
//! for action in pressed {
//!     println!("{action:?}");
//! }
//! ```
//!
//! Windows and macOS have an implementation. On other platforms, every registration gives
//! [`Error::Unsupported`]. On macOS, a press only arrives while the main thread runs an event loop, as a GUI
//! toolkit's does.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(windows, target_os = "macos")))]
mod unsupported;
#[cfg(windows)]
mod windows;

use std::{error, fmt, io};

pub use key_chord::{self, KeyChord};
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(windows, target_os = "macos")))]
use unsupported as platform;
#[cfg(windows)]
use windows as platform;

/// Why a hotkey couldn't be registered. Tell the user: a hotkey that silently does nothing is
/// worse than one that says why.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
	/// Hotkeys aren't implemented on this platform, so no chord would work.
	Unsupported,
	/// No key on the keyboard layout in use types the chord's character.
	NoSuchKey,
	/// Something already has the chord, nearly always another program, or else a hotkey this one
	/// registered before. macOS lets programs share a chord, so there it's only one this app
	/// registered before, or one that the system keeps for itself.
	Taken,
	/// The system refused for another reason.
	Other(io::Error),
}

impl fmt::Display for Error {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unsupported => f.write_str("global hotkeys aren't supported on this platform"),
			Self::NoSuchKey => f.write_str("the keyboard layout in use has no such key"),
			Self::Taken => f.write_str("something else is already using it"),
			Self::Other(error) => error.fmt(f),
		}
	}
}

impl error::Error for Error {
	fn source(&self) -> Option<&(dyn error::Error + 'static)> {
		match self {
			Self::Other(error) => error.source(),
			_ => None,
		}
	}
}

/// The app's global hotkeys, each with a value of type `T`, such as an enum of actions.
///
/// One is enough for a whole app. Hotkeys can be registered and unregistered while it's in use,
/// from any thread but the one that runs the callback. Each change waits for a callback that's
/// running to return, so the callback shouldn't wait for the thread that makes changes.
///
/// Dropping it gives every chord back to the system, and the callback isn't called after that. If
/// the callback is running, the drop waits for it to return, but for no longer than a second, so a
/// callback that's stuck can't hang an app that is closing. The chords are then given back when the
/// callback returns, or when the app exits.
pub struct Hotkeys<T>(platform::Hotkeys<T>);

impl<T: Send + 'static> Hotkeys<T> {
	/// Hotkeys that call `on_press` with their value when they're pressed.
	///
	/// `on_press` runs on a thread that this starts, one press at a time, and the others wait
	/// while it does. It should only pass the value along, such as down a channel or to the UI
	/// thread. If it panics, only that press is lost.
	///
	/// # Panics
	///
	/// If the thread can't be started.
	#[must_use = "dropping it unregisters its hotkeys"]
	pub fn new(on_press: impl FnMut(&T) + Send + 'static) -> Self {
		Self(platform::Hotkeys::new(on_press))
	}

	/// Registers `chord` system-wide, with the `value` to call back with.
	///
	/// Holding the chord down repeats it, like any other key, so navigation keys can be held to
	/// skim. Use [`register_without_repeat`](Self::register_without_repeat) for actions that
	/// shouldn't. On macOS, a chord never repeats.
	///
	/// A chord without Ctrl, Alt, or Win takes its key from every other program. macOS 15 and later
	/// refuse one that has only Alt, which is Option there, or Shift, or both.
	///
	/// # Errors
	///
	/// If the chord can't be registered. See [`Error`] for the reasons. The other hotkeys go on
	/// working.
	///
	/// # Panics
	///
	/// If it's called from the callback, which would wait for itself.
	pub fn register(&self, chord: KeyChord, value: T) -> Result<(), Error> {
		self.0.register(chord, value, true)
	}

	/// Like [`register`](Self::register), but a chord held down calls back only once, until it's
	/// let go. For an action that would keep undoing or interrupting itself, such as showing and
	/// hiding a window or speaking a status.
	///
	/// # Errors
	///
	/// The same as [`register`](Self::register).
	///
	/// # Panics
	///
	/// If it's called from the callback, which would wait for itself.
	pub fn register_without_repeat(&self, chord: KeyChord, value: T) -> Result<(), Error> {
		self.0.register(chord, value, false)
	}

	/// Gives `chord` back to the system, and returns whether it was registered here.
	///
	/// # Panics
	///
	/// If it's called from the callback, which would wait for itself.
	#[allow(clippy::must_use_candidate, reason = "most callers don't mind if it wasn't")]
	pub fn unregister(&self, chord: KeyChord) -> bool {
		self.0.unregister(chord)
	}

	/// Gives every chord back to the system, such as before registering a new set, or while the
	/// user is choosing another chord.
	///
	/// # Panics
	///
	/// If it's called from the callback, which would wait for itself.
	pub fn clear(&self) {
		self.0.clear();
	}
}

impl<T> fmt::Debug for Hotkeys<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Hotkeys").finish_non_exhaustive()
	}
}

#[cfg(test)]
mod tests {
	use super::Hotkeys;

	#[test]
	fn hotkeys_can_be_shared_between_threads() {
		const fn shared<T: Send + Sync>() {}
		// A `Cell` can be sent but not shared, which is all a value has to be.
		shared::<Hotkeys<std::cell::Cell<u32>>>();
	}
}
