//! `birdd`: the daemon, or, typed bare in an interactive terminal, the app.
//!
//! Every launcher in the tree (`bird daemon start|restart`, any `bird`
//! command that needs the daemon, the launchd login item, the tests) starts
//! birdd with no arguments and with stdin and stdout on /dev/null or pipes,
//! so it reaches the daemon exactly as before. Only no arguments plus a
//! terminal on stdin and stdout plus being the terminal's foreground job
//! opens the app (docs/TUI-DESIGN.md, section 1a).

const USAGE: &str = "\
usage: birdd            in a terminal: open the app; otherwise start the daemon
       birdd --daemon   start the daemon (always)
       birdd --tui      open the app (needs a terminal)
       birdd --version, -V  print the version
       birdd --help     this text";

fn daemon() -> ! {
    if let Err(err) = bird::daemon::run() {
        eprintln!("birdd: {}", err.message);
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] if bird::tui::term::interactive() => std::process::exit(bird::tui::run_main()),
        [] | ["--daemon"] => daemon(),
        ["--tui"] => std::process::exit(bird::tui::run_main()),
        ["--help"] | ["-h"] => println!("{USAGE}"),
        ["--version"] | ["-V"] => println!("birdd {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}
