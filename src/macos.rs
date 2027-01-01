//! Carbon's `RegisterEventHotKey`, which needs no Accessibility or Input Monitoring permission.
//!
//! The system delivers a press through the main thread's event loop, which any GUI toolkit already
//! runs. This only forwards its id to a thread of ours, which calls back, so the callback never
//! runs on the main thread, and a slow one can't hold up the app. Carbon doesn't repeat a held
//! chord, so `repeat` makes no difference here.

use std::{
	collections::HashMap,
	ffi::c_void,
	io,
	panic::{AssertUnwindSafe, catch_unwind},
	ptr::null_mut,
	sync::{
		Arc, LazyLock, Mutex, Once, OnceLock, PoisonError,
		atomic::{
			AtomicBool, AtomicU32,
			Ordering::{Relaxed, SeqCst},
		},
		mpsc::{self, Receiver, Sender},
	},
	thread::{self, ThreadId},
	time::Duration,
};

use key_chord::{Key, KeyChord, Modifiers};

use crate::Error;

type OsStatus = i32;
type EventTarget = *mut c_void;

const EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const EVENT_HOT_KEY_PRESSED: u32 = 5;
const EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const SIGNATURE: u32 = u32::from_be_bytes(*b"Ptbd");
const EVENT_HOT_KEY_EXISTS: OsStatus = -9878;
const EVENT_INTERNAL_ERROR: OsStatus = -9868;
const EVENT_NOT_HANDLED: OsStatus = -9874;

const CMD_KEY: u32 = 0x0100;
const SHIFT_KEY: u32 = 0x0200;
const OPTION_KEY: u32 = 0x0800;
const CONTROL_KEY: u32 = 0x1000;

/// How long dropping the hotkeys waits for a callback that's running.
const PATIENCE: Duration = Duration::from_secs(1);

#[repr(C)]
struct EventTypeSpec {
	class: u32,
	kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyId {
	signature: u32,
	id: u32,
}

type Handler = extern "C" fn(next: *mut c_void, event: *mut c_void, data: *mut c_void) -> OsStatus;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
	fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
	fn CFRelease(object: *const c_void);
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
	static kTISPropertyUnicodeKeyLayoutData: *const c_void;
	fn GetApplicationEventTarget() -> EventTarget;
	fn InstallEventHandler(
		target: EventTarget,
		handler: Handler,
		count: usize,
		types: *const EventTypeSpec,
		data: *mut c_void,
		out: *mut *mut c_void,
	) -> OsStatus;
	fn GetEventParameter(
		event: *mut c_void,
		name: u32,
		desired_type: u32,
		actual_type: *mut u32,
		size: usize,
		actual_size: *mut usize,
		data: *mut c_void,
	) -> OsStatus;
	fn RegisterEventHotKey(
		code: u32,
		modifiers: u32,
		id: EventHotKeyId,
		target: EventTarget,
		options: u32,
		out: *mut *mut c_void,
	) -> OsStatus;
	fn UnregisterEventHotKey(hot_key: *mut c_void) -> OsStatus;
	fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
	fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
	fn LMGetKbdType() -> u8;
	fn pthread_main_np() -> i32;
	fn UCKeyTranslate(
		layout: *const u8,
		key_code: u16,
		action: u16,
		modifiers: u32,
		keyboard_type: u32,
		options: u32,
		dead_keys: *mut u32,
		capacity: usize,
		length: *mut usize,
		text: *mut u16,
	) -> OsStatus;
}

/// Where a press goes: the thread that calls back for the `Hotkeys` that registered it.
static ROUTES: LazyLock<Mutex<HashMap<u32, Sender<u32>>>> = LazyLock::new(Mutex::default);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
/// Carbon's header marks installing a handler, registering a hotkey and unregistering one as not thread safe, so
/// they're made one at a time.
static CARBON: Mutex<()> = Mutex::new(());

