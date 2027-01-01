//! Prints each press of a few hotkeys, whichever window is in front, until Ctrl+Alt+Shift+Q.

use std::sync::mpsc;

use patchboard::{Hotkeys, KeyChord};

fn main() {
	let (sender, pressed) = mpsc::channel();
	let hotkeys = Hotkeys::new(move |&name: &&str| {
		let _ = sender.send(name);
	});
	let bindings = [
		("Ctrl+Alt+Shift+R", "repeats", true),
		("Ctrl+Alt+Shift+O", "once", false),
		("Ctrl+Alt+Shift+Q", "quit", false),
	];
	for (chord, name, repeat) in bindings {
		let chord = chord.parse::<KeyChord>().expect("the chord is valid");
		let result = if repeat { hotkeys.register(chord, name) } else { hotkeys.register_without_repeat(chord, name) };
		match result {
			Ok(()) => println!("{}: {name}", chord.to_platform_string()),
			Err(error) => println!("{} won't work: {error}", chord.to_platform_string()),
		}
	}
	// On macOS, presses arrive through the main thread's event loop, as in any GUI app.
	#[cfg(target_os = "macos")]
	{
		std::thread::spawn(move || {
			for name in pressed {
				println!("Pressed {name}.");
				if name == "quit" {
					break;
				}
			}
			// SAFETY: takes no arguments, and may be called from any thread.
			unsafe { QuitApplicationEventLoop() };
		});
		// SAFETY: takes no arguments, and runs on the main thread.
		unsafe { RunApplicationEventLoop() };
	}
	#[cfg(not(target_os = "macos"))]
	for name in pressed {
		println!("Pressed {name}.");
		if name == "quit" {
			break;
		}
	}
}

#[cfg(target_os = "macos")]
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
	fn RunApplicationEventLoop();
	fn QuitApplicationEventLoop();
}
