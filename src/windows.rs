//! A hotkey belongs to the thread that registered it, and only that thread's message queue gets
//! its presses. So one thread registers, waits and unregisters, and is sent commands to do it.

use std::{
	io,
	panic::{AssertUnwindSafe, catch_unwind},
	sync::{
		Mutex, PoisonError,
		mpsc::{self, Receiver, Sender, TryRecvError},
	},
	thread::{self, ThreadId},
	time::Duration,
};

use key_chord::{Key, KeyChord, Modifiers};
use windows::Win32::{
	Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, LPARAM, WPARAM},
	System::Threading::GetCurrentThreadId,
	UI::{
		Input::KeyboardAndMouse::{
			HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
			UnregisterHotKey, VkKeyScanW,
		},
		WindowsAndMessaging::{GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY},
	},
};

use crate::Error;

/// The top of the range of IDs that an application may use.
const MAX_ID: i32 = 0xBFFF;
/// How long dropping the hotkeys waits for a callback that's running.
const PATIENCE: Duration = Duration::from_secs(1);

enum Command<T> {
	Register { chord: KeyChord, modifiers: HOT_KEY_MODIFIERS, key: u32, value: T, reply: Sender<Result<(), Error>> },
	Unregister { chord: KeyChord, reply: Sender<bool> },
	Clear { reply: Sender<()> },
}

pub struct Hotkeys<T> {
	/// `None` only while it's being dropped, which is what stops the thread.
	commands: Option<Sender<Command<T>>>,
	/// Never sent anything. The thread lets go of its end once every hotkey is unregistered.
	/// In a mutex only so that the hotkeys can be shared between threads.
	stopped: Mutex<Receiver<()>>,
	thread: ThreadId,
	native_thread: u32,
}

impl<T> Hotkeys<T> {
	/// Has the thread look at its commands.
	fn wake(&self) {
		// It only fails when the thread's queue is full, and then the thread has messages to go
		// through, and looks after each.
		// SAFETY: posts a message that has no pointers in it.
		let _ = unsafe { PostThreadMessageW(self.native_thread, WM_APP, WPARAM(0), LPARAM(0)) };
	}
}

impl<T: Send + 'static> Hotkeys<T> {
	pub fn new(mut on_press: impl FnMut(&T) + Send + 'static) -> Self {
		let (commands, waiting) = mpsc::channel();
		let (stopping, stopped) = mpsc::channel();
		let (ready, native_thread) = mpsc::channel();
		let thread = thread::Builder::new()
			.name("patchboard".into())
			.spawn(move || {
				let mut msg = MSG::default();
				// SAFETY: looking at the queue is what creates it, and `PostThreadMessageW` fails
				// without one. `msg` is only written to.
				let thread = unsafe {
					let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE);
					GetCurrentThreadId()
				};
				let _ = ready.send(thread);
				run(&waiting, &mut on_press);
				drop(stopping);
			})
			.expect("the hotkey thread should start");
		let native_thread = native_thread.recv().expect("the hotkey thread says when it's ready");
		Self { commands: Some(commands), stopped: Mutex::new(stopped), thread: thread.thread().id(), native_thread }
	}

	/// Sends the thread a command, and waits for its answer. `None` if the thread has ended.
	fn ask<R>(&self, command: impl FnOnce(Sender<R>) -> Command<T>) -> Option<R> {
		assert_ne!(thread::current().id(), self.thread, "a hotkey's callback can't change the hotkeys");
		let (reply, answer) = mpsc::channel();
		self.commands.as_ref()?.send(command(reply)).ok()?;
		self.wake();
		answer.recv().ok()
	}

	pub fn register(&self, chord: KeyChord, value: T, repeat: bool) -> Result<(), Error> {
		// Looked up on the caller's thread, since a layout belongs to a thread, and the user
		// chooses it for the ones that have windows.
		let (modifiers, key) = to_hotkey(chord, repeat).ok_or(Error::NoSuchKey)?;
		self.ask(|reply| Command::Register { chord, modifiers, key, value, reply })
			.unwrap_or_else(|| Err(Error::Other(io::Error::other("the hotkey thread has ended"))))
	}

	pub fn unregister(&self, chord: KeyChord) -> bool {
		self.ask(|reply| Command::Unregister { chord, reply }).unwrap_or(false)
	}

	pub fn clear(&self) {
		self.ask(|reply| Command::Clear { reply });
	}
}