extern "C" fn on_event(_next: *mut c_void, event: *mut c_void, _data: *mut c_void) -> OsStatus {
	let mut id = EventHotKeyId { signature: 0, id: 0 };
	// SAFETY: `id` is writable storage of the size given, for the parameter a hotkey event carries.
	let status = unsafe {
		GetEventParameter(
			event,
			EVENT_PARAM_DIRECT_OBJECT,
			TYPE_EVENT_HOT_KEY_ID,
			null_mut(),
			size_of::<EventHotKeyId>(),
			null_mut(),
			(&raw mut id).cast(),
		)
	};
	if status == 0 && id.signature == SIGNATURE {
		deliver(id.id);
		0
	} else {
		// Left for whatever else in the app listens for hotkeys.
		EVENT_NOT_HANDLED
	}
}

/// Has the callback's thread look up the hotkey that was pressed.
fn deliver(id: u32) {
	let routes = ROUTES.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(route) = routes.get(&id) {
		let _ = route.send(id);
	}
}

/// Listens for hotkey presses, once for the whole process.
fn install_handler() -> Result<(), Error> {
	static INSTALL: Once = Once::new();
	static STATUS: OnceLock<OsStatus> = OnceLock::new();
	INSTALL.call_once(|| {
		let _one_at_a_time = CARBON.lock().unwrap_or_else(PoisonError::into_inner);
		let spec = EventTypeSpec { class: EVENT_CLASS_KEYBOARD, kind: EVENT_HOT_KEY_PRESSED };
		let mut handler = null_mut();
		// SAFETY: the spec and the out pointer live through the call. The handler stays for good.
		let status = unsafe {
			InstallEventHandler(GetApplicationEventTarget(), on_event, 1, &raw const spec, null_mut(), &raw mut handler)
		};
		let _ = STATUS.set(status);
	});
	match STATUS.get() {
		Some(0) => Ok(()),
		status => Err(os_error("the system wouldn't listen for hotkeys", status.copied().unwrap_or(-1))),
	}
}

fn os_error(what: &str, status: OsStatus) -> Error {
	Error::Other(io::Error::other(format!("{what} (status {status})")))
}

/// Why `RegisterEventHotKey` refused a chord with these `modifiers`.
fn refusal(status: OsStatus, modifiers: u32) -> Error {
	match status {
		EVENT_HOT_KEY_EXISTS => Error::Taken,
		// All that macOS 15 and later say about a chord with only these.
		EVENT_INTERNAL_ERROR if modifiers != 0 && modifiers & !(OPTION_KEY | SHIFT_KEY) == 0 => {
			Error::Other(io::Error::other("macOS needs a system-wide hotkey to have Cmd or Control"))
		}
		_ => os_error("the system refused", status),
	}
}

/// One registered hotkey, which the `Hotkeys` that made it has to give back.
struct Registered {
	id: u32,
	chord: KeyChord,
	hot_key: *mut c_void,
}

// SAFETY: the reference is only ever handed back to the system, and only under `CARBON`, which is how Carbon's
// calls are made from any thread.
unsafe impl Send for Registered {}

impl Registered {
	fn give_back(&self) {
		ROUTES.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.id);
		let _one_at_a_time = CARBON.lock().unwrap_or_else(PoisonError::into_inner);
		// SAFETY: this came from `RegisterEventHotKey`, and is given back once.
		unsafe { UnregisterEventHotKey(self.hot_key) };
	}
}

pub struct Hotkeys<T> {
	registered: Mutex<Vec<Registered>>,
	/// What each id calls back with. Held while the callback runs, so changes wait for it.
	values: Arc<Mutex<Vec<(u32, T)>>>,
	/// `None` only while it's being dropped, which is what stops the thread.
	presses: Option<Sender<u32>>,
	/// Set when dropping, so that presses still queued don't call back.
	closed: Arc<AtomicBool>,
	/// Never sent anything. The thread lets go of its end when it stops.
	stopped: Mutex<Receiver<()>>,
	thread: ThreadId,
}

