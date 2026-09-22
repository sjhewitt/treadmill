//! Smoke test for the stats window: open the given HTML file in a tao
//! window with a wry webview — the same way the app does — then ask the
//! page how much it rendered and exit.
//!
//! Usage: cargo run --example statswin -- <page.html>

#[cfg(target_os = "macos")]
fn main() {
    use std::time::{Duration, Instant};

    use tao::dpi::LogicalSize;
    use tao::event::{Event, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::macos::{
        ActivationPolicy, EventLoopExtMacOS, EventLoopWindowTargetExtMacOS,
    };
    use tao::window::WindowBuilder;

    let path = std::env::args().nth(1).expect("usage: statswin <page.html>");
    let html = std::fs::read_to_string(&path).expect("read page");

    let mut event_loop = EventLoopBuilder::<String>::with_user_event().build();
    // Mimic the app: Accessory policy at startup, Regular while a window is open.
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let proxy = event_loop.create_proxy();

    let mut win: Option<(tao::window::Window, wry::WebView)> = None;
    let mut asked = false;
    let started = Instant::now();
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200));
        match event {
            Event::NewEvents(StartCause::Init) => {
                target.set_activation_policy_at_runtime(ActivationPolicy::Regular);
                let window = WindowBuilder::new()
                    .with_title("Treadmill Stats (smoke test)")
                    .with_inner_size(LogicalSize::new(980.0, 760.0))
                    .build(target)
                    .expect("window");
                let webview = wry::WebViewBuilder::new()
                    .with_html(&html)
                    .build(&window)
                    .expect("webview");
                window.set_focus();
                win = Some((window, webview));
            }
            Event::UserEvent(result) => {
                println!("page reports: {result}");
                std::process::exit(0);
            }
            _ => {}
        }
        // Give the page a moment to load, then poll it until it answers.
        if !asked && started.elapsed() > Duration::from_millis(1000) {
            asked = true;
            if let Some((_, wv)) = &win {
                let proxy = proxy.clone();
                wv.evaluate_script_with_callback(
                    "'cells=' + document.querySelectorAll('.cell').length + \
                     ' tiles=' + document.querySelectorAll('.tile').length + \
                     ' title=' + document.title",
                    move |r| {
                        let _ = proxy.send_event(r);
                    },
                )
                .expect("evaluate");
                asked = false; // ask again next tick until the page answers
            }
        }
        if started.elapsed() > Duration::from_secs(10) {
            eprintln!("timed out waiting for the page");
            std::process::exit(1);
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("macOS only");
}
