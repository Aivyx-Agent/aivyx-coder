//! A panic on a background thread (a tool's task, say) leaves the screen
//! alone: the interface is still running on it.
//!
//! Its own test binary: it replaces the process's panic hook.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aivyx_tui::terminal::{guard_panics, take_background_panics};

#[test]
fn only_a_panic_of_the_interface_itself_gives_the_terminal_back() {
    let restored = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&restored);
    guard_panics(move || {
        count.fetch_add(1, Ordering::SeqCst);
    });

    let _ = std::thread::spawn(|| panic!("boom in the background")).join();
    assert_eq!(restored.load(Ordering::SeqCst), 0, "the interface is still drawing");
    let said = take_background_panics();
    assert!(said.len() == 1 && said[0].contains("boom in the background"), "{said:?}");
    assert!(take_background_panics().is_empty());

    let _ = std::panic::catch_unwind(|| panic!("boom in the interface"));
    assert_eq!(restored.load(Ordering::SeqCst), 1);
}
