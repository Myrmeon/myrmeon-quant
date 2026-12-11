/// Print CLI metadata for a standalone help or version request.
pub fn print_info(name: &str, usage: &str) -> bool {
    let mut args = std::env::args_os().skip(1);
    let option = args.next();
    if args.next().is_some() {
        return false;
    }
    match option.as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--help") => println!("Usage: {name} {usage}"),
        Some("--version") => println!("{name} {}", env!("CARGO_PKG_VERSION")),
        _ => return false,
    }
    true
}
