//! CEF subprocess helper (renderer/GPU/utility processes).
//! On macOS this is bundled as the app's helper; on other platforms CEF
//! re-executes the main binary, but shipping the helper keeps one layout.

fn main() {
    let args = cef::args::Args::new();

    #[cfg(all(target_os = "macos", feature = "sandbox"))]
    let _sandbox = {
        let mut sandbox = cef::sandbox::Sandbox::new();
        sandbox.initialize(args.as_main_args());
        sandbox
    };

    let _library = base_shell::load_cef(true);

    let mut app = base_shell::ShellApp::new();
    cef::execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
}