impl<T: Send + 'static> Hotkeys<T> {
	pub fn new(mut on_press: impl FnMut(&T) + Send + 'static) -> Self {
		let (sender, receiver) = mpsc::channel::<u32>();
		let (stopping, stopped) = mpsc::channel();
		let values: Arc<Mutex<Vec<(u32, T)>>> = Arc::default();
		let shared = Arc::clone(&values);
		let closed = Arc::new(AtomicBool::new(false));
		let stop = Arc::clone(&closed);
		let thread = thread::Builder::new()
			.name("patchboard".into())
			.spawn(move || {
				for id in receiver {
					let values = shared.lock().unwrap_or_else(PoisonError::into_inner);
					if stop.load(SeqCst) {
						continue;
					}
					if let Some((_, value)) = values.iter().find(|(known, _)| *known == id) {
						// The panic hook has reported it, and the other hotkeys would stop working too.
						let _ = catch_unwind(AssertUnwindSafe(|| on_press(value)));
					}
				}
				drop(stopping);
			})
			.expect("the hotkey thread should start");
		Self {
			registered: Mutex::default(),
			values,
			presses: Some(sender),
			closed,
			stopped: Mutex::new(stopped),
			thread: thread.thread().id(),
		}
	}

	fn check_thread(&self) {
		assert_ne!(thread::current().id(), self.thread, "a hotkey's callback can't change the hotkeys");
	}

	pub fn register(&self, chord: KeyChord, value: T, _repeat: bool) -> Result<(), Error> {
		self.check_thread();
		let modifiers = modifiers(chord)?;
		let code = key_code(chord.key()).ok_or(Error::NoSuchKey)?;
		install_handler()?;
		let id = NEXT_ID.fetch_add(1, Relaxed);
		let Some(presses) = self.presses.clone() else {
			return Err(Error::Other(io::Error::other("the hotkeys are being dropped")));
		};
		// Before it's registered, so that no press can arrive without a route.
		ROUTES.lock().unwrap_or_else(PoisonError::into_inner).insert(id, presses);
		let mut hot_key = null_mut();
		let one_at_a_time = CARBON.lock().unwrap_or_else(PoisonError::into_inner);
		// SAFETY: the out pointer lives through the call.
		let status = unsafe {
			RegisterEventHotKey(
				code,
				modifiers,
				EventHotKeyId { signature: SIGNATURE, id },
				GetApplicationEventTarget(),
				0,
				&raw mut hot_key,
			)
		};
		drop(one_at_a_time);
		let registration = Registered { id, chord, hot_key };
		match status {
			0 => {
				self.values.lock().unwrap_or_else(PoisonError::into_inner).push((id, value));
				self.registered.lock().unwrap_or_else(PoisonError::into_inner).push(registration);
				Ok(())
			}
			status => {
				ROUTES.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
				Err(refusal(status, modifiers))
			}
		}
	}

	pub fn unregister(&self, chord: KeyChord) -> bool {
		self.check_thread();
		let gone: Vec<_> = {
			let mut registered = self.registered.lock().unwrap_or_else(PoisonError::into_inner);
			registered.extract_if(.., |hotkey| hotkey.chord == chord).collect()
		};
		self.forget(&gone);
		!gone.is_empty()
	}

	pub fn clear(&self) {
		self.check_thread();
		let gone = std::mem::take(&mut *self.registered.lock().unwrap_or_else(PoisonError::into_inner));
		self.forget(&gone);
	}

	/// Gives `gone` back to the system, and drops their values once no callback is running.
	fn forget(&self, gone: &[Registered]) {
		for hotkey in gone {
			hotkey.give_back();
		}
		self.values
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.retain(|(id, _)| gone.iter().all(|hotkey| hotkey.id != *id));
	}
}