impl<T> Drop for Hotkeys<T> {
	fn drop(&mut self) {
		self.commands = None;
		self.wake();
		// Dropped by the callback, the thread is still under it, and stops once it returns.
		if thread::current().id() != self.thread {
			// Rather than joining the thread, which would wait for a stuck callback for ever.
			let stopped = self.stopped.get_mut().unwrap_or_else(PoisonError::into_inner);
			let _ = stopped.recv_timeout(PATIENCE);
		}
	}
}

/// One registered hotkey, which its thread has to drop.
struct Registered<T> {
	id: i32,
	chord: KeyChord,
	value: T,
}

impl<T> Drop for Registered<T> {
	fn drop(&mut self) {
		// SAFETY: takes no pointers.
		let _ = unsafe { UnregisterHotKey(None, self.id) };
	}
}

/// Runs the hotkeys until `commands` is closed.
fn run<T>(commands: &Receiver<Command<T>>, on_press: &mut impl FnMut(&T)) {
	let mut registered: Vec<Registered<T>> = Vec::new();
	let mut last_id = 0;
	let mut msg = MSG::default();
	// SAFETY: `msg` is only written to.
	while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
		if msg.message == WM_HOTKEY
			&& let Some(hotkey) = registered.iter().find(|hotkey| usize::try_from(hotkey.id) == Ok(msg.wParam.0))
		{
			// The panic hook has reported it, and the other hotkeys would stop working too.
			let _ = catch_unwind(AssertUnwindSafe(|| on_press(&hotkey.value)));
		}
		// After every message, since a callback that shows a message box loses the ones that say
		// there's a command.
		loop {
			match commands.try_recv() {
				Ok(Command::Register { chord, modifiers, key, value, reply }) => {
					// Not one just used, whose presses can still be on their way.
					let id = next_id(last_id, &registered);
					last_id = id;
					// SAFETY: takes no pointers.
					let result = unsafe { RegisterHotKey(None, id, modifiers, key) }.map_err(|error| {
						if error.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
							Error::Taken
						} else {
							Error::Other(error.into())
						}
					});
					if result.is_ok() {
						registered.push(Registered { id, chord, value });
					}
					let _ = reply.send(result);
				}
				Ok(Command::Unregister { chord, reply }) => {
					let before = registered.len();
					registered.retain(|hotkey| !hotkey.chord.conflicts_with(chord));
					let _ = reply.send(registered.len() < before);
				}
				Ok(Command::Clear { reply }) => {
					registered.clear();
					let _ = reply.send(());
				}
				Err(TryRecvError::Empty) => break,
				Err(TryRecvError::Disconnected) => return,
			}
		}
	}
}

fn next_id<T>(last: i32, registered: &[Registered<T>]) -> i32 {
	let mut id = last;
	loop {
		id = id % MAX_ID + 1;
		if registered.iter().all(|hotkey| hotkey.id != id) {
			return id;
		}
	}
}

/// `None` for a key this keyboard layout can't produce.
fn to_hotkey(chord: KeyChord, repeat: bool) -> Option<(HOT_KEY_MODIFIERS, u32)> {
	let mut flags = if repeat { HOT_KEY_MODIFIERS(0) } else { MOD_NOREPEAT };
	for (modifiers, flag) in [
		(Modifiers::CTRL | Modifiers::RAW_CTRL, MOD_CONTROL),
		(Modifiers::ALT, MOD_ALT),
		(Modifiers::SHIFT, MOD_SHIFT),
		(Modifiers::WIN, MOD_WIN),
	] {
		if chord.modifiers().intersects(modifiers) {
			flags |= flag;
		}
	}
	virtual_key(chord.key()).map(|key| (flags, key))
}

