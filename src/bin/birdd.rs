fn main() {
    if let Err(err) = bird::daemon::run() {
        eprintln!("birdd: {}", err.message);
        std::process::exit(1);
    }
}