impl<T> Drop for Hotkeys<T> {
	fn drop(&mut self) {
		for hotkey in self.registered.get_mut().unwrap_or_else(PoisonError::into_inner).drain(..) {
			hotkey.give_back();
		}
		self.closed.store(true, SeqCst);
		self.presses = None;
		// Dropped by the callback, the thread is still under it, and stops once it returns.
		if thread::current().id() != self.thread {
			// Rather than joining the thread, which would wait for a stuck callback for ever.
			let stopped = self.stopped.get_mut().unwrap_or_else(PoisonError::into_inner);
			let _ = stopped.recv_timeout(PATIENCE);
		}
	}
}

/// Carbon's modifiers. The Windows key has no counterpart on a Mac.
fn modifiers(chord: KeyChord) -> Result<u32, Error> {
	let held = chord.modifiers();
	if held.intersects(Modifiers::WIN) {
		return Err(Error::Other(io::Error::other("a Mac has no Windows key")));
	}
	let mut flags = 0;
	for (modifier, flag) in [
		(Modifiers::CTRL, CMD_KEY),
		(Modifiers::RAW_CTRL, CONTROL_KEY),
		(Modifiers::ALT, OPTION_KEY),
		(Modifiers::SHIFT, SHIFT_KEY),
	] {
		if held.intersects(modifier) {
			flags |= flag;
		}
	}
	Ok(flags)
}

/// The virtual key code of `key`, or `None` for one that this keyboard layout can't produce.
fn key_code(key: Key) -> Option<u32> {
	let named = match key {
		Key::ENTER => Some(36),
		Key::TAB => Some(48),
		Key::SPACE => Some(49),
		Key::BACKSPACE => Some(51),
		Key::ESCAPE => Some(53),
		Key::DELETE => Some(117),
		Key::HOME => Some(115),
		Key::END => Some(119),
		Key::PAGE_UP => Some(116),
		Key::PAGE_DOWN => Some(121),
		Key::LEFT => Some(123),
		Key::RIGHT => Some(124),
		Key::DOWN => Some(125),
		Key::UP => Some(126),
		_ => None,
	};
	if named.is_some() {
		return named;
	}
	if let Some(number) = key.function_number() {
		const FUNCTION: [u32; 20] =
			[122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111, 105, 107, 113, 106, 64, 79, 80, 90];
		return FUNCTION.get(usize::from(number).checked_sub(1)?).copied();
	}
	let ch = key.as_char()?;
	match ch {
		// Always the keypad's, as on Windows. Elsewhere they take Shift, which the chord doesn't have.
		'*' => return Some(67),
		'+' => return Some(69),
		_ => {}
	}
	let wanted = ch.to_ascii_uppercase();
	let by_layout = layout_characters().iter().position(|typed| *typed == Some(wanted));
	// A layout that types digits only with Shift, such as a French one, still has them in their row.
	by_layout
		.or_else(|| ANSI.iter().position(|typed| *typed == Some(wanted)).filter(|_| ch.is_ascii_digit()))
		.and_then(|code| u32::try_from(code).ok())
}

/// The character each of the first 51 keys types, unshifted, on a US keyboard, by key code.
const ANSI: [Option<char>; 51] = {
	let mut keys = [None; 51];
	let typed = b"ASDFHGZXCVxBQWERYT123465=97-80]OU[IP\xffLJ'K;\\,/NM.";
	let mut code = 0;
	while code < typed.len() {
		if typed[code] != 0xff && typed[code] != b'x' {
			keys[code] = Some(typed[code] as char);
		}
		code += 1;
	}
	keys[50] = Some('`');
	keys
};

