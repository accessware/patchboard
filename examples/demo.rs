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
		let result =
			if repeat { hotkeys.register(&chord, name) } else { hotkeys.register_without_repeat(&chord, name) };
		match result {
			Ok(()) => println!("{}: {name}", chord.to_platform_string()),
			Err(error) => println!("{} won't work: {error}", chord.to_platform_string()),
		}
	}
	for name in pressed {
		println!("Pressed {name}.");
		if name == "quit" {
			break;
		}
	}
}
