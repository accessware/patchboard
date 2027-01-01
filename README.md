# patchboard

Registers keyboard shortcuts system-wide, so they work whichever program has focus. Each one is a [key-chord](https://github.com/accessware/key-chord) `KeyChord` with a value of your choosing, which your callback gets when it's pressed. It works with any GUI toolkit, or none.

```rust
use std::sync::mpsc;

use patchboard::{Error, Hotkeys, KeyChord};

#[derive(Clone, Copy, Debug)]
enum Action {
	ShowHide,
	NextItem,
}

let (sender, pressed) = mpsc::channel();
let hotkeys = Hotkeys::new(move |&action| {
	let _ = sender.send(action);
});
for (chord, action) in [("Ctrl+Alt+H", Action::ShowHide), ("Ctrl+Alt+Down", Action::NextItem)] {
	let chord = chord.parse::<KeyChord>().expect("the chord is valid");
	match hotkeys.register(chord, action) {
		// This platform has none, so there's nothing the user can do about it.
		Ok(()) | Err(Error::Unsupported) => {}
		Err(error) => eprintln!("{} won't work: {error}", chord.to_platform_string()),
	}
}
for action in pressed {
	println!("{action:?}");
}
```

- Each registration succeeds or fails on its own, and the error says whether the chord is taken, the keyboard layout has no such key, or the platform has no hotkeys.
- `register` repeats while the chord is held down. `register_without_repeat` calls back once, for actions such as showing and hiding a window.
- `unregister` and `clear` change the hotkeys while they're in use, such as after the user picks new ones.
- Dropping `Hotkeys` gives every chord back.

## The callback

The callback runs on a thread that patchboard starts, one press at a time. Use it to pass the value along, not to do the work. In a wxDragon app, pass it to the UI thread with `post_to_ui` from [wx-tasks](https://github.com/accessware/wx-utils):

```rust
let hotkeys = Hotkeys::new(|&action| wx_tasks::post_to_ui(move || run(action)));
```

- If the callback panics, only that press is lost.
- The callback can drop the `Hotkeys`, but it panics if it registers or unregisters a chord.
- Dropping `Hotkeys` waits for a running callback for up to a second. An app that is closing can drop it without the risk of hanging.

## Platforms

| Platform | Support |
| --- | --- |
| Windows | Yes, with `RegisterHotKey` |
| macOS | Yes, with Carbon's `RegisterEventHotKey`, which needs no Accessibility or Input Monitoring permission |
| Linux | No. Everything compiles, and each registration returns `Error::Unsupported` |

On Windows, letters and digits work on any keyboard layout, including one without Latin letters. Punctuation is looked up in the layout of the thread that registers it. If the user switches layouts, register the hotkeys again to follow the new one. `*` and `+` are always the numeric keypad's. Windows keeps some chords for itself, such as Win+L, and reports those as taken.

On macOS, a press arrives through the main thread's event loop, which a GUI toolkit runs already. Without one, nothing is delivered, and the demo runs Carbon's own. The callback still runs on a thread patchboard starts. Ctrl in a chord is Cmd, Raw Ctrl is Control, and Alt is Option. A Mac has no Win key, so a chord with it gives an error. The system doesn't repeat a held chord, so `register` and `register_without_repeat` are the same. Letters and digits are found on the keyboard layout in use, or a US one's keys when it types none, or when called off the main thread, which macOS doesn't allow the layout to be read from. `*` and `+` are always the numeric keypad's. Keys that aren't ASCII, such as `Ö`, always give `NoSuchKey`, even on a layout that has them. Apple marks Carbon's calls for registering hotkeys as not thread safe, so patchboard makes them one at a time, but it's best to change hotkeys from the main thread. A Mac lets programs share a chord, so `Taken` only means this app already has it, or that the system keeps it. macOS 15 and later refuse a chord with no modifier other than Shift or Option.

To try it, run `cargo run --example demo`.

## License

MIT