/// The character each of the first 51 keys types, unshifted and in capitals, on the user's layout,
/// or the first keyboard that has Latin letters when theirs has none. A US keyboard's, if neither can be read.
///
/// The system only answers on the main thread, and aborts the program on any other, so elsewhere it's a US keyboard's.
fn layout_characters() -> [Option<char>; 51] {
	let mut characters = [None; 51];
	// SAFETY: takes no arguments.
	if unsafe { pthread_main_np() } == 0 {
		return ANSI;
	}
	// SAFETY: a layout that's copied is released after its data is used, and the data is only read while it's held.
	unsafe {
		let source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
		if source.is_null() {
			return ANSI;
		}
		let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
		if data.is_null() {
			CFRelease(source);
			return ANSI;
		}
		let layout = CFDataGetBytePtr(data);
		for (code, slot) in (0u16..).zip(characters.iter_mut()) {
			let mut dead_keys = 0;
			let mut length = 0;
			let mut text = [0u16; 4];
			// Without the dead key state, so a dead key types its accent, which is dropped below unless it's ASCII.
			let status = UCKeyTranslate(
				layout,
				code,
				0,
				0,
				u32::from(LMGetKbdType()),
				1,
				&raw mut dead_keys,
				text.len(),
				&raw mut length,
				text.as_mut_ptr(),
			);
			if status == 0
				&& length == 1
				&& let Some(typed) = char::from_u32(u32::from(text[0]))
				&& typed.is_ascii_graphic()
			{
				*slot = Some(typed.to_ascii_uppercase());
			}
		}
		CFRelease(source);
	}
	characters
}

#[cfg(test)]
mod tests {
	use std::{sync::mpsc::Sender, time::Duration};

	use super::*;

	const SOON: Duration = Duration::from_secs(10);

	/// A chord for one test, since hotkeys are shared by the whole system, tests included. No keyboard has these keys.
	fn chord(key: &str) -> KeyChord {
		KeyChord::new(key).ctrl().raw_ctrl().alt().shift()
	}

	fn recording() -> (Hotkeys<&'static str>, Receiver<&'static str>) {
		let (sender, pressed) = mpsc::channel();
		(Hotkeys::new(move |&value| sender.send(value).unwrap()), pressed)
	}

	/// Has the system think the hotkey registered with `chord` was pressed.
	fn press<T>(hotkeys: &Hotkeys<T>, chord: KeyChord) {
		let id = hotkeys.registered.lock().unwrap().iter().find(|hotkey| hotkey.chord == chord).unwrap().id;
		deliver(id);
	}

	#[test]
	fn a_press_calls_back_with_its_own_value() {
		let (hotkeys, pressed) = recording();
		hotkeys.register(chord("F13"), "first", true).unwrap();
		hotkeys.register(chord("F14"), "second", false).unwrap();
		press(&hotkeys, chord("F14"));
		press(&hotkeys, chord("F13"));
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
		press(&hotkeys, chord("F16"));
		assert_eq!(pressed.recv_timeout(SOON), Ok("works"));
	}

	#[test]
	fn a_press_after_it_was_given_back_calls_nothing() {
		let (hotkeys, pressed) = recording();
		hotkeys.register(chord("F17"), "old", true).unwrap();
		let id = hotkeys.registered.lock().unwrap()[0].id;
		hotkeys.clear();
		deliver(id);
		hotkeys.register(chord("F17"), "new", true).unwrap();
		press(&hotkeys, chord("F17"));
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
		press(&hotkeys, chord("F18"));
		press(&hotkeys, chord("F19"));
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
		press(&hotkeys, chord("F20"));
		*held = Some(hotkeys);
		drop(held);
		dropped.recv_timeout(SOON).unwrap();
		assert_eq!(dropped.recv_timeout(SOON), Err(mpsc::RecvTimeoutError::Disconnected), "the thread should end");
	}

	#[test]
	fn a_stuck_callback_cannot_hang_the_drop() {
		let (release, stuck) = mpsc::channel::<()>();
		let (sender, started): (Sender<()>, _) = mpsc::channel();
		let hotkeys = Hotkeys::new(move |()| {
			sender.send(()).unwrap();
			let _ = stuck.recv();
		});
		hotkeys.register(chord("F1"), (), true).unwrap();
		press(&hotkeys, chord("F1"));
		started.recv_timeout(SOON).unwrap();
		let dropping = std::time::Instant::now();
		drop(hotkeys);
		assert!(dropping.elapsed() < SOON);
		drop(release);
	}