fn virtual_key(key: Key) -> Option<u32> {
	let named = match key {
		Key::ENTER => 0x0D,
		Key::TAB => 0x09,
		Key::SPACE => 0x20,
		Key::BACKSPACE => 0x08,
		Key::DELETE => 0x2E,
		Key::ESCAPE => 0x1B,
		Key::HOME => 0x24,
		Key::END => 0x23,
		Key::PAGE_UP => 0x21,
		Key::PAGE_DOWN => 0x22,
		Key::LEFT => 0x25,
		Key::UP => 0x26,
		Key::RIGHT => 0x27,
		Key::DOWN => 0x28,
		_ => 0,
	};
	if named != 0 {
		return Some(named);
	}
	if let Some(number) = key.function_number() {
		return Some(0x70 + u32::from(number) - 1);
	}
	let ch = key.as_char()?;
	match ch {
		// Their own virtual keys on every layout. Looking them up fails on one that types no Latin letters, such as a Russian one.
		'A'..='Z' | '0'..='9' => return Some(u32::from(ch)),
		// Always the numpad's. Elsewhere many layouts type these with Shift, which the chord doesn't have, so a US one would give the keys for = and 8.
		'*' => return Some(0x6A),
		'+' => return Some(0x6B),
		_ => {}
	}
	let code = u16::try_from(u32::from(ch)).ok()?;
	// SAFETY: takes no pointers.
	let scanned = unsafe { VkKeyScanW(code) };
	// The low byte is the key; the high byte says which modifiers typing it needs, which is not
	// this chord's business.
	if scanned == -1 { None } else { Some(u32::from(scanned.to_le_bytes()[0])) }
}

#[cfg(test)]
mod tests {
	use std::{
		sync::{Arc, mpsc::RecvTimeoutError},
		time::Instant,
	};

	use windows::{
		Win32::UI::Input::KeyboardAndMouse::{
			ActivateKeyboardLayout, GetKeyboardLayout, KLF_NOTELLSHELL, LoadKeyboardLayoutW, UnloadKeyboardLayout,
		},
		core::w,
	};

	use super::*;

	const SOON: Duration = Duration::from_secs(10);

	/// A chord for one test, since hotkeys are shared by the whole system, tests included. No keyboard has these keys.
	fn chord(key: &str) -> KeyChord {
		KeyChord::new(key).ctrl().alt().shift().win()
	}

	/// Has the thread think the hotkey registered with `id` was pressed.
	fn press<T>(hotkeys: &Hotkeys<T>, id: usize) {
		// SAFETY: posts a message that has no pointers in it.
		unsafe { PostThreadMessageW(hotkeys.native_thread, WM_HOTKEY, WPARAM(id), LPARAM(0)) }.unwrap();
	}

	fn recording() -> (Hotkeys<&'static str>, Receiver<&'static str>) {
		let (sender, pressed) = mpsc::channel();
		(Hotkeys::new(move |&value| sender.send(value).unwrap()), pressed)
	}

	#[test]
	fn a_press_calls_back_with_its_own_value() {
		let (hotkeys, pressed) = recording();
		hotkeys.register(chord("F13"), "first", true).unwrap();
		hotkeys.register(chord("F14"), "second", false).unwrap();
		press(&hotkeys, 2);
		press(&hotkeys, 1);
		assert_eq!(pressed.recv_timeout(SOON), Ok("second"));
		assert_eq!(pressed.recv_timeout(SOON), Ok("first"));
	}

	#[test]
	fn a_chord_is_taken_until_it_is_given_back() {
		let taken = |result| matches!(result, Err(Error::Taken));
		let (first, _pressed) = recording();
		let (second, _pressed) = recording();
		let chord = chord("F15");
		first.register(chord, "", true).unwrap();
		assert!(taken(first.register(chord, "", true)), "the same program can't have it twice");
		assert!(taken(second.register(chord, "", false)));
		assert!(first.unregister(chord));
		assert!(!first.unregister(chord));
		second.register(chord, "", false).unwrap();
		second.clear();
		first.register(chord, "", true).unwrap();
		drop(first);
		second.register(chord, "", true).unwrap();
	}

	#[test]
	fn one_failure_leaves_the_others_working() {
		let (hotkeys, pressed) = recording();
		hotkeys.register(chord("F16"), "works", true).unwrap();
		assert!(matches!(hotkeys.register(chord("字"), "", true), Err(Error::NoSuchKey)));
		assert!(matches!(hotkeys.register(chord("F16"), "", true), Err(Error::Taken)));
		press(&hotkeys, 1);
		assert_eq!(pressed.recv_timeout(SOON), Ok("works"));
	}

	#[test]
	fn a_press_on_its_way_never_reaches_a_later_hotkey() {
		let (hotkeys, pressed) = recording();
		hotkeys.register(chord("F17"), "old", true).unwrap();
		hotkeys.clear();
		hotkeys.register(chord("F17"), "new", true).unwrap();
		press(&hotkeys, 1);
		press(&hotkeys, 2);
		assert_eq!(pressed.recv_timeout(SOON), Ok("new"));
	}

