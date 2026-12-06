//! Shows the first-start progress window with a simulated download, to see
//! and test it: `cargo run --example progress [seconds]`. Prints
//! "cancelled" and exits with 1 when the window is closed.

fn main() {
    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let total = 174_000_000u64;
    let steps = seconds * 20;
    let finished = neutron_launcher::progress::run("Setting up Hello", |p| {
        for i in 0..=steps {
            if p.cancelled() {
                return false;
            }
            let done = total * i / steps;
            p.set(done, total);
            p.set_text(&format!("Downloading chromium 156.0.8078.129: {} of {} MB", done / 1_000_000, total / 1_000_000));
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        true
    });
    if !finished {
        println!("cancelled");
        std::process::exit(1);
    }
    println!("done");
}
