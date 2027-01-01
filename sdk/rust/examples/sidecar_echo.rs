//! The smallest helper: it sends every line back to the one caller it admits.

#[cfg(target_os = "macos")]
fn main() {
    use sakanacode_sdk::sidecar::{listen, Incoming};

    for event in listen(&["sakanacode-sidecar-test"]).expect("listen") {
        match event {
            Incoming::Line(caller, line) => drop(caller.send(&line)),
            Incoming::Refused(reason) => panic!("{reason}"),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