	#[test]
	fn presses_queued_behind_a_slow_callback_are_dropped_with_the_hotkeys() {
		let (release, held) = mpsc::channel::<()>();
		let (sender, started) = mpsc::channel();
		let calls = Arc::new(AtomicU32::new(0));
		let counted = Arc::clone(&calls);
		let hotkeys = Hotkeys::new(move |()| {
			counted.fetch_add(1, Relaxed);
			sender.send(()).unwrap();
			let _ = held.recv();
		});
		hotkeys.register(chord("F2"), (), true).unwrap();
		for _ in 0..4 {
			press(&hotkeys, chord("F2"));
		}
		started.recv_timeout(SOON).unwrap();
		drop(hotkeys);
		drop(release);
		thread::sleep(Duration::from_millis(200));
		assert_eq!(calls.load(Relaxed), 1, "the three queued behind it are discarded");
	}

	#[test]
	fn unregistering_one_kind_of_ctrl_leaves_the_other() {
		let (hotkeys, pressed) = recording();
		let command = KeyChord::new("F3").ctrl().alt().shift();
		let control = KeyChord::new("F3").raw_ctrl().alt().shift();
		hotkeys.register(command, "command", true).unwrap();
		hotkeys.register(control, "control", true).unwrap();
		assert!(hotkeys.unregister(command));
		press(&hotkeys, control);
		assert_eq!(pressed.recv_timeout(SOON), Ok("control"));
		assert!(hotkeys.unregister(control));
	}

	#[test]
	fn a_chord_becomes_carbon_modifiers() {
		assert_eq!(modifiers(KeyChord::new("B").alt().shift()).unwrap(), OPTION_KEY | SHIFT_KEY);
		assert_eq!(modifiers(KeyChord::new("B").ctrl()).unwrap(), CMD_KEY);
		assert_eq!(modifiers(KeyChord::new("B").raw_ctrl()).unwrap(), CONTROL_KEY);
		assert!(modifiers(KeyChord::new("B").win()).is_err());
	}

	#[test]
	fn a_refused_chord_says_what_it_needs() {
		let said = |status, modifiers| refusal(status, modifiers).to_string();
		for modifiers in [OPTION_KEY, SHIFT_KEY, OPTION_KEY | SHIFT_KEY] {
			assert!(said(EVENT_INTERNAL_ERROR, modifiers).contains("Cmd or Control"));
		}
		for modifiers in [0, CMD_KEY | OPTION_KEY, CONTROL_KEY] {
			assert_eq!(said(EVENT_INTERNAL_ERROR, modifiers), "the system refused (status -9868)");
		}
		assert!(matches!(refusal(EVENT_HOT_KEY_EXISTS, OPTION_KEY), Error::Taken));
	}

	#[test]
	fn keys_become_virtual_key_codes() {
		let code = |key: &str| key_code(key.parse().unwrap());
		assert_eq!(code("Enter"), Some(36));
		assert_eq!(code("Up"), Some(126));
		assert_eq!(code("F1"), Some(122));
		assert_eq!(code("F12"), Some(111));
		assert_eq!(code("F20"), Some(90));
		assert_eq!(code("*"), Some(67));
		assert_eq!(code("+"), Some(69));
		// On a US layout, which the tests assume.
		assert_eq!(code("A"), Some(0));
		assert_eq!(code("B"), Some(11));
		assert_eq!(code("0"), Some(29));
		assert_eq!(code("1"), Some(18));
		assert_eq!(code("字"), None);
	}

	#[test]
	fn the_fallback_table_has_the_keys_in_their_places() {
		assert_eq!(ANSI.iter().position(|key| *key == Some('Z')), Some(6));
		assert_eq!(ANSI.iter().position(|key| *key == Some('P')), Some(35));
		assert_eq!(ANSI.iter().position(|key| *key == Some('`')), Some(50));
		assert_eq!(ANSI.iter().flatten().count(), 47);
	}
}
