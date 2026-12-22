mod config;
mod detector;
mod framer;
mod image_ops;
mod tray;
mod ui;
mod video;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "camframe - Auto-framing & focus-control virtual webcam utility for Linux\n\n\
             Usage:\n\
               camframe               Launch GUI\n\
               camframe --minimized   Start hidden in the system tray\n\
               camframe --test-capture Run headless capture + detection self-test"
        );
        return;
    }

    if args.iter().any(|a| a == "--test-capture") {
        if let Err(e) = video::run_self_test() {
            eprintln!("Self-test failed: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    let start_minimized = args.iter().any(|a| a == "--minimized");
    let code = ui::build_and_run_ui(start_minimized);
    std::process::exit(code.into());
}
