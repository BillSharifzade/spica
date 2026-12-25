//! Puts the terminal into the live view's mode and then panics, to check that the terminal is restored.
//! Driven by `scripts/tui-restore-check.py`; there is no reason to run it by hand.
#![allow(clippy::expect_used, clippy::panic)]

fn main() {
    let _guard = spica::tui::TermGuard::enter().expect("this example needs a terminal");
    panic!("deliberate panic: the terminal should be usable again");
}
