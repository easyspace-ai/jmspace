#![cfg_attr(
    all(not(debug_assertions), not(feature = "sandbox"), target_os = "windows"),
    windows_subsystem = "windows"
)]

#[cfg(not(all(feature = "sandbox", target_os = "windows")))]
fn main() -> Result<(), &'static str> {
    let _library = base_shell::load_cef(false);

    let args = cef::args::Args::new();
    let Some(cmd_line) = args.as_cmd_line() else {
        return Err("Failed to parse command line arguments");
    };

    base_shell::run_main(args.as_main_args(), &cmd_line, std::ptr::null_mut());
    Ok(())
}

#[cfg(all(feature = "sandbox", target_os = "windows"))]
fn main() -> Result<(), &'static str> {
    // On Windows with the sandbox enabled, CEF requires the bootstrap
    // executable produced by `bundle-cef-app`; see README.
    Err("Running in sandbox mode on Windows requires bootstrap.exe or bootstrapc.exe.")
}
