use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use zaporteiro::timestamp::Clock;

pub fn movable_clock() -> (Clock, impl Fn(SignedDuration)) {
    let now = Arc::new(Mutex::new(Timestamp::now()));
    let shared = now.clone();
    let clock: Clock = Arc::new(move || *shared.lock().unwrap());
    let advance = move |by| {
        let mut now = now.lock().unwrap();
        *now = now.checked_add(by).unwrap();
    };
    (clock, advance)
}
