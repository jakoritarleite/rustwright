use rustwright::{chromium, ActionOptions, Browser, ConnectOptions, GotoOptions, PageEvent};
use std::time::{Duration, Instant};

const DEFAULT_ENDPOINT: &str = "ws://127.0.0.1:9333/devtools/browser";
const DEFAULT_URL: &str = "http://127.0.0.1:8765/form.html";
const WINDOW: Duration = Duration::from_secs(3);

fn main() {
    if let Err(error) = run() {
        eprintln!("f2_probe failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> rustwright::Result<()> {
    let mut args = std::env::args().skip(1);
    let endpoint = args.next().unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
    let url = args.next().unwrap_or_else(|| DEFAULT_URL.to_string());
    let browser = chromium().connect_over_cdp(ConnectOptions::new(endpoint))?;
    probe(&browser, &url)
}

fn probe(browser: &Browser, url: &str) -> rustwright::Result<()> {
    let page = browser.new_page()?;
    page.goto(url, GotoOptions::default())?;
    // A still page emits no further frames, so tick an element to measure the stream.
    page.evaluate(
        "() => { const dot = document.createElement('div'); \
         dot.style.cssText = 'position:fixed;top:0;left:0;width:48px;height:48px;background:#c00;border-radius:50%;'; \
         document.body.append(dot); let x = 0; \
         setInterval(() => { x = (x + 8) % 200; dot.style.transform = 'translateX(' + x + 'px)'; }, 30); }",
        None,
        ActionOptions::default(),
    )?;

    let events = page.events();
    let started = Instant::now();
    page.start_screencast(70, 1280, 720)?;
    let fallback = if page.screencast_uses_page_socket() {
        "page-socket"
    } else {
        "none"
    };

    let deadline = started + WINDOW;
    let mut first: Option<Duration> = None;
    let mut frames = 0usize;
    let mut last_bytes = 0usize;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some(event) = events.recv_timeout(remaining) else {
            break;
        };
        if let PageEvent::ScreencastFrame {
            session_id, data, ..
        } = event
        {
            page.ack_screencast_frame(session_id)?;
            first.get_or_insert_with(|| started.elapsed());
            frames += 1;
            last_bytes = decoded_len(&data);
        }
    }
    page.stop_screencast()?;

    match first {
        Some(first) => println!("first_frame_ms={}", first.as_millis()),
        None => println!("first_frame_ms=none"),
    }
    println!("frames={frames}");
    println!("last_frame_bytes={last_bytes}");
    println!("fallback={fallback}");
    if frames == 0 {
        return Err(rustwright::Error::Message(
            "no screencast frame arrived".to_string(),
        ));
    }
    page.close(Default::default())
}

fn decoded_len(data: &str) -> usize {
    let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
    data.len() / 4 * 3 - padding
}
