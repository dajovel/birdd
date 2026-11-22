fn main() {
    if let Err(err) = herd::daemon::run() {
        eprintln!("herdd: {}", err.message);
        std::process::exit(1);
    }
}