	#[test]
	fn a_callback_that_panics_loses_only_that_press() {
		let (sender, pressed) = mpsc::channel();
		let hotkeys = Hotkeys::new(move |&works: &bool| {
			assert!(works, "this callback fails");
			sender.send(()).unwrap();
		});
		hotkeys.register(chord("F18"), false, true).unwrap();
		hotkeys.register(chord("F19"), true, true).unwrap();
		press(&hotkeys, 1);
		press(&hotkeys, 2);
		pressed.recv_timeout(SOON).unwrap();
	}

	#[test]
	fn the_callback_can_drop_the_hotkeys() {
		let slot: Arc<Mutex<Option<Hotkeys<()>>>> = Arc::default();
		let (sender, dropped) = mpsc::channel();
		let in_callback = Arc::clone(&slot);
		let hotkeys = Hotkeys::new(move |()| {
			let hotkeys = in_callback.lock().unwrap().take();
			drop(hotkeys);
			sender.send(()).unwrap();
		});
		hotkeys.register(chord("F20"), (), true).unwrap();
		// Held over both, or the callback could look before there's anything to drop.
		let mut held = slot.lock().unwrap();
		press(&hotkeys, 1);
		*held = Some(hotkeys);
		drop(held);
		dropped.recv_timeout(SOON).unwrap();
		assert_eq!(dropped.recv_timeout(SOON), Err(RecvTimeoutError::Disconnected), "the thread should end");
	}

	#[test]
	fn a_stuck_callback_cannot_hang_the_drop() {
		let (release, stuck) = mpsc::channel::<()>();
		let (sender, started) = mpsc::channel();
		let hotkeys = Hotkeys::new(move |()| {
			sender.send(()).unwrap();
			let _ = stuck.recv();
		});
		hotkeys.register(chord("F21"), (), true).unwrap();
		press(&hotkeys, 1);
		started.recv_timeout(SOON).unwrap();
		let dropping = Instant::now();
		drop(hotkeys);
		assert!(dropping.elapsed() < SOON);
		drop(release);
	}

	#[test]
	fn a_chord_becomes_modifiers_and_a_key() {
		let (modifiers, key) = to_hotkey(KeyChord::new("Enter").alt().shift(), true).unwrap();
		assert_eq!((modifiers, key), (MOD_ALT | MOD_SHIFT, 0x0D));
		let (modifiers, key) = to_hotkey(KeyChord::new("Up").raw_ctrl().win(), true).unwrap();
		assert_eq!((modifiers, key), (MOD_CONTROL | MOD_WIN, 0x26));
	}

	#[test]
	fn a_chord_that_should_not_repeat_says_so_to_windows() {
		let (modifiers, key) = to_hotkey(KeyChord::new("B").alt().shift(), false).unwrap();
		assert_eq!((modifiers, key), (MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'B')));
	}

	/// The layout is only this thread's, so it has one of its own.
	#[test]
	fn letters_and_digits_are_found_on_a_layout_without_latin_letters() {
		let found = thread::spawn(|| {
			// SAFETY: the layouts are ones Windows gave out, and the ID is a string that ends in NUL.
			unsafe {
				let before = GetKeyboardLayout(0);
				let russian = LoadKeyboardLayoutW(w!("00000419"), KLF_NOTELLSHELL).unwrap();
				ActivateKeyboardLayout(russian, KLF_NOTELLSHELL).unwrap();
				let looked_up = VkKeyScanW(u16::from(b'O'));
				let found = ["O", "1"].map(|key| virtual_key(key.parse().unwrap()));
				let _ = ActivateKeyboardLayout(before, KLF_NOTELLSHELL);
				if russian != before {
					let _ = UnloadKeyboardLayout(russian);
				}
				(looked_up, found)
			}
		});
		assert_eq!(found.join().unwrap(), (-1, [Some(u32::from(b'O')), Some(u32::from(b'1'))]));
	}

	#[test]
	fn times_and_plus_are_the_numpads() {
		assert_eq!(virtual_key(Key::try_from('*').unwrap()), Some(0x6A));
		assert_eq!(virtual_key(Key::try_from('+').unwrap()), Some(0x6B));
	}

	#[test]
	fn a_function_key_lands_in_its_own_range() {
		assert_eq!(Key::function(1).and_then(virtual_key), Some(0x70));
		assert_eq!(Key::function(12).and_then(virtual_key), Some(0x7B));
	}
}
