use super::*;

#[test]
fn first_press_cancels_the_turn() {
    let t = begin_turn();
    on_signal();
    assert!(t.is_cancelled());
    assert_eq!(t.reason().as_deref(), Some("Ctrl-C"));
    end_turn();
    // Reset so a later press in another test is not a "double press".
    *LAST_PRESS.lock().unwrap() = None;
}
